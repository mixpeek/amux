//! GET /api/sessions — the PYTHON-SHAPED session list (RR-0075 enabler).
//!
//! The alias layer rewrites legacy PATHS, but the SPA also expects the
//! Python RESPONSE SHAPE: a bare array of `{name, status, preview, ...}`.
//! The modern /api/workers envelope (items/total, display_name, typed
//! state) is right for new clients; this projection is what lets the
//! 44k-line dashboard render workers today, unchanged. It is registered
//! BEFORE the rewrite middleware so it wins over the path alias.

use super::AppState;
use crate::backend::tmux::pane_target;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

// The status derivation (AMUX-2589) and the Python status vocabulary live in
// `api::worker_projection`, the one place a worker record is computed.
use super::worker_projection::python_status;

pub(super) fn env_secs(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Once per lane per server process: a reported live-subagent count was too
/// old to believe and the lane fell back to transcript activity. Counting these
/// in server-rs.log is how a lost SubagentStop shows up.
fn warn_subagent_count_expired(name: &str, count: i64) {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
    if SEEN.get_or_init(Default::default).lock().map(|mut s| s.insert(name.to_string())).unwrap_or(false) {
        tracing::warn!(session = name, reported_live = count, measured = true, n_considered = 1,
            verdict = "subagent_count_expired",
            "a lane's reported live-subagent count is older than the trust window; its subagent transcripts decide");
    }
}

/// Is a stored self-report authoritative RIGHT NOW? The ONE trust rule, so the
/// DISPLAY and the MECHANISMS that act on a report cannot disagree about the
/// same row (AMUX-3756).
///
/// They did disagree, for months, and it deadlocked lanes permanently. The
/// status derivation below applies this test and records `applied:false` for a
/// report it refuses. `steer_lane_at_boundary` — the gate on auto-pickup, board
/// nudges and steering delivery — read the SAME row and asked only
/// `state == "idle"`, with no age, no life and no staleness. So a lane whose
/// Stop hook never fired kept a stuck `active` report, the dashboard correctly
/// showed IDLE (`decided_by: activity_fallback`), and the drive loop skipped it
/// as `mid-turn` forever. Measured live 2026-08-26: 4 of 52 running lanes held
/// this way — ai-video-editor 59.5h, creative-dna 61.4h, mixpeek-autopilot 6.4h,
/// primer 1.0h — every one of them `auto_pickup: true` with eligible cards
/// waiting.
///
/// The deadlock is SELF-PERPETUATING, which is what made it the owner's "why do i
/// need to push X to continue": only a turn writes a new report, and only a
/// human starts a turn on a lane the drive loop refuses to touch. Pushing it by
/// hand was the sole exit, and doing so cleared the evidence.
///
/// Pure and parameterised so both callers can be tested on the same cells.
pub fn report_applies(state: &str, ts: f64, started: f64, now: f64) -> bool {
    report_applies_event(state, "", ts, started, now)
}

/// [`report_applies`] with the hook event that produced the report.
///
/// PROGRESS IS AN EVENT, NOT A REDRAW. An `active` report goes stale after
/// `AMUX_ACTIVE_HEARTBEAT_S` of silence because a turn in flight normally
/// keeps reporting. A tool call does not: between its `PreToolUse` and its
/// `PostToolUse` there are no hook events at all, so a ten-minute build read
/// as a silent, stale claim and status fell to reading the screen. An active
/// report whose last event OPENED a tool call is a fact about work in
/// progress, trusted for `AMUX_OPEN_TOOL_S` (default 1800).
pub fn report_applies_event(state: &str, event: &str, ts: f64, started: f64, now: f64) -> bool {
    // A report from BEFORE the session's last (re)start describes a PREVIOUS
    // LIFE. A restarted claude lane loses nothing: its hooks re-report on the
    // first turn, and until then the pane and activity decide.
    let from_this_life = started <= ts;
    let age = now - ts;
    // An `active` report is a claim about a turn in flight, and a turn in
    // flight paints. Silence past the heartbeat means the claim outlived its
    // evidence — a Stop hook that never fired, a crashed turn, an interrupt.
    let heartbeat = if event == "PreToolUse" {
        env_secs("AMUX_OPEN_TOOL_S", 1800.0)
    } else {
        env_secs("AMUX_ACTIVE_HEARTBEAT_S", 120.0)
    };
    let stale_active = state == "active" && age > heartbeat;
    // `idle` survives silence (an idle lane has nothing to report until its
    // next prompt). `blocked` gets a shorter window: a permission dialog is
    // transient (seconds to minutes), and a stale blocked report that outlives
    // it prevents message delivery and hides the real state for up to 24h.
    let trust_window = if state == "idle" {
        env_secs("AMUX_HOOKS_LIVE_IDLE_S", 86400.0)
    } else if state == "blocked" {
        env_secs("AMUX_HOOKS_LIVE_BLOCKED_S", 600.0)
    } else {
        env_secs("AMUX_HOOKS_LIVE_S", 1800.0)
    };
    from_this_life
        && !stale_active
        && age < trust_window
        && age >= -5.0
        && matches!(state, "active" | "idle" | "waiting" | "blocked" | "error")
}

/// Pane captures abandoned on a deadline, and the lanes they were for.
///
/// AMUX-3700. Surfaced in `GET /api/debug/tmux` because a bounded capture is
/// invisible by construction: the request succeeds, the lane's preview is
/// simply absent, and the next poll usually works. Without a counter, a tmux
/// that has started hanging looks exactly like a fleet that is quiet.
pub static PANE_CAPTURE_TIMEOUTS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
pub static PANE_CAPTURE_LAST_TIMEOUT: std::sync::Mutex<Option<(String, f64)>> =
    std::sync::Mutex::new(None);
pub static PANE_CAPTURE_LAST_TIMEOUT_DETAIL: std::sync::Mutex<Option<serde_json::Value>> =
    std::sync::Mutex::new(None);

/// One `tmux capture-pane`, bounded.
///
/// THE DEFECT THIS REPLACES: this was `Command::output()`, which blocks until
/// the child exits, with no deadline anywhere. `capture_panes` spawns twelve of
/// those and then `join()`s them, so ONE tmux that does not return blocks the
/// whole chunk, and every later chunk behind it — inside `build_array`, inside
/// a request. That is `GET /api/sessions` at 12.1s (AMUX-3700) and at 93.3s
/// (the 7-day worst), with 4,174 of 38,377 requests over a second.
///
/// It also explains the two things that made the outlier hard to read: the
/// slow requests arrive in BURSTS (a busy tmux server affects consecutive
/// polls), and they do not correlate with host load, because the server is
/// blocked rather than working. The card's own evidence said "1-minute load 9.3
/// on 28 cores (0.33x)" and that is exactly right and exactly not the cause.
///
/// A killed capture returns None, so the lane's pane is simply missing from
/// this round. That is already a state the callers handle — `pane_of` returns
/// Option and the status derivation treats an absent pane as "no contradicting
/// evidence" — which is why bounding is safe here and would not be if the pane
/// were load-bearing for a decision.
pub(crate) fn capture_pane_bounded(pt: &str, lane: &str) -> Option<String> {
    // THE CHOKE POINT FOR EVERY PANE READ, which is why suppression belongs
    // here rather than at the three call sites.
    //
    // `SUPPRESS_FLEET_FOR_TEST` used to cover only `python_fleet_sessions`, the
    // env-file enumeration, so a unit test could still scrape the machine's
    // real tmux. `legacy_sessions_http_serializes_sticky_runtime_board_truth`
    // inserts a fixture worker named `tailspin` with backend_ref
    // `amux-tailspin`, which is the live Tailspin lane's actual session
    // name on this box, so the test's verdict was whatever that lane happened
    // to be doing. It failed on 2026-09-15 with status "waiting" instead of
    // "unattributed", carrying the real pane verbatim
    // ("Enter to select / navigate / Esc to cancel"), and passed 40 minutes
    // earlier on the same code. On a GitHub runner no such session exists, so
    // this is green in CI and red only on the box the fleet runs on, which is
    // backwards for a dogfooding repo (AMUX-4703).
    //
    // Returning None is already a supported answer: see this function's own
    // docstring above, a killed capture returns None and callers treat an
    // absent pane as no contradicting evidence. So suppression reuses a path
    // the callers already handle rather than inventing a test-only one.
    #[cfg(test)]
    if fleet_suppressed() {
        return None;
    }
    use std::process::{Command, Stdio};
    // POLICY IN CONFIG, not a constant (ethos D4). A timeout hardcoded here is
    // a ceiling nobody can move when the fleet grows.
    let budget = std::time::Duration::from_secs_f64(env_secs("AMUX_PANE_CAPTURE_TIMEOUT_S", 3.0));
    // `pt`, not `target`: tests/tmux_target_audit.rs requires every `-t` value
    // to be a variable built by pane_target()/session_target(), and it enforces
    // that by NAME. It caught this refactor — the caller does pass a real
    // pane_target(), and renaming the parameter is what keeps the audit able to
    // see that at the call site it inspects.
    let mut cmd = Command::new("tmux");
    cmd.args(["capture-pane", "-t", pt, "-p", "-e", "-S", "-30"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    run_bounded(cmd, budget, lane)
}

/// Run a child to completion or KILL it on the deadline, returning its stdout.
///
/// Split out from `capture_pane_bounded` so it is testable: that one hardcodes
/// `tmux`, and a test cannot make the real tmux hang on demand. The mechanism
/// being bounded is the part that can be wrong, so the mechanism is what the
/// test drives — with `sh -c "sleep 30"`, which hangs for real rather than
/// standing in for hanging.
/// The budget for the fleet-list PROBES — `tmux list-sessions`, the two
/// `tmux list-panes`, and the per-shell-pane `pgrep` (AF-301).
///
/// Separate from `AMUX_PANE_CAPTURE_TIMEOUT_S` because they answer different
/// questions: pane capture reads ONE lane's screen and 3s is generous, while
/// these enumerate the whole fleet and a slow-but-working tmux should not be
/// mistaken for a wedged one.
fn probe_budget() -> std::time::Duration {
    std::time::Duration::from_secs_f64(env_secs("AMUX_SESSIONS_PROBE_TIMEOUT_S", 5.0))
}

/// `run_bounded`, but returning the whole `Output` so a caller can read
/// `status` and `stderr` (AF-301).
///
/// `run_bounded` returns stdout only, which is why `tmux list-sessions` at the
/// call site below kept using bare `.output()`: it WARNs with the exit status
/// and stderr when tmux fails, and converting it to the stdout-only helper
/// would have silently dropped that diagnostic to buy the timeout. Widening the
/// helper keeps both.
/// Drain both output pipes while polling the child. Waiting for exit first
/// deadlocks as soon as either pipe fills, then misreports amux's unread pipe
/// as a stalled tmux server (AMUX-4203). The deadline also covers pipe EOF:
/// a descendant can keep a pipe open after the direct child has exited.
pub(crate) fn run_bounded_output(
    mut cmd: std::process::Command,
    budget: std::time::Duration,
    lane: &str,
) -> Option<std::process::Output> {
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(target: "amux::sessions", lane, %error,
                verdict = "probe_spawn_failed", measured = false,
                "fleet probe could not start; no tmux response was measured");
            return None;
        }
    };
    drain_bounded_child_output(child, budget, lane)
}

fn drain_bounded_child_output(
    mut child: std::process::Child,
    budget: std::time::Duration,
    lane: &str,
) -> Option<std::process::Output> {
    use std::io::{self, Read};
    use std::os::fd::AsRawFd;

    fn nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
        // SAFETY: pipe owns this valid descriptor throughout both fcntl calls.
        let flags = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL) };
        if flags == -1
            || unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) }
                == -1
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn drain(pipe: &mut Option<impl Read>, bytes: &mut Vec<u8>) -> io::Result<bool> {
        let mut progressed = false;
        let mut buf = [0; 8192];
        // Fairness per pass, not an output limit: revisit the deadline and the
        // other pipe even when a producer writes continuously.
        for _ in 0..32 {
            let Some(reader) = pipe.as_mut() else { break };
            match reader.read(&mut buf) {
                Ok(0) => {
                    *pipe = None;
                    break;
                }
                Ok(n) => {
                    bytes.extend_from_slice(&buf[..n]);
                    progressed = true;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(progressed)
    }

    let pid = child.id();
    let start = std::time::Instant::now();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut status = None;
    let result = (|| -> io::Result<Option<std::process::Output>> {
        if let Some(pipe) = &stdout_pipe {
            nonblocking(pipe)?;
        }
        if let Some(pipe) = &stderr_pipe {
            nonblocking(pipe)?;
        }
        loop {
            let stdout_progress = drain(&mut stdout_pipe, &mut stdout)?;
            let stderr_progress = drain(&mut stderr_pipe, &mut stderr)?;
            if status.is_none() {
                status = child.try_wait()?;
            }
            if let Some(status) = status {
                if stdout_pipe.is_none() && stderr_pipe.is_none() {
                    return Ok(Some(std::process::Output {
                        status,
                        stdout: std::mem::take(&mut stdout),
                        stderr: std::mem::take(&mut stderr),
                    }));
                }
            }
            if start.elapsed() >= budget {
                return Ok(None);
            }
            if !stdout_progress && !stderr_progress {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    })();
    match result {
        Ok(Some(out)) => Some(out),
        failure => {
            let _ = child.kill();
            let _ = child.wait();
            match failure {
                Ok(None) => {
                    PANE_CAPTURE_TIMEOUTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let now = crate::config::now_f64();
                    if let Ok(mut last) = PANE_CAPTURE_LAST_TIMEOUT.lock() {
                        *last = Some((lane.to_string(), now));
                    }
                    let phase = if status.is_some() {
                        "pipe_eof"
                    } else {
                        "child_exit"
                    };
                    let detail = json!({"measured": true, "n_considered": 1,
                        "lane": lane, "pid": pid, "ts": now, "phase": phase,
                        "elapsed_s": start.elapsed().as_secs_f64(), "budget_s": budget.as_secs_f64(),
                        "stdout_bytes": stdout.len(), "stderr_bytes": stderr.len(),
                        "child_exited": status.is_some()});
                    if let Ok(mut last) = PANE_CAPTURE_LAST_TIMEOUT_DETAIL.lock() {
                        *last = Some(detail.clone());
                    }
                    tracing::warn!(target: "amux::sessions", lane, pid, phase,
                        budget_s = budget.as_secs_f64(), elapsed_s = start.elapsed().as_secs_f64(),
                        stdout_bytes = stdout.len(), stderr_bytes = stderr.len(),
                        verdict = "probe_output_timeout",
                        "fleet probe exceeded its deadline while draining output; partial output is discarded (AMUX-4203)");
                    crate::backend::tmux_health::capture_after_probe_timeout(detail);
                }
                Err(error) => {
                    tracing::warn!(target: "amux::sessions", lane, pid, %error,
                        stdout_bytes = stdout.len(), stderr_bytes = stderr.len(),
                        verdict = "probe_output_io_failed", "fleet probe output could not be measured");
                }
                Ok(Some(_)) => unreachable!(),
            }
            None
        }
    }
}

fn run_bounded(
    cmd: std::process::Command,
    budget: std::time::Duration,
    lane: &str,
) -> Option<String> {
    let out = run_bounded_output(cmd, budget, lane)?;
    String::from_utf8(out.stdout)
        .ok()
        .map(|s| s.trim().to_string())
}

/// The goal-loop guard's status stamp, read from lane meta.
pub(crate) struct OwnerStamp<'a> {
    pub since: i64,
    pub card: &'a str,
    pub ask: &'a str,
}

#[derive(Debug, PartialEq)]
pub(crate) struct OwnerBlock {
    pub card: String,
    pub ask: String,
    pub since: i64,
    /// `goal_loop` (the detector fired), `named` (the latest turn named an
    /// open needsyou card), `linked` (an idle lane owns one).
    pub source: &'static str,
}

/// Is this lane blocked on the owner, and on which card? Pure, so the three
/// sources and the "a working lane does not flip" rule are pinned by a test.
///
/// A goal-loop stamp wins even over `active`: the loop IS activity, which is
/// how tailspin-parity read `active` for 27 minutes. Without a stamp only
/// an IDLE lane flips: a working lane with an unrelated needsyou card is
/// working, and a picker, quota wait or error is its own, more specific state.
pub(crate) fn owner_block_projection(
    status: &str,
    running: bool,
    stamp: &OwnerStamp<'_>,
    name: &str,
    named: &[String],
    needsyou: &BTreeMap<String, (String, String, i64)>,
    watching: bool,
) -> Option<OwnerBlock> {
    if !running {
        return None;
    }
    let ask_of = |id: &str| needsyou.get(id).map(|(_, a, _)| a.clone()).unwrap_or_default();
    if stamp.since > 0 && matches!(status, "active" | "idle" | "waiting" | "") {
        let ask = if stamp.ask.is_empty() { ask_of(stamp.card) } else { stamp.ask.to_string() };
        return Some(OwnerBlock { card: stamp.card.to_string(), ask, since: stamp.since, source: "goal_loop" });
    }
    if !matches!(status, "idle" | "") {
        return None;
    }
    // An armed monitor or background shell will wake the lane on its own, so
    // an open card is not what it is waiting on. Measured 2026-09-27 19:40:
    // gs-5-one-click ("1 monitor still running", a 30-minute run in flight)
    // and mvs-infra (waiting on its generation watcher) both read "Needs
    // input" from cards they were not stopped on. The card stays in triage.
    if watching {
        return None;
    }
    // Only the lane's OWN card, and only one that clears the needs-input bar.
    // Measured 2026-09-27 18:28 (owner: "i dont think the needs input status
    // is correct"): amux-meta-helper read "Needs input · SP-1067" because its
    // status report MENTIONED studio-plg's card, and mixpeek-finances and
    // mvs-infra read it for judgment asks ("go after the Gemini source now?",
    // "keep 24h of restore points?") that the higher bar (69e7e227) had
    // already taken off the pill. `needsyou` here holds only high-bar cards.
    if let Some(id) = named
        .iter()
        .find(|id| needsyou.get(id.as_str()).is_some_and(|(sess, _, _)| sess == name))
    {
        return Some(OwnerBlock { card: id.clone(), ask: ask_of(id), since: 0, source: "named" });
    }
    // The most recently updated card the lane owns.
    needsyou
        .iter()
        .filter(|(_, (sess, _, _))| sess == name)
        .max_by_key(|(_, (_, _, updated))| *updated)
        .map(|(id, (_, ask, _))| OwnerBlock { card: id.clone(), ask: ask.clone(), since: 0, source: "linked" })
}

/// Does the Claude footer (after the last prompt) show an armed monitor or a
/// background shell? `⏵⏵ bypass permissions on · 1 monitor · ← 5 agents`.
pub(crate) fn footer_background_watch(raw: &str) -> bool {
    let clean = crate::backend::adapter::strip_ansi(raw);
    let footer = clean.rsplit_once('\u{276f}').map(|(_, f)| f).unwrap_or("");
    footer.lines().any(|line| {
        let line = line.trim();
        (line.starts_with('\u{23f8}') || line.starts_with('\u{23f5}'))
            && line.split('\u{b7}').any(|part| {
                let mut w = part.split_whitespace();
                w.next().and_then(|n| n.parse::<u32>().ok()).is_some_and(|n| n > 0)
                    && matches!(w.next(), Some("monitor" | "monitors" | "shell" | "shells"))
                    && w.next().is_none()
            })
    })
}

/// Derive the waiting_reason from a pane capture: "permission_prompt",
/// "user_input", "rate_limit", or "" (not waiting / unknown).
///
/// Mirrors the logic in backend::adapter but runs against the preview
/// pane content that build_array already has in hand. Does not spawn
/// any subprocess.
fn derive_waiting_reason(raw: &str) -> &'static str {
    if crate::backend::adapter::claude_auto_resume_banner(raw).is_some()
        || crate::api::session_verbs::is_rate_limit_menu(raw)
    {
        return "rate_limit";
    }
    let clean = strip_ansi(raw);
    let lines: Vec<_> = clean.lines().collect();
    let start = lines
        .iter()
        .rposition(|l| matches!(l.trim(), "❯" | "›"))
        .unwrap_or_else(|| lines.len().saturating_sub(12));
    let current = lines[start..].join("\n");
    // Cancellation is also offered during generation, retry and quota waits.
    // Only a current selector can ask a human for input. Older quoted pickers
    // above the empty composer do not describe this turn.
    if crate::api::session_verbs::detect_claude_status(&current) != "waiting" {
        return "";
    }
    let low = current.to_lowercase();
    // Gemini CLI asks "Allow execution of [Shell]?" even under --yolo when it
    // reads a flag as untrusted input; reported as plain user_input, a stalled
    // gemini lane looked like one idle at a question (mixpeek-optimize-neon,
    // 11-29, AF-1464).
    if low.contains("do you want to proceed")
        || low.contains("approve")
        || low.contains("allow execution")
    {
        return "permission_prompt";
    }
    "user_input"
}

/// The question a waiting pane is asking, for `waiting_prompt`: the last line
/// of the current selector that ends in `?`, box-drawing stripped, capped.
fn waiting_prompt_text(raw: &str) -> Option<String> {
    let clean = strip_ansi(raw);
    let lines: Vec<_> = clean.lines().collect();
    let start = lines
        .iter()
        .rposition(|l| matches!(l.trim(), "❯" | "›"))
        .unwrap_or_else(|| lines.len().saturating_sub(12));
    lines[start..]
        .iter()
        .map(|l| l.trim_matches(|c: char| c.is_whitespace() || "│╭╮╰╯─".contains(c)))
        .rfind(|l| l.ends_with('?'))
        .map(|l| l.chars().take(160).collect())
}

/// Preview enrichment must not downgrade quota/errors/stopped to human input.
fn apply_preview_waiting_status(v: &mut serde_json::Value, raw: &str) {
    let wr = derive_waiting_reason(raw);
    if wr.is_empty() || v["running"].as_bool() != Some(true) {
        return;
    }
    let previous = v["status"].as_str().unwrap_or("").to_string();
    if wr == "rate_limit" {
        v["status"] = json!("rate_limited");
        v["waiting_reason"] = json!(wr);
        v["rate_limit_banner"] = json!(true);
        if let Some(banner) = crate::backend::adapter::claude_auto_resume_banner(raw) {
            v["credit_limited"] = json!(false);
            if let Some(reset) = crate::api::session_verbs::parse_rate_limit_reset(&banner) {
                v["rate_limited_until"] =
                    json!(crate::api::session_verbs::effective_rate_limit_reset(
                        v["rate_limited_until"].as_i64().unwrap_or(0),
                        reset,
                        chrono::Utc::now().timestamp()
                    ));
            }
        }
        if previous != "rate_limited" {
            tracing::info!(target: "amux::status", session = %v["name"],
                previous, verdict = "preview_quota_over_input",
                "provider quota wait supersedes generic input classification");
        }
    } else if !matches!(
        previous.as_str(),
        "active" | "rate_limited" | "api_error" | "error" | "starting"
    ) {
        v["waiting_reason"] = json!(wr);
        v["status"] = json!("waiting");
        if let Some(q) = waiting_prompt_text(raw) {
            if wr == "permission_prompt" && previous != "waiting" {
                tracing::info!(target: "amux::status", session = %v["name"], measured = true,
                    n_considered = 1, prompt = %q, verdict = "waiting_at_permission_prompt",
                    "worker stopped at an approval prompt");
            }
            v["waiting_prompt"] = json!(q);
        }
    }
}

/// The whole-fleet pane snapshot, shared by every reader inside the TTL.
///
/// A process global rather than a field on `AppState`: `FleetSignals::load` is
/// a free function called from three places that do not share a handle, and
/// threading one through would be a wider change to files other lanes are
/// editing. The value is a pure cache — dropping it costs one re-capture and
/// changes no verdict.
#[allow(clippy::type_complexity)]
fn pane_cache() -> &'static std::sync::Mutex<(f64, BTreeMap<String, String>)> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<(f64, BTreeMap<String, String>)>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new((0.0, BTreeMap::new())))
}

// ---------------------------------------------------------------------------
// Pane churn — the MODEL-AGNOSTIC generation signal (AMUX-3433)
// ---------------------------------------------------------------------------
//
// Every active-detection rule bets on provider UI strings (spinner glyph
// ranges, esc-to-interrupt, verb lists), and each new provider or skin change
// costs another regex — the AMUX-3426 middle-dot miss is only the latest
// instance, and its fix is still a string bet. The provider-agnostic fact
// underneath all of them: a generating lane REPAINTS (Claude Code ~6x/s,
// gemini/codex similar) while a parked lane's pane is byte-stable. So: hash
// each freshly captured frame's CONTENT (ANSI-stripped, MINUS the bottom bar
// zone, so a bar-only repaint or an agents-count tick never counts) and call
// a lane churning when the recent window holds several DISTINCT frames.
//
// In-memory on purpose, and the loss mode is named: a restart drops the
// history and churn reads "no evidence" for one window, which degrades to
// exactly today's string-based detection — never to a wrong answer. A lane
// that stops painting falls out of the capture candidate set, so its
// observations age out and churn goes quiet on its own.

/// Distinct content-frames within the window required to call it churning.
/// 1 is a parked pane; 2 can be one legitimate single repaint (a notification
/// landing, a human's pasted line); 3+ inside a minute is something REDRAWING.
pub(super) const CHURN_MIN_DISTINCT: usize = 3;

/// Distinct content-frames required inside a window that STARTS AT A LANE'S OWN
/// `idle` CLAIM (AMUX-3896). Two, not three, and the difference is the window.
///
/// [`CHURN_MIN_DISTINCT`]'s 3 buys margin over a fixed 60s window where a
/// legitimate single repaint (a notification, a pasted line) is common. Here the
/// window is bounded by the age of the claim and the frames are the only ones
/// recorded AFTER it, so the thing being excluded is different: a stale
/// post-Stop frame, which is FROZEN and therefore contributes exactly one
/// content hash however many times it is sampled. Two distinct contents means
/// the pane changed after the lane said it was done, which a frozen frame cannot
/// do — and the gate additionally requires a spinner in the same frame.
///
/// It also carries a floor for free. Captures sit behind a 2s response cache, so
/// N distinct frames cannot exist in less than ~2*(N-1) seconds; 2 means the
/// claim is at least a couple of seconds old, which is the repaint lag the
/// contradiction window was written for. Raising this to 3 would push the
/// earliest possible correction to ~4-8s at real sampling rates and miss the
/// shorter live specimens (4.4s, 8.1s) outright.
pub(super) const CHURN_MIN_SINCE_CLAIM: usize = 2;

/// lane -> recent (ts, content-hash) observations.
type ChurnMap = BTreeMap<String, Vec<(f64, u64)>>;

fn churn_store() -> &'static std::sync::Mutex<ChurnMap> {
    static S: std::sync::OnceLock<std::sync::Mutex<ChurnMap>> = std::sync::OnceLock::new();
    S.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
}

/// Hash of the frame's content EXCLUDING the bar zone (last 3 non-blank
/// lines) and blank lines. The exclusion is what keeps a shift-tab mode
/// change, an agents-count tick, or any future bar decoration from reading
/// as generation; the spinner line, streaming prose, and tool output all
/// live above it.
fn pane_content_hash(raw: &str) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let clean = crate::backend::adapter::strip_ansi(raw);
    let lines: Vec<&str> = clean.lines().filter(|l| !l.trim().is_empty()).collect();
    let body = &lines[..lines.len().saturating_sub(3)];
    if body.is_empty() {
        return None;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for l in body {
        l.hash(&mut h);
    }
    Some(h.finish())
}

/// Record one freshly captured frame. `window_s` bounds both pruning and the
/// later distinct-count, so an observation can never outlive its relevance.
pub(crate) fn note_pane_frame(name: &str, raw: &str, now: f64, window_s: f64) {
    let Some(hash) = pane_content_hash(raw) else {
        return;
    };
    if let Ok(mut g) = churn_store().lock() {
        let v = g.entry(name.to_string()).or_default();
        v.retain(|(ts, _)| now - *ts <= window_s);
        v.push((now, hash));
    }
}

/// ≥ CHURN_MIN_DISTINCT distinct content-frames inside the window.
pub(super) fn pane_churn_distinct(name: &str, now: f64, window_s: f64) -> usize {
    let Ok(g) = churn_store().lock() else {
        return 0;
    };
    let Some(v) = g.get(name) else { return 0 };
    v.iter()
        .filter(|(ts, _)| now - *ts <= window_s)
        .map(|(_, h)| *h)
        .collect::<std::collections::BTreeSet<u64>>()
        .len()
}

/// Response-level cache for `build_array`: the serialized JSON string + the
/// epoch it was computed at. At 3,714 req/hr (~1/s) with each call spawning
/// ~100 tmux subprocesses for previews + N git subprocesses + ~226 filesystem
/// reads, a 2s TTL collapses the real work by ~2x while being invisible to a
/// human polling the dashboard.
struct ListSnapshot {
    /// Keep snapshots scoped to the database owner, including parallel test apps.
    store: std::sync::Weak<crate::db::Store>,
    /// When the build that produced `json` was entered.
    stamp: f64,
    /// The serialized array; empty = no snapshot (cold or invalidated).
    json: String,
    /// `SESSIONS_EPOCH` at build start. Serving needs it at or after the
    /// reader's own: see [`ListSnapshot::answers`].
    epoch: u64,
    /// Runtime/report epoch. Unlike `epoch`, this may be stale-while-
    /// revalidate because it cannot change who a caller is allowed to see.
    runtime_epoch: u64,
    /// `registry_fingerprint()` at build start — see that function.
    registry: u64,
    /// When the build finished and `json` was published, and how long it took.
    /// Freshness counts from `published`, for at least `build_s`: see
    /// [`snapshot_fresh`].
    published: f64,
    build_s: f64,
}

impl ListSnapshot {
    /// Whether this list may answer a reader who arrived at epoch `asked`.
    ///
    /// AT OR AFTER, never only equal. A reader's epoch is fixed when it
    /// arrives. If a worker is created while it waits, the builder publishes a
    /// list at a newer epoch that holds everything the reader asked about;
    /// comparing for equality rejected it, and no later list could match
    /// either, so the reader sat out the whole wait (30 s, sessions_cache_stuck)
    /// and then each such reader rebuilt the list it had just refused (velocity
    /// audit 2026-12-18; GitHub #487). A later structural change clears `json`,
    /// and the registry must still match, so an old list is never served.
    fn answers(&self, store: &std::sync::Weak<crate::db::Store>, asked: u64, registry: impl FnOnce() -> Option<u64>) -> bool {
        self.store.ptr_eq(store) && !self.json.is_empty() && self.epoch >= asked && registry().is_some_and(|f| self.registry == f)
    }

    /// Due for a rebuild, and still able to answer until it is done.
    ///
    /// `stamp` is kept: it says when this list's build began, and
    /// [`invalidate_if_built_before`] compares it with a projection's newest
    /// write. Zeroing it made that check drop the list anyway.
    fn mark_stale(&mut self) {
        self.published = 0.0;
        self.build_s = 0.0;
    }
}

/// Whether a published fleet snapshot may still be served.
///
/// RCA hog 20261015-182512: amux-server-rs at 344% CPU on two ticks. The
/// snapshot's age used to count from build START against a 2s TTL, while a
/// build took 2-4s (36 workers of tmux captures, transcript tails, git), so
/// every snapshot was already expired when it was published and the next
/// request started another build; and each worker status report (25.7/min)
/// zeroed the stamp as well. The single builder therefore ran back to back.
/// Counting from publication and for at least as long as the build took caps
/// the builder at about half the time whatever the poll or report rate; a
/// status is at most one build interval staler than before. Structural
/// changes (membership, isolation) still clear `json` and rebuild at once.
// TASK-NAME HISTORY (owner, 2026-10-16: "make sure we're storing the list of
// task changes per worker ... i want to be able to see the list of task changes
// for a worker from the model easily"). A worker's task name is DERIVED on each
// snapshot build (owner override, generated or Claude title, board card,
// message, desc), so it is recorded where it is final: after build_array, a
// change against the last recorded name appends one `task.renamed` row to
// session_events (kept 90 days with the other task.* rows). The last names live
// in memory, seeded once from the newest stored row per worker, so a restart
// does not re-record every worker. Read it with
// GET /api/sessions/{name}/task-history.
static LAST_TASK_NAME: std::sync::LazyLock<std::sync::Mutex<Option<std::collections::HashMap<String, String>>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// The task-name changes in `arr` against `last`: (worker, from, to, source, card).
fn task_name_changes(arr: &[Value], last: &mut std::collections::HashMap<String, String>) -> Vec<(String, String, String, String, String)> {
    let mut out = Vec::new();
    for v in arr {
        let (Some(name), Some(task)) = (v["name"].as_str(), v["task_name"].as_str()) else { continue };
        let task = task.trim();
        if name.is_empty() || task.is_empty() || last.get(name).map(String::as_str) == Some(task) {
            continue;
        }
        let from = last.insert(name.to_string(), task.to_string()).unwrap_or_default();
        out.push((name.to_string(), from, task.to_string(),
            v["task_source"].as_str().unwrap_or("").to_string(),
            Some(v["task_board_id"].as_str().unwrap_or(""))
                .filter(|c| !c.is_empty())
                .or_else(|| (v["task_source"].as_str() == Some("board")).then(|| v["task_name_card"].as_str().unwrap_or("")))
                .unwrap_or("")
                .to_string()));
    }
    out
}

fn record_task_changes(store: &crate::db::SharedStore, conn: &rusqlite::Connection, arr: &[Value]) {
    let Ok(mut guard) = LAST_TASK_NAME.lock() else { return };
    let last = guard.get_or_insert_with(|| {
        let mut m = std::collections::HashMap::new();
        if let Ok(mut st) = conn.prepare(
            "SELECT session, json_extract(data,'$.to') FROM session_events WHERE id IN \
             (SELECT MAX(id) FROM session_events WHERE type='task.renamed' GROUP BY session)",
        ) {
            if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))) {
                for (s, to) in rows.flatten() {
                    if let Some(to) = to { m.insert(s, to); }
                }
            }
        }
        m
    });
    let changes = task_name_changes(arr, last);
    drop(guard);
    if changes.is_empty() {
        return;
    }
    let n = changes.len();
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    // THE LIST BUILD DOES NOT WAIT FOR THIS WRITE. It used to, and the one
    // writer thread is often busy with a long job (the storage sweep, the
    // orchestrator's WIP evaluation). On 2026-11-02 that held the single fleet
    // build for 19 s at the median and 234 s at worst, and every client waited
    // 30 s for a 503 (378 sessions_cache_stuck in five hours). The rename
    // history can land a few seconds late; the list cannot.
    let store = store.clone();
    let queued = std::time::Instant::now();
    let spawned = std::thread::Builder::new().name("task-history-write".into()).spawn(move || {
        let res = store.write(move |c| {
            for (name, from, to, src, card) in &changes {
                c.execute(
                    "INSERT INTO session_events (ts, session, type, data, source) VALUES (?1, ?2, 'task.renamed', ?3, 'sessions-snapshot')",
                    rusqlite::params![now, name, json!({"from": from, "to": to, "source": src, "card": card}).to_string()],
                )?;
            }
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        });
        let waited_ms = queued.elapsed().as_millis() as u64;
        match res {
            Ok(_) => tracing::info!(target: "amux::sessions", n, waited_ms, measured = true, n_considered = n,
                verdict = "task_renamed_recorded", "recorded worker task-name changes"),
            Err(e) => tracing::warn!(target: "amux::sessions", n, waited_ms, error = %e, verdict = "task_history_write_failed",
                "could not record worker task-name changes"),
        }
    });
    if let Err(e) = spawned {
        tracing::warn!(target: "amux::sessions", n, error = %e, verdict = "task_history_write_failed",
            "could not start the task-name history write");
    }
}

/// GET /api/sessions/{name}/task-history?limit=N: the worker's task-name
/// changes, newest first.
pub async fn task_history(
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let limit = q.get("limit").and_then(|v| v.parse::<i64>().ok()).unwrap_or(50).clamp(1, 1000);
    // Changes are detected when the fleet snapshot is built. Build it first (a
    // cached call, at most one build per TTL), so a model asking for history
    // gets the current name even when no dashboard is polling.
    let st = state.store.clone();
    let _ = tokio::task::spawn_blocking(move || legacy_sessions_array(&st)).await;
    let who = name.clone();
    let rows = state.store.read_async(move |c| {
        let mut st = c.prepare(
            "SELECT ts, data FROM session_events WHERE type='task.renamed' AND session=?1 ORDER BY ts DESC, id DESC LIMIT ?2",
        )?;
        let out = st.query_map(rusqlite::params![who, limit], |r| Ok((r.get::<_, f64>(0)?, r.get::<_, String>(1)?)))?
            .flatten()
            .map(|(ts, d)| {
                let mut v: Value = serde_json::from_str(&d).unwrap_or(json!({}));
                v["ts"] = json!(ts);
                v
            })
            .collect::<Vec<Value>>();
        Ok(out)
    }).await;
    match rows {
        Ok(changes) => Json(json!({"session": name, "measured": true, "n_considered": changes.len(), "limit": limit,
            "changes": changes, "note": "newest first; recorded when the task name shown for the worker changes"})).into_response(),
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"session": name, "measured": false, "n_considered": 0,
            "why_unmeasured": e.to_string()}))).into_response(),
    }
}

/// How long before a task was named a peer's message still counts as the
/// handoff that started it.
const HANDOFF_BEFORE_S: i64 = 300;

/// Filters for [`task_rows`]. Every field is optional.
#[derive(Default)]
struct TaskQuery<'a> {
    session: Option<&'a str>,
    q: Option<&'a str>,
    /// Match `q` against task names only. Default: names, card ids and the
    /// text of the messages the worker received during the task.
    names_only: bool,
    card: Option<&'a str>,
    /// Only tasks still running at or after this time (unix seconds): the
    /// timeline's window.
    since: Option<f64>,
    /// A task's start time: `locate_index` is where it sits in this result.
    locate: Option<f64>,
    /// Add `handoff`: the peer worker's message that started this task.
    handoffs: bool,
    asc: bool,
    limit: i64,
    offset: i64,
}

/// A task's messages are what a person, a peer worker, a schedule or a chat
/// sent the worker while it ran: the Tasks detail's kinds. SQL literals, from
/// constants only.
fn task_msg_types_sql() -> String {
    crate::api::history::HUMAN_TYPES.iter().chain(["session", "schedule", "chat"].iter())
        .map(|t| format!("'{t}'")).collect::<Vec<_>>().join(",")
}

/// A short excerpt of `text` around the first case-insensitive hit of `q`.
fn task_snippet(text: &str, q: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let lower: String = text.to_lowercase();
    let at = if lower.chars().count() == chars.len() {
        lower.find(&q.to_lowercase()).map(|b| lower[..b].chars().count()).unwrap_or(0)
    } else { 0 };
    let from = at.saturating_sub(60);
    let to = (at + q.chars().count() + 100).min(chars.len());
    let body: String = chars[from..to].iter().collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{}{}{}", if from > 0 { "…" } else { "" }, body, if to < chars.len() { "…" } else { "" })
}

/// The Tasks tab's rows: every recorded task, one per `task.renamed` row, with
/// `ended` set to when the same worker took its next task (null for its current
/// one). Each row carries its message count, its card's title and status, and
/// (when `q` is set) where the search matched. Returns the total that matched,
/// the requested page and, with `locate`, that task's index.
fn task_rows(c: &rusqlite::Connection, f: &TaskQuery) -> rusqlite::Result<(i64, Vec<Value>, Option<i64>)> {
    use rusqlite::types::Value as Sv;
    let mut params: Vec<Sv> = Vec::new();
    let mut bind = |v: Sv| { params.push(v); format!("?{}", params.len()) };
    // The message window matches the detail's: from TASK_LEAD_S before the task
    // was named (the message that named it) to when the next task started.
    let win = format!("m.session = r.session AND m.ts >= CAST((r.ts - 120) * 1000 AS INTEGER) \
                       AND m.ts < CAST(COALESCE(r.ended, 1e11) * 1000 AS INTEGER) AND m.type IN ({})", task_msg_types_sql());
    let mut filt = String::new();
    if let Some(s) = f.session.filter(|s| !s.is_empty()) {
        filt.push_str(&format!(" AND r.session = {}", bind(Sv::Text(s.to_string()))));
    }
    if let Some(card) = f.card.filter(|s| !s.is_empty()) {
        filt.push_str(&format!(" AND r.card = {}", bind(Sv::Text(card.to_string()))));
    }
    if let Some(since) = f.since {
        filt.push_str(&format!(" AND COALESCE(r.ended, 1e11) >= {}", bind(Sv::Real(since))));
    }
    let q = f.q.map(str::trim).filter(|q| !q.is_empty());
    let mut like = None;
    if let Some(q) = q {
        let lit = q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        let n = bind(Sv::Text(format!("%{lit}%")));
        filt.push_str(&if f.names_only {
            format!(" AND r.name LIKE {n} ESCAPE '\\'")
        } else {
            format!(" AND (r.name LIKE {n} ESCAPE '\\' OR r.card LIKE {n} ESCAPE '\\' \
                     OR EXISTS (SELECT 1 FROM cmd_history m WHERE {win} AND m.text LIKE {n} ESCAPE '\\'))")
        });
        like = Some(n);
    }
    let cte = "WITH t AS (SELECT id, ts, session, data, LEAD(ts) OVER (PARTITION BY session ORDER BY ts, id) AS ended \
               FROM session_events WHERE type='task.renamed'), \
               r AS (SELECT id, ts, session, data, ended, json_extract(data,'$.to') AS name, \
               COALESCE(json_extract(data,'$.card'),'') AS card FROM t)";
    let n_filter = params.len();
    let total: i64 = c.query_row(&format!("{cte} SELECT COUNT(*) FROM r WHERE 1=1{filt}"),
        rusqlite::params_from_iter(params.iter()), |r| r.get(0))?;
    let locate = match f.locate {
        Some(at) => {
            let mut lp = params.clone();
            lp.push(Sv::Real(at));
            let cmp = if f.asc { "<" } else { ">" };
            Some(c.query_row(&format!("{cte} SELECT COUNT(*) FROM r WHERE 1=1{filt} AND r.ts {cmp} ?{}", lp.len()),
                rusqlite::params_from_iter(lp.iter()), |r| r.get(0))?)
        }
        None => None,
    };
    let hit = match (&like, f.names_only) {
        (Some(n), false) => format!("(SELECT m.id FROM cmd_history m WHERE {win} AND m.text LIKE {n} ESCAPE '\\' ORDER BY m.ts LIMIT 1), \
                                     (SELECT substr(m.text, 1, 4000) FROM cmd_history m WHERE {win} AND m.text LIKE {n} ESCAPE '\\' ORDER BY m.ts LIMIT 1)"),
        _ => "NULL, NULL".to_string(),
    };
    // A handoff is a peer worker's message (type session, origin = the sender)
    // that arrived up to HANDOFF_BEFORE_S before the task was named, and not
    // after: a message that lands while a task runs started the NEXT one.
    let handoff = if f.handoffs {
        format!("(SELECT json_object('from', m.origin, 'message_id', m.id, 'ts', m.ts / 1000.0) FROM cmd_history m \
                 WHERE m.session = r.session AND m.type = 'session' AND m.origin != '' AND m.origin != r.session \
                 AND m.ts >= CAST((r.ts - {HANDOFF_BEFORE_S}) * 1000 AS INTEGER) AND m.ts <= CAST(r.ts * 1000 AS INTEGER) \
                 ORDER BY m.ts DESC LIMIT 1)")
    } else {
        "NULL".to_string()
    };
    let dir = if f.asc { "ASC" } else { "DESC" };
    let mut all = params.clone();
    debug_assert_eq!(all.len(), n_filter);
    all.push(Sv::Integer(f.limit));
    all.push(Sv::Integer(f.offset));
    let sql = format!("{cte} SELECT r.ts, r.session, r.data, r.ended, (SELECT COUNT(*) FROM cmd_history m WHERE {win}), {hit}, \
                       b.title, b.status, {handoff} FROM r LEFT JOIN issues b ON r.card != '' AND b.id = r.card \
                       WHERE 1=1{filt} ORDER BY r.ts {dir}, r.id {dir} LIMIT ?{} OFFSET ?{}", n_filter + 1, n_filter + 2);
    let mut st = c.prepare(&sql)?;
    let rows = st
        .query_map(rusqlite::params_from_iter(all.iter()), |r| {
            Ok((r.get::<_, f64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<f64>>(3)?,
                r.get::<_, i64>(4)?, r.get::<_, Option<i64>>(5)?, r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?, r.get::<_, Option<String>>(8)?, r.get::<_, Option<String>>(9)?))
        })?
        .flatten()
        .map(|(ts, session, d, ended, n_msgs, msg_id, msg_text, card_title, card_status, handoff)| {
            let d: Value = serde_json::from_str(&d).unwrap_or(json!({}));
            let mut row = json!({"session": session, "task": d["to"], "previous": d["from"], "source": d["source"],
                   "card": d["card"], "ts": ts, "ended": ended, "messages": n_msgs,
                   "card_title": card_title, "card_status": card_status});
            if let Some(h) = handoff.and_then(|h| serde_json::from_str::<Value>(&h).ok()) {
                row["handoff"] = h;
            }
            if let Some(q) = q {
                let ql = q.to_lowercase();
                let mut hits = Vec::new();
                if d["to"].as_str().unwrap_or("").to_lowercase().contains(&ql) { hits.push("task"); }
                if d["card"].as_str().unwrap_or("").to_lowercase().contains(&ql) { hits.push("card"); }
                if msg_id.is_some() { hits.push("message"); }
                row["match"] = json!({"in": hits, "message_id": msg_id,
                    "snippet": msg_text.map(|t| task_snippet(&t, q))});
            }
            row
        })
        .collect();
    Ok((total, rows, locate))
}

/// GET /api/task-history?session=&q=&in=names|all&card=&since=&locate=&order=asc|desc&limit=&offset=:
/// every worker's recorded tasks (the Tasks tab). Oldest first by default.
/// These are the task names a worker's model gave its work, which is not the
/// board: a row links to a card only when the worker named it from one.
pub async fn task_list(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let limit = q.get("limit").and_then(|v| v.parse::<i64>().ok()).unwrap_or(100).clamp(1, 1000);
    let offset = q.get("offset").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0).max(0);
    let asc = q.get("order").map(String::as_str) != Some("desc");
    let names_only = q.get("in").map(String::as_str) == Some("names");
    let since = q.get("since").and_then(|v| v.parse::<f64>().ok());
    let locate = q.get("locate").and_then(|v| v.parse::<f64>().ok());
    let handoffs = q.get("handoffs").map(String::as_str) == Some("1");
    let st = state.store.clone();
    let _ = tokio::task::spawn_blocking(move || legacy_sessions_array(&st)).await;
    let (session, text, card) = (q.get("session").cloned(), q.get("q").cloned(), q.get("card").cloned());
    let res = state
        .store
        .read_async(move |c| {
            let f = TaskQuery { session: session.as_deref(), q: text.as_deref(), names_only, card: card.as_deref(),
                                since, locate, handoffs, asc, limit, offset };
            let (total, mut rows, at) = task_rows(c, &f)?;
            // A worker whose board is off has no cards to link: say so per row
            // rather than leaving the card slot looking merely empty.
            let mut off = std::collections::HashMap::new();
            for r in rows.iter_mut() {
                let s = r["session"].as_str().unwrap_or("").to_string();
                let v = *off.entry(s.clone()).or_insert_with(|| crate::api::board_lifecycle::board_unused(&s));
                r["board_off"] = json!(v);
            }
            Ok((total, rows, at))
        })
        .await;
    match res {
        Ok((total, tasks, at)) => Json(json!({"measured": true, "n_considered": total, "total": total, "offset": offset,
            "limit": limit, "order": if asc { "asc" } else { "desc" }, "search_in": if names_only { "names" } else { "all" },
            "locate_index": at, "tasks": tasks,
            "note": "one row per task a worker took on, recorded when its task name changed; ended is when it took the next one. Tasks are not board cards; card is set only when the worker named the task from one"}))
            .into_response(),
        Err(e) => {
            tracing::warn!(target: "amux::sessions", error = %e, verdict = "task_list_failed", "could not read the task history");
            (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"measured": false, "n_considered": 0, "why_unmeasured": e.to_string()})))
                .into_response()
        }
    }
}

/// The task a worker was on at `at` (unix seconds): its latest task named no
/// later than TASK_LEAD_S after `at`, the same window the Tasks detail uses
/// (a message just before its task was named belongs to that task).
fn task_at(c: &rusqlite::Connection, session: &str, at: f64) -> rusqlite::Result<Option<Value>> {
    let mut st = c.prepare_cached(
        "SELECT ts, data FROM session_events WHERE type='task.renamed' AND session=?1 AND ts <= ?2 + 120 ORDER BY ts DESC, id DESC LIMIT 1",
    )?;
    let mut rows = st.query(rusqlite::params![session, at])?;
    let Some(r) = rows.next()? else { return Ok(None) };
    let (ts, d): (f64, String) = (r.get(0)?, r.get(1)?);
    let d: Value = serde_json::from_str(&d).unwrap_or(json!({}));
    Ok(Some(json!({"session": session, "ts": ts, "task": d["to"], "card": d["card"]})))
}

/// GET /api/task-history/at?at=<worker>@<unix s>,...: the task each worker was
/// on at each time (null when it had none yet). The Messages tab's "during"
/// chips and `amux requests` use it. At most 500 pairs.
pub async fn task_at_batch(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let pairs: Vec<(String, f64, String)> = q.get("at").map(String::as_str).unwrap_or("").split(',')
        .filter_map(|p| {
            let (s, t) = p.trim().rsplit_once('@')?;
            Some((s.to_string(), t.parse::<f64>().ok()?, p.trim().to_string()))
        })
        .take(500)
        .collect();
    let n = pairs.len();
    let res = state.store.read_async(move |c| {
        let mut out = serde_json::Map::new();
        for (s, t, key) in &pairs {
            out.insert(key.clone(), task_at(c, s, *t)?.unwrap_or(Value::Null));
        }
        Ok(out)
    }).await;
    match res {
        Ok(m) => Json(json!({"measured": true, "n_considered": n, "tasks": m})).into_response(),
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"measured": false, "n_considered": 0, "why_unmeasured": e.to_string()}))).into_response(),
    }
}

/// `git@github.com:o/r.git` or `https://github.com/o/r(.git)` -> `https://github.com/o/r`.
fn web_repo_url(remote: &str) -> Option<String> {
    let r = remote.trim().trim_end_matches(".git");
    if let Some(rest) = r.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        return Some(format!("https://{host}/{path}"));
    }
    (r.starts_with("https://") || r.starts_with("http://")).then(|| r.to_string())
}

/// How long a Tasks git read may run before it reports unmeasured.
pub(crate) const TASK_GIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// (sha, unix s, subject, MSG ids cited)
type TaskCommit = (String, i64, String, Vec<String>);

/// Commits on origin/main of `repo` that `session` made in [since, until):
/// matched by its `Amux-Session:` trailer and committer time. (sha, unix s,
/// subject, MSG ids cited). origin/main as last fetched; no fetch here.
fn commits_during(repo: &std::path::Path, session: &str, since: f64, until: f64) -> Result<Vec<TaskCommit>, String> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(repo)
        .args(["log", &crate::base_ref::remote_of(repo), "--max-count=200", "--fixed-strings"])
        .arg(format!("--since=@{}", since as i64)).arg(format!("--until=@{}", until as i64))
        .arg(format!("--grep=Amux-Session: {session}"))
        .arg("--format=%H%x1f%ct%x1f%s%x1f%B%x1e")
        .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    // Bounded: this file serves the fleet list, and a git that hangs on a
    // locked or networked repo must not hold a request (AF-300/AF-301).
    let out = run_bounded_output(cmd, TASK_GIT_BUDGET, "task-commits")
        .ok_or_else(|| format!("git log did not finish within {}s", TASK_GIT_BUDGET.as_secs()))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().chars().take(300).collect());
    }
    let msg_id = regex::Regex::new(r"MSG-(\d+)").expect("static regex");
    Ok(String::from_utf8_lossy(&out.stdout).split('\x1e').filter_map(|rec| {
        let mut f = rec.trim_start_matches('\n').splitn(4, '\x1f');
        let (sha, ct, subj, body) = (f.next()?, f.next()?, f.next()?, f.next().unwrap_or(""));
        // The grep is a substring match; keep only this worker's exact trailer.
        if !body.lines().any(|l| l.trim() == format!("Amux-Session: {session}")) { return None; }
        let mut ids: Vec<String> = msg_id.captures_iter(body).map(|c| format!("MSG-{}", &c[1])).collect();
        ids.dedup();
        Some((sha.to_string(), ct.parse().ok()?, subj.to_string(), ids))
    }).collect())
}

/// The worker's repository: its worktree or dir, at the repo's top level.
pub(crate) fn worker_repo(session: &str) -> Option<std::path::PathBuf> {
    let env = crate::api::session_verbs::parse_env(session);
    let dir = ["CC_WORKTREE_PATH", "CC_DIR"].iter().filter_map(|k| env.get(k)).map(|v| v.trim_matches('\'').trim_matches('"').to_string())
        .find(|d| !d.is_empty() && std::path::Path::new(d).is_dir())?;
    let mut cmd = std::process::Command::new("git");
    cmd.args(["-C", &dir, "rev-parse", "--show-toplevel"])
        .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let out = run_bounded_output(cmd, TASK_GIT_BUDGET, "task-repo")?;
    let top = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !top.is_empty() {
        return Some(std::path::PathBuf::from(top));
    }
    // A scratch terminal's folder is no repository: its work is in a checkout inside it, or in
    // a worktree elsewhere. Asked in its own folder, git had nothing to say and every request
    // it had landed read "open" for good, so no scratch worker could be seen to finish.
    let known = crate::api::session_verbs::meta_str(&crate::api::session_verbs::load_meta(session), WORK_REPO_KEY);
    let inside = || std::fs::read_dir(&dir).ok()?.flatten().map(|e| e.path()).find(|p| p.join(".git").exists());
    let served = || std::env::var("AMUX_REPO_DIR").ok().filter(|d| crate::api::work::is_work(session) && std::path::Path::new(d).join(".git").exists());
    Some(if !known.is_empty() && std::path::Path::new(&known).is_dir() { known.into() }
        else if let Some(p) = inside() { p }
        else { served().map(std::path::PathBuf::from).unwrap_or_else(|| dir.into()) })
}

/// The repository a worker was last seen to commit in (`runtime_jobs::release_keeper`).
pub(crate) const WORK_REPO_KEY: &str = "work_repo";

/// GET /api/task-history/links?session=&ts=: what one task connects to beyond
/// its messages and card. `commits`: the worker's commits on origin/main while
/// the task ran (each with the MSG ids it cites). `requests`: owner requests
/// to this worker that were closed or landed while it ran. `handoff`: the peer
/// message that started it. Each part says whether it was measured.
pub async fn task_links(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(session) = q.get("session").filter(|s| !s.is_empty()).cloned() else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "session is required", "measured": false, "n_considered": 0}))).into_response();
    };
    let Some(ts) = q.get("ts").and_then(|v| v.parse::<f64>().ok()) else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "ts is required", "measured": false, "n_considered": 0}))).into_response();
    };
    let who = session.clone();
    let task = state.store.read_async(move |c| {
        let mut st = c.prepare(
            "SELECT t.ts, t.data, (SELECT MIN(n.ts) FROM session_events n WHERE n.type='task.renamed' AND n.session=t.session AND (n.ts > t.ts OR (n.ts = t.ts AND n.id > t.id))) \
             FROM session_events t WHERE t.type='task.renamed' AND t.session=?1 AND ABS(t.ts - ?2) < 0.001 LIMIT 1",
        )?;
        let row = st.query_row(rusqlite::params![who, ts], |r| Ok((r.get::<_, f64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<f64>>(2)?))).ok();
        let Some((start, d, ended)) = row else { return Ok(None) };
        let handoff: Option<String> = c.query_row(&format!(
            "SELECT json_object('from', m.origin, 'message_id', m.id, 'ts', m.ts / 1000.0) FROM cmd_history m \
             WHERE m.session = ?1 AND m.type = 'session' AND m.origin != '' AND m.origin != ?1 \
             AND m.ts >= CAST((?2 - {HANDOFF_BEFORE_S}) * 1000 AS INTEGER) AND m.ts <= CAST(?2 * 1000 AS INTEGER) ORDER BY m.ts DESC LIMIT 1"),
            rusqlite::params![who, start], |r| r.get(0)).ok();
        // Owner messages to this worker, to name the requests a close refers to.
        let mut st = c.prepare("SELECT id, substr(text, 1, 200) FROM cmd_history WHERE session = ?1 AND ts >= ?2")?;
        let owner: std::collections::HashMap<i64, String> = st
            .query_map(rusqlite::params![who, ((start - 30.0 * 86400.0) * 1000.0) as i64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .flatten().collect();
        let end = ended.unwrap_or(f64::MAX);
        // What the task made: the cards and schedules this worker created
        // while it ran, and its last finished turn, whose reply says what it
        // answered or reported.
        let span = ((start - 120.0) as i64, end.min(9e15) as i64);
        let cards: Vec<Value> = c.prepare(
            "SELECT id, title, status FROM issues WHERE creator = ?1 AND created >= ?2 AND created < ?3 ORDER BY created LIMIT 50",
        )
        .and_then(|mut st| st.query_map(rusqlite::params![who, span.0, span.1], |r| {
            Ok(json!({"id": r.get::<_, String>(0)?, "title": r.get::<_, String>(1)?, "status": r.get::<_, Option<String>>(2)?}))
        }).map(|rows| rows.flatten().collect()))
        .unwrap_or_default();
        let schedules: Vec<Value> = c.prepare(
            "SELECT id, title, COALESCE(schedule_expr, ''), COALESCE(kind, ''), enabled FROM schedules \
             WHERE created_by = ?1 AND created >= ?2 AND created < ?3 AND COALESCE(deleted, 0) = 0 ORDER BY created LIMIT 50",
        )
        .and_then(|mut st| st.query_map(rusqlite::params![format!("worker:{who}"), span.0, span.1], |r| {
            Ok(json!({"id": r.get::<_, String>(0)?, "title": r.get::<_, String>(1)?, "when": r.get::<_, String>(2)?,
                "kind": r.get::<_, String>(3)?, "enabled": r.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0}))
        }).map(|rows| rows.flatten().collect()))
        .unwrap_or_default();
        let stop: Option<(f64, String)> = c.query_row(
            "SELECT ts, COALESCE(json_extract(data,'$.session_id'),'') FROM session_events \
             WHERE session = ?1 AND type = 'session.native_status' AND json_extract(data,'$.event') = 'Stop' \
             AND ts >= ?2 AND ts < ?3 ORDER BY ts DESC LIMIT 1",
            rusqlite::params![who, start, end], |r| Ok((r.get(0)?, r.get(1)?))).ok();
        Ok(Some((start, serde_json::from_str::<Value>(&d).unwrap_or(json!({})), ended, handoff, owner, (cards, schedules, stop))))
    }).await;
    let (start, data, ended, handoff, owner, (cards, schedules, stop)) = match task {
        Ok(Some(t)) => t,
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({"error": "no such task", "session": session, "ts": ts, "measured": false, "n_considered": 0}))).into_response(),
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"measured": false, "n_considered": 0, "why_unmeasured": e.to_string()}))).into_response(),
    };
    let until = ended.unwrap_or_else(|| chrono::Utc::now().timestamp() as f64 + 60.0);
    let sess = session.clone();
    let git = tokio::task::spawn_blocking(move || {
        let repo = worker_repo(&sess).ok_or_else(|| "the worker has no git checkout".to_string())?;
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(&repo).args(["remote", "get-url", "origin"])
            .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let url = run_bounded_output(cmd, TASK_GIT_BUDGET, "task-remote")
            .and_then(|o| web_repo_url(&String::from_utf8_lossy(&o.stdout)));
        let commits = commits_during(&repo, &sess, start - 120.0, until)?;
        Ok::<_, String>((repo, url, commits))
    }).await.unwrap_or_else(|e| Err(e.to_string()));
    // Requests closed by hand while the task ran (`amux requests close`).
    let closed: Value = std::fs::read_to_string(crate::api::session_verbs::home().join("requests-closed.json")).ok()
        .and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    let mut requests: Vec<Value> = closed.as_object().into_iter().flatten().filter_map(|(id, c)| {
        let mid: i64 = id.parse().ok()?;
        let text = owner.get(&mid)?;
        let at = c["at"].as_f64()?;
        (at >= start - 120.0 && at < until).then(|| json!({"id": format!("MSG-{mid}"), "how": "closed", "reason": c["reason"], "sha": c["sha"], "at": at, "text": text}))
    }).collect();
    let mut commits_json = Vec::new();
    let (commits_measured, why, repo_s) = match &git {
        Ok((repo, url, commits)) => {
            for (sha, ct, subj, ids) in commits {
                for id in ids {
                    if let Some(text) = id.strip_prefix("MSG-").and_then(|n| n.parse::<i64>().ok()).and_then(|n| owner.get(&n)) {
                        if !requests.iter().any(|r| r["id"] == json!(id)) {
                            requests.push(json!({"id": id, "how": "landed", "sha": sha, "at": ct, "text": text}));
                        }
                    }
                }
                commits_json.push(json!({"sha": sha, "ts": ct, "subject": subj, "requests": ids,
                    "url": url.as_ref().map(|u| format!("{u}/commit/{sha}"))}));
            }
            (true, Value::Null, json!(repo.display().to_string()))
        }
        Err(e) => {
            tracing::info!(target: "amux::sessions", session = %session, error = %e, measured = false, verdict = "task_links_commits_unmeasured", "task commits could not be read");
            (false, json!(e), Value::Null)
        }
    };
    requests.sort_by(|a, b| a["at"].as_f64().partial_cmp(&b["at"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    let reply = task_reply(start, stop).await;
    let outcome = json!({"reply": reply, "cards": cards, "schedules": schedules,
        "note": "cards and schedules this worker created while the task ran; reply is the last thing its last finished turn said"});
    Json(json!({"measured": true, "n_considered": commits_json.len() + requests.len(), "session": session, "outcome": outcome,
        "task": data["to"], "ts": start, "ended": ended, "repo": repo_s,
        "commits": commits_json, "commits_measured": commits_measured, "commits_why_unmeasured": why,
        "commits_note": "origin/main as last fetched, matched by this worker's Amux-Session trailer and committer time",
        "requests": requests, "handoff": handoff.and_then(|h| serde_json::from_str::<Value>(&h).ok())})).into_response()
}

/// The task's last finished turn's reply, read from its transcript, or why it
/// could not be: a running task has no finished turn yet, and a worker with no
/// Claude Code transcript (Codex, a shell) has nothing to read.
async fn task_reply(start: f64, stop: Option<(f64, String)>) -> Value {
    let Some((at, sid)) = stop else {
        return json!({"measured": false, "why_unmeasured": "no turn of this task has finished yet"});
    };
    if sid.is_empty() {
        return json!({"measured": false, "why_unmeasured": "the turn's stop named no transcript"});
    }
    let text = tokio::task::spawn_blocking(move || {
        let path = transcript_for(&sid)?;
        last_assistant_text_in_file(&path, start - 5.0, at + 5.0)?.0
    })
    .await
    .ok()
    .flatten();
    match text {
        Some(t) => json!({"measured": true, "at": at, "text": t.chars().take(4000).collect::<String>()}),
        None => json!({"measured": false, "at": at, "why_unmeasured": "the transcript for that turn could not be read"}),
    }
}

/// One owner request and where it stands, as `amux requests <worker>` reports it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OwnerRequest {
    pub id: i64,
    pub ts_ms: i64,
    pub text: String,
    /// open | on-main | live | closed
    pub status: &'static str,
    pub evidence: String,
}

/// A bare acknowledgement is not a request (same list as `amux requests`).
pub(crate) fn is_ack(text: &str) -> bool {
    static ACK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^\s*(continue|go|go on|keep going|ok(ay)?|k|yes|yep|y|no|nope|sure|thanks?( you)?|ty|done|proceed|do it|lgtm|nice|great|cool|good)\W*$")
            .expect("static regex")
    });
    text.trim().chars().count() < 4 || ACK.is_match(text)
}

/// Classify owner messages the way `amux requests` does (AF-1060): a request
/// a commit on origin/main cites is on main, and live when the running build
/// contains it; one closed by hand is closed; anything else is open. `landed`
/// maps MSG id -> sha cited on origin/main; `closed` maps id -> (reason, sha);
/// `is_live` is None when the repo is not the one this server deploys.
pub(crate) fn classify_requests(
    msgs: Vec<(i64, i64, String)>,
    landed: &std::collections::HashMap<i64, String>,
    closed: &std::collections::HashMap<i64, (String, Option<String>)>,
    is_live: &dyn Fn(&str) -> Option<bool>,
    answered: &std::collections::HashMap<i64, String>,
) -> Vec<OwnerRequest> {
    msgs.into_iter()
        .filter(|(_, _, text)| !is_ack(text) && !text.contains(&format!("{} MSG-", super::pipelines_priority::NOTE)))
        .map(|(id, ts_ms, text)| {
            let sha = landed.get(&id).cloned().or_else(|| closed.get(&id).and_then(|c| c.1.clone()));
            let (status, evidence) = match (&sha, closed.get(&id)) {
                (None, Some((reason, _))) => ("closed", reason.clone()),
                (Some(sha), _) => match is_live(sha) {
                    Some(true) => ("live", sha.chars().take(9).collect()),
                    _ => ("on-main", sha.chars().take(9).collect()),
                },
                // A question the worker answered in a turn of its own (AF-1059).
                (None, None) => match answered.get(&id) {
                    Some(reply) => ("answered", reply.clone()),
                    None => ("open", String::new()),
                },
            };
            let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
            OwnerRequest { id, ts_ms, text, status, evidence }
        })
        .collect()
}

/// A message that asks something rather than tells the worker to do something
/// (AF-1059). Only these can be closed by being answered; an ask still needs a
/// commit or `amux requests close`.
pub(crate) fn is_question(text: &str) -> bool {
    let t = text.trim();
    let words: Vec<String> = t.split_whitespace().take(2)
        .map(|w| w.to_lowercase().trim_matches(|c: char| !c.is_alphanumeric() && c != '\'').to_string()).collect();
    let (first, second) = (words.first().map_or("", String::as_str), words.get(1).map_or("", String::as_str));
    // A request phrased as a question is still a request (land review F2):
    // "can you fix X?" must stay open until something is done about it.
    if matches!(first, "can" | "could" | "would" | "will" | "should" | "shall" | "please" | "pls" | "plz")
        && (matches!(second, "you" | "u" | "we" | "ya") || matches!(first, "please" | "pls" | "plz"))
    {
        return false;
    }
    if t.ends_with('?') {
        return true;
    }
    matches!(first, "how" | "hows" | "how's" | "what" | "whats" | "what's" | "why" | "when" | "where" | "which" | "who"
        | "is" | "are" | "does" | "did" | "was" | "were" | "has" | "have")
}

/// The last thing the assistant SAID (text, not tool calls) in a Claude Code
/// transcript between two unix times. One JSON object per line.
#[cfg(test)]
pub(crate) fn last_assistant_text(jsonl: &str, from: f64, to: f64) -> Option<String> {
    let mut last = None;
    for line in jsonl.lines() {
        if let Some(text) = assistant_text_in_window(line, from, to) {
            last = Some(text);
        }
    }
    last
}

/// [`last_assistant_text`] over a transcript file, and what reading it cost. Only the stretch
/// around the window is read (transcript_seek.rs).
fn last_assistant_text_in_file(path: &std::path::Path, from: f64, to: f64) -> Option<(Option<String>, super::transcript_seek::Cost)> {
    let mut last = None;
    let cost = super::transcript_seek::for_assistant_lines(path, from, to, |line| {
        let text = assistant_text_in_window(line, from, to);
        let said = text.is_some();
        last = text.or(last.take());
        said
    })
    .ok()?;
    Some((last, cost))
}

/// The assistant text on one transcript line, when its timestamp is in the
/// window. The type and timestamp are read off the raw line first, so the
/// full JSON parse runs only for the lines that can answer (AF-1081).
fn assistant_text_in_window(line: &str, from: f64, to: f64) -> Option<String> {
    let at = super::transcript_seek::assistant_time(line)?;
    if at < from || at > to {
        return None;
    }
    let e: Value = serde_json::from_str(line).ok()?;
    if e["type"] != "assistant" {
        return None;
    }
    let at = e["timestamp"].as_str().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())?.timestamp_millis() as f64 / 1000.0;
    if at < from || at > to {
        return None;
    }
    let text: String = e["message"]["content"].as_array().into_iter().flatten()
        .filter(|c| c["type"] == "text").filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join(" ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

/// Each open question and the window its answer must fall in: (id, asked at,
/// the owner's NEXT message to this worker, any message, a bare "continue"
/// included, since it also lands in that turn). Unix seconds; `settled` is true
/// for a request a commit or a close already decided.
pub(crate) fn question_windows(msgs: &[(i64, i64, String)], settled: &dyn Fn(i64) -> bool) -> Vec<(i64, f64, f64)> {
    let mut asc: Vec<&(i64, i64, String)> = msgs.iter().collect();
    asc.sort_by_key(|m| m.1);
    asc.iter().enumerate()
        .filter(|(_, m)| !is_ack(&m.2) && is_question(&m.2) && !settled(m.0))
        .map(|(i, m)| (m.0, m.1 as f64 / 1000.0, asc.get(i + 1).map_or(f64::INFINITY, |n| n.1 as f64 / 1000.0)))
        .collect()
}

/// The question's OWN turn from the worker's (ts, event, session_id) events
/// in time order (land review F1): the first prompt submitted at or after the
/// question arrived, then the first Stop after that submit, and only if it
/// stopped before the owner's next message. A Stop belonging to a turn already
/// running when the question came in is never taken. Returns (began, stop, sid).
/// Each question's own-turn stop, from one ts-sorted scan of the turn events.
/// A window `(id, asked_at, next, until)` sees exactly the events a query for
/// `ts >= asked_at - 5 AND ts < until` returned (AF-1081).
pub(crate) fn stops_in_windows(events: &[(f64, String, String)], windows: &[(i64, f64, f64, f64)]) -> Vec<(i64, f64, f64, String)> {
    windows.iter().filter_map(|&(id, at, next, until)| {
        let a = events.partition_point(|e| e.0 < at - 5.0);
        let b = events.partition_point(|e| e.0 < until);
        own_turn_stop(&events[a..b.max(a)], at, next).map(|(began, stop, sid)| (id, began, stop, sid))
    }).collect()
}

pub(crate) fn own_turn_stop(events: &[(f64, String, String)], asked_at: f64, next: f64) -> Option<(f64, f64, String)> {
    let began = events.iter().find(|(ts, ev, _)| *ts >= asked_at - 5.0 && ev == "UserPromptSubmit")?.0;
    let (stop, _, sid) = events.iter().find(|(ts, ev, _)| *ts > began && ev == "Stop")?;
    // The Stop must come after the question too (land review F3): the 5 s
    // tolerance on the submit would otherwise admit a short turn that began
    // just before the question and ended before it arrived.
    (*stop > asked_at && *stop < next).then(|| (began, *stop, sid.clone()))
}

/// Whether a transcript not found this long ago is still taken as absent. Short,
/// because a session that has just started writes its file moments later.
fn absence_holds(age: Option<std::time::Duration>) -> bool {
    age.is_some_and(|a| a < std::time::Duration::from_secs(300))
}

/// Find a Claude Code transcript by its session id under ~/.claude/projects.
pub(crate) fn transcript_for(session_id: &str) -> Option<std::path::PathBuf> {
    if session_id.is_empty() || session_id.contains('/') {
        return None;
    }
    // A transcript does not move, and the search stats every project folder
    // (8,257 on 2026-10-31), so a found path is kept (AF-1081).
    static FOUND: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, std::path::PathBuf>>> =
        std::sync::LazyLock::new(Default::default);
    if let Some(p) = FOUND.lock().ok().and_then(|m| m.get(session_id).cloned()).filter(|p| p.is_file()) {
        return Some(p);
    }
    // A transcript that is not there costs the full walk (9,341 folders on
    // 2026-12-22, two thirds of the server's stat calls in a profile), and the
    // worker cards ask again on every refresh, so an absence is kept a while.
    static ABSENT: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>> =
        std::sync::LazyLock::new(Default::default);
    if ABSENT.lock().is_ok_and(|m| absence_holds(m.get(session_id).map(|t| t.elapsed()))) {
        return None;
    }
    let root = std::path::PathBuf::from(std::env::var("HOME").ok()?).join(".claude").join("projects");
    let Some(found) = std::fs::read_dir(root).ok()?.flatten()
        .map(|d| d.path().join(format!("{session_id}.jsonl")))
        .find(|p| p.is_file())
    else {
        if let Ok(mut m) = ABSENT.lock() {
            m.retain(|_, t| absence_holds(Some(t.elapsed())));
            m.insert(session_id.to_string(), std::time::Instant::now());
        }
        return None;
    };
    if let Ok(mut m) = FOUND.lock() {
        m.insert(session_id.to_string(), found.clone());
    }
    Some(found)
}

/// GET /api/task-history/requests?session=&days=7: the owner's requests to one
/// worker and where each stands, so the worker card can answer "is it done"
/// without anyone asking (AF-1060). Same rules as `amux requests <worker>`:
/// cited by a commit on origin/main is on main (live when the running build
/// has it, and only for the repo this server deploys); closed with `amux
/// requests close` is closed; the rest are open. Cached a minute per worker.
/// One git read per (command, repo, window) for 60 s, shared by every caller
/// (AF-1081). The dashboard asks for every worker card at once and ~40 lanes
/// share the mixpeek checkout, so each ran its own git log at the same moment:
/// 0.8 s alone, ~5 s each under that contention. A per-key lock makes the
/// concurrent callers wait for the one read instead of each spawning their
/// own; a failed read is not kept, so the next caller tries again.
fn shared_git_stdout(key: String, read: impl FnOnce() -> Option<String>) -> Option<std::sync::Arc<String>> {
    type Slot = std::sync::Arc<std::sync::Mutex<Option<(std::time::Instant, std::sync::Arc<String>)>>>;
    static SLOTS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, Slot>>> =
        std::sync::LazyLock::new(Default::default);
    let slot = SLOTS.lock().ok()?.entry(key).or_default().clone();
    let mut held = slot.lock().ok()?;
    if let Some((at, out)) = held.as_ref() {
        if at.elapsed() < std::time::Duration::from_secs(60) {
            return Some(out.clone());
        }
    }
    let out = std::sync::Arc::new(read()?);
    *held = Some((std::time::Instant::now(), out.clone()));
    Some(out)
}

/// The answer per (session, days), with when it was computed.
static OWNER_REQUESTS_CACHE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Value)>>> =
    std::sync::LazyLock::new(Default::default);
/// Keys whose refresh is running, so an expired answer starts one refresh.
static OWNER_REQUESTS_REFRESHING: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// What a GET does with the cached answer for its key (AF-1081).
#[derive(Debug, PartialEq)]
pub(crate) enum CachedAnswer {
    /// Under 60 s old: serve it.
    Fresh,
    /// Older: serve it now and refresh behind the reply, so a card never waits
    /// on git (the first read per repo still took 1.5-2.8 s on a loaded box
    /// after the shared read, 2026-10-31).
    Stale,
    /// Nothing cached (the first call after a restart): answer "computing"
    /// at once and compute behind the reply (AF-1083).
    Missing,
}

/// How long one worker's owner-request count is served without a refresh.
/// Hog RCA 20261031-084253: at 60 s every open dashboard re-read cmd_history
/// and git log for each worker card every minute, and owner_requests was
/// 15.5% of the server's busy samples while it ran at 448% on two ticks. A
/// count of your open asks does not need minute freshness; a stale answer is
/// still served at once and refreshed behind it.
pub(crate) const OWNER_REQUESTS_FRESH: std::time::Duration = std::time::Duration::from_secs(300);

pub(crate) fn cached_answer(age: Option<std::time::Duration>) -> CachedAnswer {
    match age {
        Some(a) if a < OWNER_REQUESTS_FRESH => CachedAnswer::Fresh,
        Some(_) => CachedAnswer::Stale,
        None => CachedAnswer::Missing,
    }
}

pub async fn owner_requests(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let days = q.get("days").and_then(|v| v.parse::<f64>().ok()).unwrap_or(7.0).clamp(1.0, 30.0);
    // `sessions=a,b,c`: every worker card in one request (2026-12-09). The
    // dashboard asked once per card, 235 at a time, and one Mac app ran ~29
    // dashboards: ~29k requests an hour for answers this cache already held.
    if let Some(list) = q.get("sessions").filter(|s| !s.is_empty()) {
        let names: Vec<&str> = list.split(',').map(str::trim).filter(|n| !n.is_empty()).take(500).collect();
        let mut by = serde_json::Map::new();
        for name in &names {
            by.insert((*name).to_string(), owner_requests_one(&state, name.to_string(), days));
        }
        return Json(json!({"measured": true, "n_considered": names.len(), "days": days, "by": by})).into_response();
    }
    let Some(session) = q.get("session").filter(|s| !s.is_empty()).cloned() else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "session or sessions is required", "measured": false, "n_considered": 0}))).into_response();
    };
    Json(owner_requests_one(&state, session, days)).into_response()
}

/// One worker's cached answer, refreshing it behind the reply when it is stale
/// or missing (AF-1081, AF-1083).
pub(crate) fn owner_requests_one(state: &AppState, session: String, days: f64) -> Value {
    let key = format!("{session}|{days}");
    let cached = OWNER_REQUESTS_CACHE.lock().ok().and_then(|c| c.get(&key).cloned());
    let verdict = cached_answer(cached.as_ref().map(|(at, _)| at.elapsed()));
    if let (CachedAnswer::Fresh, Some((_, v))) = (&verdict, &cached) {
        return v.clone();
    }
    // Stale or missing: one refresh per key, behind the reply.
    let start = OWNER_REQUESTS_REFRESHING.lock().map(|mut r| r.insert(key.clone())).unwrap_or(false);
    if start {
        let k = key.clone();
        let who = session.clone();
        let state = state.clone();
        tokio::spawn(async move {
            // AT MOST FOUR COMPUTES AT ONCE (AF-1083). After a restart every
            // worker card asks at once with nothing cached; computing them all
            // inline held each request 34-74 s (13:35Z and 14:33Z, 2026-10-31)
            // and filled the read pool for every other endpoint.
            static COMPUTES: std::sync::LazyLock<tokio::sync::Semaphore> =
                std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(4));
            if let Ok(_permit) = COMPUTES.acquire().await {
                let _ = compute_owner_requests(state, who, days, k.clone()).await;
            }
            if let Ok(mut r) = OWNER_REQUESTS_REFRESHING.lock() {
                r.remove(&k);
            }
        });
    }
    match cached {
        Some((at, mut v)) => {
            v["cached_age_s"] = json!(at.elapsed().as_secs());
            v["refreshing"] = json!(true);
            v
        }
        // The dashboard ignores measured:false and asks again on its next pass.
        None => json!({"measured": false, "n_considered": 0, "session": session, "days": days, "computing": true,
            "why_unmeasured": "not computed since the server started; computing now, ask again in a few seconds"}),
    }
}

/// The ledger for one worker computed now, for a caller that needs it fresh
/// (the hourly request rollup). None when the compute failed.
pub(crate) async fn owner_requests_now(state: AppState, session: String, days: f64) -> Option<Value> {
    let key = format!("{session}|{days}");
    let _ = compute_owner_requests(state, session, days, key.clone()).await;
    OWNER_REQUESTS_CACHE.lock().ok().and_then(|c| c.get(&key).filter(|(at, _)| at.elapsed().as_secs() < 60).map(|(_, v)| v.clone()))
}

/// Compute the answer and cache it. Split from the handler so an expired
/// answer can be refreshed behind the reply.
async fn compute_owner_requests(state: AppState, session: String, days: f64, key: String) -> Response {
    // Per-phase wall time, in the answer and in a WARN past 1 s (AF-1081): the
    // cold GET was 3-6 s and the first fix aimed at the wrong phase.
    let t0 = std::time::Instant::now();
    let mut phases = serde_json::Map::new();
    let mut mark = |name: &str, since: &mut std::time::Instant| {
        phases.insert(format!("{name}_ms"), json!(since.elapsed().as_millis() as u64));
        *since = std::time::Instant::now();
    };
    let mut lap = std::time::Instant::now();
    let who = session.clone();
    let since_ms = ((chrono::Utc::now().timestamp() as f64 - days * 86400.0) * 1000.0) as i64;
    let msgs = state.store.read_async(move |c| {
        let human = crate::api::history::HUMAN_TYPES.iter().map(|t| format!("'{t}'")).collect::<Vec<_>>().join(",");
        let mut st = c.prepare(&format!(
            "SELECT id, ts, COALESCE(text,'') FROM cmd_history WHERE session = ?1 AND ts >= ?2 \
             AND COALESCE(type,'') IN ({human}) AND COALESCE(delivery,'') <> 'voided' AND {} = 'owner' ORDER BY ts DESC",
            crate::api::history::sender_sql()
        ))?;
        let rows = st.query_map(rusqlite::params![who, since_ms], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))?
            .flatten().collect::<Vec<_>>();
        Ok(rows)
    }).await;
    let msgs = match msgs {
        Ok(m) => m,
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"measured": false, "n_considered": 0, "why_unmeasured": e.to_string()}))).into_response(),
    };
    mark("messages", &mut lap);
    let closed: std::collections::HashMap<i64, (String, Option<String>)> =
        std::fs::read_to_string(crate::api::session_verbs::home().join("requests-closed.json")).ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .into_iter().flatten()
            .filter_map(|(id, c)| Some((id.parse().ok()?, (c["reason"].as_str().unwrap_or("").to_string(), c["sha"].as_str().map(str::to_string)))))
            .collect();
    let sess = session.clone();
    // Only THIS worker's requests: the log names every MSG id any lane cited,
    // and requests-closed.json holds every lane's closes; checking all of them
    // spawned hundreds of git processes a request (GET for desktop and amux-app
    // took over 60 s on 2026-10-30).
    let mine: std::collections::HashSet<i64> = msgs.iter().map(|m| m.0).collect();
    let closed_shas: Vec<String> = closed.iter().filter(|(id, _)| mine.contains(id)).filter_map(|(_, c)| c.1.clone()).collect();
    // No requests in the window: nothing for git to settle (AF-1081: the
    // dashboard asks for every worker card at once, and workers with none
    // were each spending 5 s in a git log contended by 40 others).
    let no_requests = msgs.is_empty();
    let git = tokio::task::spawn_blocking(move || {
        if no_requests {
            return Err("no owner requests in the window, so git was not read".to_string());
        }
        let repo = worker_repo(&sess).ok_or_else(|| "the worker has no git checkout".to_string())?;
        let base = crate::base_ref::remote_of(&repo);
        let log = shared_git_stdout(format!("log|{}|{}", repo.display(), days as i64), || {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C").arg(&repo).args(["log", &base, "--max-count=2000", "--format=%H%x1f%B%x1e"])
                .arg(format!("--since={} days ago", days as i64 + 3))
                .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
            run_bounded_output(cmd, TASK_GIT_BUDGET, "owner-requests").map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        }).ok_or_else(|| format!("git log did not finish within {}s", TASK_GIT_BUDGET.as_secs()))?;
        let msg_id = regex::Regex::new(r"MSG-(\d+)").expect("static regex");
        let mut landed = std::collections::HashMap::new();
        for rec in log.split('\x1e') {
            let Some((sha, body)) = rec.trim_start_matches('\n').split_once('\x1f') else { continue };
            for c in msg_id.captures_iter(body) {
                if let Ok(n) = c[1].parse::<i64>() {
                    if mine.contains(&n) {
                        landed.entry(n).or_insert_with(|| sha.trim().to_string());
                    }
                }
            }
        }
        // A closed request's sha counts only when it is on origin/main, as in
        // `amux requests` (land review F1): otherwise the request is closed.
        let mut closed_on_main = std::collections::HashSet::new();
        for sha in &closed_shas {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C").arg(&repo).args(["merge-base", "--is-ancestor", sha, &base])
                .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            if run_bounded_output(cmd, TASK_GIT_BUDGET, "owner-requests-closed").is_some_and(|o| o.status.success()) {
                closed_on_main.insert(sha.clone());
            }
        }
        // Live is a fact only about the repo this server is built from.
        let build = crate::activation::served().full.trim().to_string();
        let deploys = repo.join("crates").join("amux-server").is_dir() && !build.is_empty();
        let mut live = std::collections::HashMap::new();
        if deploys {
            // One rev-list over the window the log read, not a merge-base per
            // sha: a landed sha came from that window, so it is in the build
            // exactly when the build's history over the window lists it.
            let listed = shared_git_stdout(format!("rev-list|{}|{build}|{}", repo.display(), days as i64), || {
                let mut cmd = std::process::Command::new("git");
                cmd.arg("-C").arg(&repo).args(["rev-list", &build])
                    .arg(format!("--since={} days ago", days as i64 + 3))
                    .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
                run_bounded_output(cmd, TASK_GIT_BUDGET, "owner-requests-live").filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            });
            if let Some(listed) = listed {
                let in_build: std::collections::HashSet<String> = listed.lines().map(str::to_string).collect();
                for sha in landed.values() {
                    live.insert(sha.clone(), in_build.contains(sha));
                }
            }
            // Anything rev-list did not settle (a closed sha older than the
            // window, or every sha if rev-list failed) is asked per sha; both
            // sets are this worker's only, so that is a handful (land review F1).
            let pending: Vec<String> = landed.values().chain(closed_shas.iter())
                .filter(|s| !live.contains_key(*s)).cloned().collect::<std::collections::BTreeSet<_>>().into_iter().collect();
            for sha in &pending {
                let mut cmd = std::process::Command::new("git");
                cmd.arg("-C").arg(&repo).args(["merge-base", "--is-ancestor", sha, &build])
                    .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
                if let Some(o) = run_bounded_output(cmd, TASK_GIT_BUDGET, "owner-requests-live") {
                    live.insert(sha.clone(), o.status.success());
                }
            }
        }
        let name = repo.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        Ok::<_, String>((landed, deploys, live, name, closed_on_main))
    }).await.unwrap_or_else(|e| Err(e.to_string()));
    mark("git", &mut lap);
    let (landed, deploys, live, repo_name, closed_on_main, git_why) = match git {
        Ok((l, d, v, n, c)) => (l, d, v, n, c, Value::Null),
        Err(e) => (Default::default(), false, Default::default(), String::new(), Default::default(), json!(e)),
    };
    let closed: std::collections::HashMap<i64, (String, Option<String>)> = closed.into_iter()
        .map(|(id, (reason, sha))| (id, (reason, sha.filter(|s| closed_on_main.contains(s)))))
        .collect();
    // ANSWERED (AF-1059): a question whose own turn ended (a native Stop)
    // before the owner's next message to this worker, with the reply that turn
    // ended on. A turn the next message joined proves nothing, so it stays open.
    let questions = question_windows(&msgs, &|id| landed.contains_key(&id) || closed.contains_key(&id));
    let who = session.clone();
    let qs = questions.clone();
    let stops: Vec<(i64, f64, f64, String)> = state.store.read_async(move |c| {
        // Events up to the next message are all the rule can use; a day caps an open end.
        let windows: Vec<(i64, f64, f64, f64)> = qs.into_iter().map(|(id, at, next)| (id, at, next, next.min(at + 86_400.0))).collect();
        let (Some(lo), Some(hi)) = (
            windows.iter().map(|w| w.1 - 5.0).reduce(f64::min),
            windows.iter().map(|w| w.3).reduce(f64::max),
        ) else {
            return Ok(Vec::new());
        };
        // ONE scan over the span of every window, then each window is a slice
        // of it (AF-1081). A query per window re-read the overlapping day-long
        // windows: 1.5-2.8 s for 36-55 questions, against 0.3-0.8 s for one scan.
        let events: Vec<(f64, String, String)> = c.prepare(
            "SELECT ts, json_extract(data,'$.event'), COALESCE(json_extract(data,'$.session_id'),'') FROM session_events \
             WHERE session = ?1 AND type = 'session.native_status' AND ts >= ?2 AND ts < ?3 \
             AND json_extract(data,'$.event') IN ('UserPromptSubmit','Stop') ORDER BY ts",
        )?
        .query_map(rusqlite::params![who, lo, hi], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .flatten().collect();
        Ok(stops_in_windows(&events, &windows))
    }).await.unwrap_or_default();
    mark("turn_events", &mut lap);
    // A turn that has stopped never changes its reply, so each answer is read
    // from its transcript once, keyed by the message, the turn's session and
    // its stop (AF-1081).
    type AnswerKey = (i64, String, i64);
    static ANSWERS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<AnswerKey, Option<String>>>> =
        std::sync::LazyLock::new(Default::default);
    let answered: std::collections::HashMap<i64, String> = tokio::task::spawn_blocking(move || {
        let mut reads = (0u32, 0u64, 0u64);
        let out = stops.into_iter().filter_map(|(id, at, stop, sid)| {
            let key = (id, sid.clone(), stop as i64);
            let known = ANSWERS.lock().ok().and_then(|m| m.get(&key).cloned());
            let reply = match known {
                Some(r) => r,
                None => {
                    let path = transcript_for(&sid)?;
                    let (r, cost) = last_assistant_text_in_file(&path, at - 5.0, stop + 5.0)?;
                    reads = (reads.0 + 1, reads.1 + cost.read, reads.2 + cost.file);
                    if let Ok(mut m) = ANSWERS.lock() {
                        m.insert(key, r.clone());
                    }
                    r
                }
            }?;
            Some((id, format!("replied: {}", reply.chars().take(160).collect::<String>())))
        }).collect();
        if reads.0 > 0 {
            tracing::info!(target: "amux::owner_requests", answers = reads.0, read_mb = reads.1 >> 20, transcripts_mb = reads.2 >> 20,
                measured = true, n_considered = reads.0, verdict = "owner_answers_read",
                "answers looked up in transcripts; read_mb near transcripts_mb means whole files are read again");
        }
        out
    }).await.unwrap_or_default();
    mark("answers", &mut lap);
    let rows = classify_requests(msgs, &landed, &closed, &|sha| if deploys { live.get(sha).copied() } else { None }, &answered);
    let count = |s: &str| rows.iter().filter(|r| r.status == s).count();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let total_ms = t0.elapsed().as_millis() as u64;
    if total_ms > 1000 {
        let phase_ms = Value::Object(phases.clone()).to_string();
        tracing::warn!(target: "amux::owner_requests", session = %session, total_ms, phases = %phase_ms,
            n_considered = rows.len(), measured = true, "verdict=owner_requests_slow");
    }
    let body = json!({
        "measured": true, "n_considered": rows.len(), "session": session, "days": days,
        "took_ms": total_ms, "phases": Value::Object(phases),
        "repo": repo_name, "deploys": deploys,
        "git_measured": git_why.is_null(), "git_why_unmeasured": git_why,
        "counts": {"open": count("open"), "on_main": count("on-main"), "live": count("live"), "answered": count("answered"), "closed": count("closed")},
        "requests": rows.iter().map(|r| json!({"id": format!("MSG-{}", r.id), "status": r.status, "evidence": r.evidence,
            "age_h": ((now_ms - r.ts_ms) as f64 / 3_600_000.0 * 10.0).round() / 10.0, "text": r.text})).collect::<Vec<_>>(),
    });
    if let Ok(mut c) = OWNER_REQUESTS_CACHE.lock() {
        c.insert(key, (std::time::Instant::now(), body.clone()));
    }
    Json(body).into_response()
}

/// Where the single sessions builder is, so a stalled build names itself and
/// can be shed (2026-10-21: the builder took the flight lock at ~05:59Z and
/// never published; every reader was refused for 25 minutes, then the restart
/// loop began, and no log line ever said which step it was stuck in).
pub(crate) struct BuildWatch {
    started_ms: std::sync::atomic::AtomicI64,
    phase: std::sync::atomic::AtomicUsize,
    shed_for: std::sync::atomic::AtomicI64,
}

pub(crate) const BUILD_PHASES: [&str; 6] =
    ["idle", "open_read", "build_array", "record_task_changes", "serialize", "publish"];

impl BuildWatch {
    pub(crate) const fn new() -> Self {
        Self {
            started_ms: std::sync::atomic::AtomicI64::new(0),
            phase: std::sync::atomic::AtomicUsize::new(0),
            shed_for: std::sync::atomic::AtomicI64::new(0),
        }
    }
    pub(crate) fn begin(&self, now_ms: i64) {
        self.phase.store(0, std::sync::atomic::Ordering::SeqCst);
        self.started_ms.store(now_ms.max(1), std::sync::atomic::Ordering::SeqCst);
    }
    pub(crate) fn phase(&self, i: usize) {
        self.phase.store(i.min(BUILD_PHASES.len() - 1), std::sync::atomic::Ordering::SeqCst);
    }
    pub(crate) fn end(&self) {
        self.started_ms.store(0, std::sync::atomic::Ordering::SeqCst);
        self.phase.store(0, std::sync::atomic::Ordering::SeqCst);
    }
    /// (start, held_ms, phase) when the build in flight is older than `stall`.
    fn stalled(&self, now_ms: i64, stall: std::time::Duration) -> Option<(i64, u64, &'static str)> {
        let started = self.started_ms.load(std::sync::atomic::Ordering::SeqCst);
        if started == 0 {
            return None;
        }
        let held = now_ms.saturating_sub(started).max(0) as u64;
        (held >= stall.as_millis() as u64).then(|| {
            (started, held, BUILD_PHASES[self.phase.load(std::sync::atomic::Ordering::SeqCst).min(BUILD_PHASES.len() - 1)])
        })
    }
}

/// Clears the watch when the flight holder's build ends, however it ends.
struct BuildWatchGuard(&'static BuildWatch);
impl Drop for BuildWatchGuard {
    fn drop(&mut self) {
        self.0.end();
    }
}

pub(crate) static BUILD_WATCH: BuildWatch = BuildWatch::new();

pub(crate) enum FlightWait<'a> {
    /// This caller holds the single-flight lock and builds.
    Held(std::sync::MutexGuard<'a, ()>),
    /// A structurally safe snapshot was published while waiting.
    Served(String),
    /// The holder's build is past the stall line and nobody has been shed for
    /// it yet: this caller builds without the lock. One per stuck build, so a
    /// stuck substrate gets one extra scan, never N.
    Shed { held_ms: u64, phase: &'static str },
    /// The wait ran out. `stalled` is set when the holder is past the stall
    /// line and its one shed build was already spent.
    Busy { stalled: Option<(u64, &'static str)> },
}

/// Wait for the single sessions builder. Production passes the static flight
/// lock and watch; the test passes its own and a holder that never finishes.
pub(crate) fn wait_for_flight<'a>(
    flight: &'a std::sync::Mutex<()>,
    watch: &BuildWatch,
    wait: std::time::Duration,
    stall: std::time::Duration,
    mut served: impl FnMut() -> Option<String>,
) -> FlightWait<'a> {
    let take = || match flight.try_lock() {
        Ok(g) => Some(g),
        Err(std::sync::TryLockError::Poisoned(p)) => {
            tracing::error!(
                target: "amux::sessions",
                verdict = "sessions_flight_poison_recovered",
                "the prior sessions builder panicked; recovering its single-flight lock"
            );
            flight.clear_poison();
            Some(p.into_inner())
        }
        Err(std::sync::TryLockError::WouldBlock) => None,
    };
    if let Some(g) = take() {
        return FlightWait::Held(g);
    }
    let deadline = std::time::Instant::now() + wait;
    let mut stalled = None;
    loop {
        if let Some(json) = served() {
            return FlightWait::Served(json);
        }
        if let Some((started, held_ms, phase)) = watch.stalled(chrono::Utc::now().timestamp_millis(), stall) {
            let prev = watch.shed_for.load(std::sync::atomic::Ordering::SeqCst);
            if prev != started
                && watch
                    .shed_for
                    .compare_exchange(prev, started, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst)
                    .is_ok()
            {
                return FlightWait::Shed { held_ms, phase };
            }
            stalled = Some((held_ms, phase));
        }
        if let Some(g) = take() {
            return FlightWait::Held(g);
        }
        if std::time::Instant::now() >= deadline {
            return FlightWait::Busy { stalled };
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// Sample this process's threads once a build is shed, so the stuck frame is
/// on disk before anyone restarts the server (macOS `sample`; elsewhere none).
fn capture_stall_stack(held_ms: u64, phase: &'static str) {
    if !cfg!(target_os = "macos") || cfg!(test) {
        return;
    }
    let path = crate::config::amux_home()
        .join("logs")
        .join(format!("sessions-stall-{}.txt", chrono::Utc::now().format("%Y%m%dT%H%M%SZ")));
    let pid = std::process::id().to_string();
    let _ = std::thread::Builder::new().name("sessions-stall-sample".into()).spawn(move || {
        let ok = std::process::Command::new("/usr/bin/sample")
            .args([pid.as_str(), "3", "-file"])
            .arg(&path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        tracing::warn!(target: "amux::sessions", verdict = "sessions_stall_stack_captured", captured = ok,
            measured = ok, n_considered = 1, held_ms, phase, path = %path.display(),
            "stack of the stalled sessions builder's process, taken while it was stuck");
    });
}

thread_local! {
    /// Set on the background refresh thread so its own call builds instead of
    /// serving the stale snapshot and spawning another refresh.
    static REFRESH_INLINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// One background fleet refresh at a time; a second caller serves the
/// snapshot while the first refresh runs.
static REFRESHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

enum RefreshSpawn {
    AlreadyRunning,
    Failed(std::io::Error),
}

/// Start the fleet build on its own thread. The flag clears when the thread
/// ends however it ends, so a panicking build cannot stop every later refresh.
fn spawn_background_refresh(store: &crate::db::SharedStore) -> Result<(), RefreshSpawn> {
    let store = store.clone();
    spawn_refresh_with(move || {
        REFRESH_INLINE.with(|f| f.set(true));
        let t0 = std::time::Instant::now();
        let result = legacy_sessions_array_built(&store);
        tracing::debug!(target: "amux::sessions", verdict = "sessions_refreshed_in_background",
            measured = true, n_considered = 1, ok = result.is_ok(),
            build_ms = t0.elapsed().as_millis() as u64,
            "fleet snapshot rebuilt off the request path");
        if let Err(error) = result {
            tracing::warn!(target: "amux::sessions", verdict = "sessions_background_refresh_failed",
                measured = true, n_considered = 1, %error,
                "background fleet refresh failed; callers keep the previous snapshot");
        }
    })
    .map(|_| ())
}

/// The single-flight part of [`spawn_background_refresh`], separate so a test
/// can run it without a fleet.
fn spawn_refresh_with(
    work: impl FnOnce() + Send + 'static,
) -> Result<std::thread::JoinHandle<()>, RefreshSpawn> {
    use std::sync::atomic::Ordering::SeqCst;
    if REFRESHING.swap(true, SeqCst) {
        return Err(RefreshSpawn::AlreadyRunning);
    }
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            REFRESHING.store(false, SeqCst);
        }
    }
    std::thread::Builder::new()
        .name("sessions-refresh".into())
        .spawn(move || {
            let _clear = Clear;
            work();
        })
        .map_err(|e| {
            REFRESHING.store(false, SeqCst);
            RefreshSpawn::Failed(e)
        })
}

/// THE LAST FLEET SNAPSHOT SURVIVES A RESTART (AF-1032).
///
/// A new process has no snapshot, so every dashboard's first /api/sessions
/// waited for a cold fleet build: 16-19 s at each of the 2026-10-30 restarts
/// (03:11, 03:15, 03:29 and 03:34Z, main moving every few minutes), and the
/// stale-while-revalidate path (AF-1011) cannot help with nothing to serve.
/// The published snapshot is kept on disk and a cold process adopts it AS
/// STALE, so callers get it at once while the background refresh rebuilds.
///
/// Same structural guarantees as the in-memory snapshot: it is written only on
/// a successful publish, deleted by every structural invalidation (a config,
/// isolation or registry write), adopted only when the registry fingerprint
/// still matches, and never past [`PERSISTED_MAX_AGE_S`].
const PERSISTED_MAX_AGE_S: f64 = 600.0;
const PERSIST_EVERY_S: f64 = 15.0;

fn persisted_snapshot_path() -> std::path::PathBuf {
    amux_home().join("cache").join("sessions-snapshot.json")
}

fn persist_snapshot(json: &str, registry: u64, published: f64) {
    static LAST: std::sync::Mutex<f64> = std::sync::Mutex::new(0.0);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if published - *last < PERSIST_EVERY_S {
            return;
        }
        *last = published;
    }
    let path = persisted_snapshot_path();
    let body = json!({"registry": registry.to_string(), "published": published, "json": json}).to_string();
    let tmp = path.with_extension(format!("json.{}", std::process::id()));
    let written = path.parent().map(std::fs::create_dir_all).transpose().and_then(|_| std::fs::write(&tmp, body)).and_then(|_| std::fs::rename(&tmp, &path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&tmp);
        tracing::warn!(target: "amux::sessions", verdict = "sessions_snapshot_persist_failed", %error,
            measured = true, n_considered = 1, "fleet snapshot not kept for the next restart");
    }
}

/// Install the snapshot kept by the previous process when this one has none.
fn adopt_persisted_snapshot(store_key: &std::sync::Weak<crate::db::Store>, epoch_now: u64, now: f64) {
    static TRIED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if TRIED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let Ok(raw) = std::fs::read_to_string(persisted_snapshot_path()) else { return };
    let (outcome, age_s, kept) = adoptable(&raw, now, registry_fingerprint());
    if let Some((json, registry, published)) = kept {
        if let Ok(mut c) = build_array_cache().lock() {
            if c.json.is_empty() {
                *c = ListSnapshot {
                    store: store_key.clone(),
                    stamp: published,
                    json,
                    epoch: epoch_now,
                    runtime_epoch: 0,
                    registry,
                    published,
                    build_s: 0.0,
                };
            }
        }
    }
    tracing::info!(target: "amux::sessions", verdict = "sessions_snapshot_restored", outcome,
        age_s = age_s as i64, measured = true, n_considered = 1,
        "previous process's fleet snapshot considered for the cold start");
}

/// Whether a kept snapshot may be adopted: `adopted` with its parts, or why not.
fn adoptable(raw: &str, now: f64, registry_now: Option<u64>) -> (&'static str, f64, Option<(String, u64, f64)>) {
    let Ok(v) = serde_json::from_str::<Value>(raw) else { return ("unreadable", 0.0, None) };
    let (Some(registry), Some(published), Some(json)) = (
        v["registry"].as_str().and_then(|r| r.parse::<u64>().ok()),
        v["published"].as_f64(),
        v["json"].as_str(),
    ) else {
        return ("unreadable", 0.0, None);
    };
    let age_s = now - published;
    if !(0.0..PERSISTED_MAX_AGE_S).contains(&age_s) {
        return ("too_old", age_s, None);
    }
    if registry_now != Some(registry) {
        return ("registry_changed", age_s, None);
    }
    ("adopted", age_s, Some((json.to_string(), registry, published)))
}

fn snapshot_fresh(now: f64, published: f64, build_s: f64, ttl: f64) -> bool {
    now - published < ttl.max(build_s)
}

/// At most one `sessions_build_exceeds_ttl` WARN a minute.
fn build_slow_first_in_minute() -> bool {
    static LAST: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
    let now = chrono::Utc::now().timestamp();
    let last = LAST.load(std::sync::atomic::Ordering::Relaxed);
    now - last >= 60
        && LAST
            .compare_exchange(last, now, std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed)
            .is_ok()
}

fn build_array_cache() -> &'static std::sync::Mutex<ListSnapshot> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<ListSnapshot>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        std::sync::Mutex::new(ListSnapshot {
            store: std::sync::Weak::new(),
            stamp: 0.0,
            json: String::new(),
            epoch: 0,
            runtime_epoch: 0,
            registry: 0,
            published: 0.0,
            build_s: 0.0,
        })
    })
}

/// Invalidation epoch (AMUX-2960): bumped by [`invalidate_sessions_cache`].
/// A builder snapshots it before building and only writes its result back if
/// no invalidation landed mid-build. Without this, a build that STARTED
/// before a worker create finishes AFTER the create's invalidation and stamps
/// the pre-create list into the cache — resurrecting exactly the staleness
/// the invalidation was for.
static SESSIONS_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SESSIONS_RUNTIME_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Order-independent fingerprint of WHICH workers exist: the set of `*.env`
/// stems in the sessions dir.
///
/// This is the structural half of AMUX-2960. The per-call-site
/// `invalidate_sessions_cache()` discipline failed twice in one week — the
/// AMUX-2926 config-write hole, then `create_session_legacy`/`delete_post`
/// writing the registry with no invalidation, which made the worker-card-counts
/// e2e flaky-red for a day (the SPA's one post-reload fetch served the
/// pre-create fleet and SSE never corrected it). A guard on the substrate
/// covers the NEXT forgotten call site too, and any out-of-band write (a human
/// `rm`, the bash CLI).
///
/// Deliberately the `.env` NAME SET, not the dir mtime: `.meta.json` files in
/// the same dir churn on every send fleet-wide, so an mtime guard would
/// invalidate ~every request and resurrect the AR-135 pool-starvation
/// stampede this cache exists to prevent. Content edits inside an env file
/// don't move the set — those paths already invalidate explicitly.
/// `None` means THE MEASUREMENT DID NOT RUN, and it is a distinct answer from
/// any hash (AMUX-4838).
///
/// This used to `return 0` when the directory could not be read, and every
/// caller compares fingerprints for EQUALITY, so "could not read" was compared
/// against real hashes as though it were one. Instrumenting `race_verdict` to
/// name which half moved showed every registry race in an `api::` run had the
/// shape `<hash>->0` or `0-><hash>`: one sample succeeding and the other
/// failing to read, reported as a change.
///
/// A sentinel could not have been chosen safely either, because 0 is a
/// REACHABLE value here: `acc` starts at 0 and the loop XORs into it, so a
/// directory with no `.env` files hashes to 0 legitimately. An empty registry
/// and an unreadable one were the same number. `Option` separates all three
/// states (`Some(0)` empty, `Some(h)` populated, `None` unmeasured) and makes
/// the third impossible to read as a value by accident.
fn registry_fingerprint() -> Option<u64> {
    registry_fingerprint_at(&amux_home().join("sessions"))
}

/// The measurement itself, taking its directory as an argument.
///
/// Split out so the three states can be tested without touching `AMUX_HOME`.
/// That global is exactly what makes this area flaky: parallel tests swap the
/// process-wide home through `test_env::set_home()`, which is what produced the
/// interleaved `<hash>->0` samples in the first place. A test that set the home
/// to prove a point about reading the home would be racing the bug it is
/// describing.
fn registry_fingerprint_at(dir: &std::path::Path) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let Ok(entries) = std::fs::read_dir(dir) else {
        return None;
    };
    let mut acc = 0u64;
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) == Some("env") {
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                stem.hash(&mut h);
                acc ^= h.finish(); // XOR: order-independent, names are unique
            }
        }
    }
    Some(acc)
}

/// Drop the cached session list so the very next GET rebuilds (AMUX-2926).
///
/// Any write that changes a worker's config must call this. Python invalidated
/// its equivalent cache on every config write, and the rust config-write path
/// carried a comment saying it did not need to — "this origin computes the list
/// per request, so the write IS the refresh". That was TRUE when written and
/// stopped being true when the 2s cache landed (7ca14b5, a later commit).
/// Nothing failed; the comment just quietly became a lie, and for up to 2s
/// after a config write the list served the OLD value.
///
/// That mattered because tags configure GROUP ISOLATION and the gate reads them
/// live: the messaging gate saw the new tag while the dashboard still showed the
/// old one, so an operator could tag a lane, see no change, and re-tag or give
/// up while the isolation behaviour had already moved underneath them (found by
/// amux-frustrations while peer-verifying AMUX-2916).
///
/// Cheap by construction — it clears one string; the next reader pays the
/// rebuild it would have paid 2s later anyway.
#[track_caller]
pub fn invalidate_sessions_cache() {
    let caller = std::panic::Location::caller();
    // Epoch first: an in-flight builder checks it AFTER building, so bumping
    // before the clear means no interleaving lets a pre-bump build survive.
    SESSIONS_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    // The copy on disk predates this change too: a restart must not bring it back.
    let _ = std::fs::remove_file(persisted_snapshot_path());
    if let Ok(mut c) = build_array_cache().lock() {
        c.stamp = 0.0;
        c.json.clear();
    }
    // At INFO and naming its caller: each of these makes the next reader wait
    // for a full fleet build, and on 2026-12-18 finding which write did it took
    // matching the request log against build windows by hand.
    tracing::info!(target: "amux::sessions", by = %format_args!("{}:{}", caller.file(), caller.line()),
        measured = true, n_considered = 1, verdict = "sessions_list_dropped",
        "the cached worker list was dropped; the next reader waits for a full build");
}

/// A worker's description changed by itself: rebuild the list, and keep serving
/// the last one meanwhile.
///
/// A description decides nothing about who may see or message a worker, so the
/// old list is only out of date. On 2026-12-21 the description job dropped the
/// list a minute after a restart; the rebuild took over a minute on a loaded
/// Mac and raced a change, and every client got nothing until it was done.
pub fn mark_sessions_list_stale() {
    if let Ok(mut c) = build_array_cache().lock() {
        c.mark_stale();
    }
    tracing::info!(target: "amux::sessions", measured = true, n_considered = 1, verdict = "sessions_list_marked_stale",
        "the cached worker list is due for a rebuild and answers until then");
}

/// Invalidate status/model/token evidence without erasing the last safe fleet
/// snapshot.
///
/// Worker hooks report frequently. Treating every heartbeat like a registry or
/// access-policy change cleared the cache while a fleet build was still in
/// progress, so no build could ever publish and every client started another
/// tmux scrape. Runtime evidence may be briefly stale; fleet membership and
/// isolation may not. A structural invalidation still uses
/// [`invalidate_sessions_cache`] and clears the snapshot.
pub fn invalidate_sessions_runtime_cache() {
    // Recorded, not acted on: a report no longer forces a rebuild (see
    // snapshot_fresh). The next build after the freshness window carries it.
    SESSIONS_RUNTIME_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Git branch cache: dir -> (branch, epoch). Branches change on the scale of
/// minutes; re-running `git rev-parse` per directory on every request is pure
/// waste.
fn git_branch_cache() -> &'static std::sync::Mutex<(f64, BTreeMap<String, String>)> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<(f64, BTreeMap<String, String>)>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new((0.0, BTreeMap::new())))
}

/// Preview capture cache: name -> raw pane text, with a TTL matching the
/// status-pane cache. Previews are the dominant cost in build_array (~100
/// tmux capture-pane subprocesses per call).
fn preview_cache() -> &'static std::sync::Mutex<(f64, BTreeMap<String, String>)> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<(f64, BTreeMap<String, String>)>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new((0.0, BTreeMap::new())))
}

/// Sticky preview: remembers the last non-empty (preview, preview_lines) per
/// worker. During screen transitions (context compaction, model picker), the
/// tmux capture grabs an alternate-screen buffer that `preview_of` strips to
/// nothing. Without this, the card preview blinks blank for the duration.
type StickyPreviewMap = BTreeMap<String, (String, Vec<String>)>;

fn sticky_preview_cache() -> &'static std::sync::Mutex<StickyPreviewMap> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<StickyPreviewMap>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
}

/// Sessions in `tmux list-panes -a -F '#{session_name}:#{pane_dead}'` output
/// whose panes are ALL dead (AMUX-2644).
///
/// Pure so the decision is testable without a tmux server, and so a control can
/// mutate the LOGIC rather than a string — the same reason `spans_restart` is a
/// function rather than an inline comparison.
///
/// EMPTY INPUT YIELDS AN EMPTY SET, which is the fail-open contract the caller
/// depends on: unreadable output must exclude NOTHING. A liveness filter that
/// can empty the fleet is worse than the bug it fixes, and this card's own probe
/// warning records what that looks like — "48 of 48 running lanes have no tmux
/// session", absurd on its face and entirely an artifact.
///
/// A session with one dead pane and one live pane is LIVE. Partial death is not
/// death, and treating it as such would evict working lanes that happen to have
/// a finished side pane.
fn sessions_with_all_panes_dead(stdout: &str) -> std::collections::BTreeSet<String> {
    let mut live: std::collections::BTreeMap<String, bool> = std::collections::BTreeMap::new();
    for l in stdout.lines() {
        // rsplit_once: a session name may contain ':', the flag cannot, so the
        // LAST separator is the field boundary.
        let Some((name, dead)) = l.trim().rsplit_once(':') else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let is_live = dead.trim() != "1";
        *live.entry(name.to_string()).or_insert(false) |= is_live;
    }
    live.into_iter()
        .filter(|(_, any_live)| !*any_live)
        .map(|(n, _)| n)
        .collect()
}

/// What one worker's probe asks of each pane beside the session listing's fields.
const LANE_PANE_FIELDS: &str = ":#{pane_dead}:#{pane_pid}:#{pane_current_command}";

/// One worker's combined answer as the three listings the fleet probes print:
/// `name:activity:created:window`, `name:dead` and `name:pid:command`.
fn split_lane_probe(stdout: &str) -> (String, String, String) {
    let (mut listing, mut dead, mut pid) = (String::new(), String::new(), String::new());
    for l in stdout.lines() {
        let f: Vec<&str> = l.trim().splitn(7, ':').collect();
        let [name, activity, created, window, is_dead, pane_pid, command] = f[..] else { continue };
        listing.push_str(&format!("{name}:{activity}:{created}:{window}\n"));
        dead.push_str(&format!("{name}:{is_dead}\n"));
        pid.push_str(&format!("{name}:{pane_pid}:{command}\n"));
    }
    (listing, dead, pid)
}

/// One `tmux list-sessions` line -> (name, last-painted, created).
///
/// Pulled out of `load` so the ACTIVITY RULE is testable without a tmux
/// server: it is the rule that was silently wrong for the whole fleet, and a
/// test that re-types the parse inline would have agreed with whatever it was
/// re-typing. Returns `None` for a line that does not carry at least a name.
fn parse_list_sessions_line(l: &str) -> Option<(&str, Option<i64>, Option<i64>)> {
    let mut it = l.split(':');
    let name = it.next()?;
    if name.is_empty() {
        return None;
    }
    let (a, c, w) = (it.next(), it.next(), it.next());
    // max(session_activity, window_activity) — see `FleetSignals::activity`.
    let last_paint: Option<i64> = a
        .and_then(|x| x.parse().ok())
        .into_iter()
        .chain(w.and_then(|x| x.parse::<i64>().ok()))
        .max();
    Some((name, last_paint, c.and_then(|x| x.parse().ok())))
}

/// Signals the derivation reads, loaded once per request and shared with the
/// board's `stale` computation (`active_python_sessions`) so the two can
/// never disagree about who is working.
/// Resolve Codex tool descendants from the same one-shot process snapshot used
/// for shell-pane liveness. A plain idle Codex lane has
/// `pane shell -> node wrapper -> native codex`; only a process BELOW the
/// native provider is tool work. This avoids treating the provider process's
/// mere existence as activity while keeping a long-running cargo/browser child
/// authoritative when rollout writes are naturally quiet.
/// The key the process-tree results are stored under: the WORKER name, which
/// is what every reader looks them up by (`derive_status_explain(name)`,
/// `status_projection(name)`). `list-panes` reports the tmux session
/// (`amux-<worker>`), and keying by that meant `claude_waiting_shells`,
/// `provider_child_activity` and `background_jobs` never matched a live lane:
/// after f16b6445c went live, 0 of 203 rows had a job while amux-helper read
/// background_shell (2026-10-28).
fn pane_root_key(tmux_session: &str) -> String {
    tmux_session.strip_prefix("amux-").unwrap_or(tmux_session).to_string()
}

/// One background job a Claude lane started: a Bash-tool shell under its
/// `claude` process (MSG-99658: tailspin-parity read idle for 16 minutes
/// while `bash etl_rest2.sh` ran for 1h02m, and the status said nothing about
/// it). `waiting` is a watch loop (`until`/`while` … `sleep`, `sleep N`,
/// `tail -f`), which only waits for something else; anything else is work,
/// even while the script sleeps between writes.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct BackgroundJob {
    pub pid: String,
    pub label: String,
    pub elapsed_s: i64,
    pub waiting: bool,
    /// A wait loop on a process pattern (`while pgrep -f X`): the pattern and
    /// how many processes on the machine match it now, any worker's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waits_on: Option<WaitsOn>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct WaitsOn {
    pub pattern: String,
    pub matching_now: usize,
    /// How many of those matches are other Bash-tool shells whose own text
    /// names the pattern: wait loops like this one, which pgrep sees too.
    pub other_loops: usize,
}

/// The process pattern a wait loop polls: `while pgrep -f "X"` / `until !
/// pgrep X`. AF-1843, 12-12: amux-app read as "land_gate.py, waiting" for six
/// hours. The job was `while pgrep -f "land_gate.py"; do sleep 15; done`,
/// which waits until NO lane on the machine runs a gate, and gates run all
/// day; the label named the script it waited on as if it were the job.
fn watch_pgrep_pattern(cmd: &str) -> Option<String> {
    let c = strip_env_settings(cmd);
    let mut rest = c[c.find("pgrep ")? + 6..].trim_start();
    // Skip flags (`-f`, `-x`); the first other word is the pattern.
    while rest.starts_with('-') {
        rest = rest.split_once(char::is_whitespace).map_or("", |(_, r)| r).trim_start();
    }
    // A quoted pattern may hold spaces: take it to its closing quote.
    let pat = match rest.chars().next()? {
        q @ ('"' | '\'') => rest[1..].split(q).next()?,
        _ => rest.split(|ch: char| ch.is_whitespace() || matches!(ch, ';' | '>' | '&' | '|')).next()?,
    };
    (!pat.is_empty()).then(|| pat.to_string())
}

/// Count, from `ps -axo pid=,args=` over the WHOLE machine, the processes each
/// pgrep wait loop is waiting out, and say it in the label. A process counts
/// when its command line holds the pattern and it is neither a pgrep nor a
/// Bash-tool shell whose own text names the pattern (the loop itself and its
/// kin). af2ae34c5 counted from the lanes' own shells only and said "0 now"
/// beside two running gates. A loop past 30 minutes with matches still
/// running logs wait_loop_on_shared_pattern.
fn recount_waits(jobs: &mut BTreeMap<String, Vec<BackgroundJob>>, all_args: &str) -> Vec<HeldWaitLoop> {
    let mut held = Vec::new();
    let bucket = crate::log_dedupe::hour_bucket(crate::config::now_f64());
    let procs: Vec<(&str, &str)> = all_args.lines()
        .filter_map(|l| l.trim_start().split_once(char::is_whitespace).map(|(pid, a)| (pid, a.trim())))
        .filter(|(_, a)| !a.is_empty())
        .collect();
    for (session, list) in jobs.iter_mut() {
        for j in list.iter_mut() {
            let Some(w) = j.waits_on.as_mut() else { continue };
            // What the loop's own pgrep sees: everything naming the pattern
            // but pgrep itself and this loop's shell (its ancestor, which BSD
            // pgrep skips). OTHER wait loops count: on 12-13 five loops of
            // mxp-solutions-pages, each `while pgrep -f tiles_round.py`, had
            // waited 7.5-8.3 h with no tiles_round.py running, each kept alive
            // by the others' shells. decb2790b left those shells out and read
            // "0 now" beside them.
            let hits: Vec<(&str, &str)> = procs.iter()
                .filter(|(pid, a)| *pid != j.pid && a.contains(w.pattern.as_str()) && !a.starts_with("pgrep") && !a.contains("/pgrep "))
                .copied()
                .collect();
            let loop_pids: Vec<String> = hits.iter()
                .filter(|(_, a)| a.contains("eval '") && a.contains("pgrep"))
                .map(|(pid, _)| pid.to_string())
                .collect();
            w.matching_now = hits.len();
            w.other_loops = loop_pids.len();
            j.label = if w.other_loops > 0 {
                format!("waiting until no {} runs ({} now, {} of them wait loops like this one)", w.pattern, w.matching_now, w.other_loops)
            } else {
                format!("waiting until no {} runs ({} now)", w.pattern, w.matching_now)
            };
            // Once when a loop is first seen in this state and once an hour
            // after (#572): this runs on every session listing, and it wrote
            // about 5,200 lines for three workers in one day.
            let log_now = || crate::log_dedupe::first_this_bucket(&format!("wait-loop:{session}:{}", j.pid), bucket);
            if j.elapsed_s > 300 && w.matching_now > 0 && w.matching_now == w.other_loops {
                held.push(HeldWaitLoop {
                    session: session.clone(),
                    pid: j.pid.clone(),
                    pattern: w.pattern.clone(),
                    waited_s: j.elapsed_s,
                    other_loop_pids: loop_pids,
                });
                if !log_now() { continue; }
                tracing::warn!(session = %session, pid = %j.pid, pattern = %w.pattern, loops = w.other_loops,
                    waited_s = j.elapsed_s, measured = true, n_considered = procs.len(), verdict = "wait_loops_hold_each_other",
                    "wait loops on one pattern are keeping each other alive: each pgrep sees the others' shells, and nothing else matches, so none of them will end");
            } else if j.elapsed_s > 1800 && w.matching_now > 0 && log_now() {
                tracing::warn!(session = %session, pid = %j.pid, pattern = %w.pattern, matching_now = w.matching_now,
                    waited_s = j.elapsed_s, measured = true, n_considered = procs.len(), verdict = "wait_loop_on_shared_pattern",
                    "a worker's wait loop is waiting for a process pattern to vanish machine-wide, and it is still running; other lanes may keep it alive for good");
            }
        }
    }
    held
}

/// A wait loop that can never finish (#572): every process its pgrep sees is
/// another wait loop on the same pattern, so none of them will end.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HeldWaitLoop {
    pub session: String,
    pub pid: String,
    pub pattern: String,
    pub waited_s: i64,
    /// The other loops' shell pids that keep this one alive.
    pub other_loop_pids: Vec<String>,
}

/// Held loops found by the latest listing, waiting for the steering driver to
/// tell their worker (`notify_held_wait_loops`). Keyed by worker; a newer
/// listing replaces what an older one found.
static HELD_WAIT_LOOPS: std::sync::LazyLock<std::sync::Mutex<BTreeMap<String, Vec<HeldWaitLoop>>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(BTreeMap::new()));

fn note_held_wait_loops(held: Vec<HeldWaitLoop>) {
    if held.is_empty() {
        return;
    }
    let mut by_session: BTreeMap<String, Vec<HeldWaitLoop>> = BTreeMap::new();
    for h in held {
        by_session.entry(h.session.clone()).or_default().push(h);
    }
    if let Ok(mut pending) = HELD_WAIT_LOOPS.lock() {
        pending.extend(by_session);
    }
}

/// Take every held loop noted since the last call, by worker.
pub(crate) fn take_held_wait_loops() -> BTreeMap<String, Vec<HeldWaitLoop>> {
    HELD_WAIT_LOOPS.lock().map(|mut p| std::mem::take(&mut *p)).unwrap_or_default()
}

/// The one message a worker gets about its held loops, and the stable id that
/// keeps it to one: the same set of loops is never reported twice.
pub(crate) fn held_wait_loop_notice(session: &str, loops: &[HeldWaitLoop]) -> Option<(String, String)> {
    if loops.is_empty() {
        return None;
    }
    let mut pids: Vec<&str> = loops.iter().map(|h| h.pid.as_str()).collect();
    pids.sort_unstable();
    let id = format!("wait-loop-held:{session}:{}", pids.join(","));
    let mut text = String::from("[amux] A wait loop you started can never finish:\n");
    for h in loops {
        let others = if h.other_loop_pids.is_empty() { "-".to_string() } else { h.other_loop_pids.join(", ") };
        text.push_str(&format!(
            "- pid {}: `pgrep {}` has waited {:.1}h. The only processes matching it are other wait loops on the same pattern (pids {}); nothing you are waiting for is running.\n",
            h.pid, h.pattern, h.waited_s as f64 / 3600.0, others
        ));
    }
    text.push_str("Each loop's pgrep sees the others' shells, so none of them ends. Wait on a process id (`while kill -0 <pid>`) or a finish marker file instead. amux leaves ending the loop to you.");
    Some((id, text))
}

/// A process Claude starts for a Bash-tool command: a shell, or amux's own
/// runner in front of one (`tool_host::RUNNER`). Since the runner shipped,
/// 2026-12-24, no worker's job was a shell, so every worker's job list was
/// empty and "waiting on" could not say what. Linux cuts `comm` to 15 letters.
fn is_job_shell(comm: &str) -> bool {
    matches!(comm, "bash" | "sh" | "zsh") || is_tool_runner(comm)
}

fn is_tool_runner(comm: &str) -> bool {
    comm == crate::tool_host::RUNNER || comm == &crate::tool_host::RUNNER[..15]
}

/// session -> the pids of the Bash-tool shells directly under its `claude`.
fn claude_shell_pids(pane_roots: &[(String, String)], ps_output: &str) -> BTreeMap<String, Vec<String>> {
    let base = |c: &str| Path::new(c).file_name().and_then(|n| n.to_str()).unwrap_or(c).trim_start_matches('-').to_string();
    let mut children: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut comm_of: BTreeMap<String, String> = BTreeMap::new();
    for line in ps_output.lines() {
        let mut f = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (f.next(), f.next()) else { continue };
        let _state = f.next();
        let comm = base(f.next().unwrap_or(""));
        children.entry(ppid.to_string()).or_default().push((pid.to_string(), comm.clone()));
        comm_of.insert(pid.to_string(), comm);
    }
    let mut out = BTreeMap::new();
    for (session, root) in pane_roots {
        let mut queue = vec![root.clone()];
        let mut claude = None;
        let mut seen = 0;
        while let Some(pid) = queue.pop() {
            seen += 1;
            if seen > 256 { break; }
            if comm_of.get(&pid).is_some_and(|c| c == "claude") { claude = Some(pid); break; }
            if let Some(k) = children.get(&pid) { queue.extend(k.iter().map(|(p, _)| p.clone())); }
        }
        let Some(claude) = claude else { continue };
        let shells: Vec<String> = children.get(&claude).map(|k| k.iter()
            .filter(|(_, c)| is_job_shell(c))
            .map(|(p, _)| p.clone()).collect()).unwrap_or_default();
        if !shells.is_empty() { out.insert(session.clone(), shells); }
    }
    out
}

/// `ps` etime (`[[dd-]hh:]mm:ss`) in seconds.
fn etime_secs(s: &str) -> Option<i64> {
    let (days, rest) = match s.split_once('-') { Some((d, r)) => (d.parse::<i64>().ok()?, r), None => (0, s) };
    let parts: Vec<i64> = rest.split(':').map(|p| p.parse::<i64>().ok()).collect::<Option<_>>()?;
    let (h, m, sec) = match parts.as_slice() { [h, m, s] => (*h, *m, *s), [m, s] => (0, *m, *s), _ => return None };
    Some(days * 86_400 + h * 3_600 + m * 60 + sec)
}

/// The command a Claude Bash-tool shell runs: the text inside its
/// `eval '…'` wrapper, else the shell's whole argument line.
fn shell_command(args: &str) -> String {
    if let Some(i) = args.find("eval '") {
        let rest = &args[i + 6..];
        let end = rest.find("' < /dev/null").or_else(|| rest.rfind('\'')).unwrap_or(rest.len());
        return rest[..end].replace("'\"'\"'", "'").trim().to_string();
    }
    args.trim().to_string()
}

/// A watch loop only waits for something else to happen.
fn is_watch_command(cmd: &str) -> bool {
    // Settings first (`P=x; L=y; until ...`, mixpeek-docs 12-10) are not the command.
    let stripped = strip_env_settings(cmd);
    let c = stripped.trim_start_matches(|ch: char| ch.is_whitespace() || ch == ';' || ch == '&');
    ["until ", "while ", "sleep ", "tail -f", "tail -F"].iter().any(|p| c.starts_with(p))
}

/// `cmd` with every `NAME=value` / `NAME="..."` / `NAME='...'` setting taken
/// out, so a word inside a setting's value is never read as the job.
fn strip_env_settings(cmd: &str) -> String {
    let b = cmd.as_bytes();
    let (mut out, mut i) = (String::with_capacity(cmd.len()), 0);
    while i < b.len() {
        let start_ok = i == 0 || b[i - 1].is_ascii_whitespace() || matches!(b[i - 1], b'\'' | b'"' | b';' | b'&' | b'(');
        let mut j = i;
        while j < b.len() && (b[j].is_ascii_uppercase() || b[j].is_ascii_digit() || b[j] == b'_') {
            j += 1;
        }
        if start_ok && j > i && j < b.len() && b[j] == b'=' {
            let mut k = j + 1;
            if k < b.len() && (b[k] == b'"' || b[k] == b'\'') {
                let q = b[k];
                k += 1;
                while k < b.len() && b[k] != q {
                    k += 1;
                }
                k = (k + 1).min(b.len());
            } else {
                while k < b.len() && !b[k].is_ascii_whitespace() {
                    k += 1;
                }
            }
            i = k;
            continue;
        }
        let ch = cmd[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// What to call a job: the script it runs, else the start of its command.
fn job_label(cmd: &str) -> String {
    let stripped = strip_env_settings(cmd);
    let toks: Vec<&str> = stripped
        .split(|c: char| c.is_whitespace() || c == ';' || c == '&' || c == '|' || c == '(' || c == ')')
        .filter(|t| !t.is_empty())
        .collect();
    for (i, tok) in toks.iter().enumerate() {
        let t = tok.trim_matches(|c| c == '"' || c == '\'');
        if [".sh", ".py", ".mjs", ".js", ".ts", ".rb"].iter().any(|e| t.ends_with(e)) {
            let name = Path::new(t).file_name().and_then(|n| n.to_str()).unwrap_or(t);
            // A build wrapper is labelled by what it runs, not by itself.
            if name == "safe-cargo.sh" {
                let sub: Vec<&str> = toks[i + 1..].iter().copied().take_while(|w| !w.starts_with('-')).take(1).collect();
                return format!("cargo {}", sub.first().copied().unwrap_or("")).trim().to_string();
            }
            return name.to_string();
        }
    }
    let one = stripped.trim_start_matches(|ch: char| ch.is_whitespace() || ch == ';' || ch == '&').split_whitespace().collect::<Vec<_>>().join(" ");
    one.chars().take(60).collect()
}

/// Claude Code runs some of its OWN helpers (a `git` it keeps open for file
/// tracking, a search) under `sh -c 'exec 3<&0; "$@" & watcher=$!; ...'`, a
/// wrapper that kills the helper when Claude closes its stdin. Those shells are
/// children of `claude` like a Bash-tool job, but no command of the worker's
/// runs in them: a Bash-tool job always runs inside `eval '…'`. Counting one
/// showed a worker as "BACKGROUND JOB 6H06M" for a git process (owner, 12-15).
fn is_claude_helper_spawn(args: &str) -> bool {
    !args.contains("eval '") && args.contains("exec 3<&0;") && args.contains("watcher=$!")
}

/// Helper shells already reported, so each is logged once, not on every refresh.
static HELPER_SPAWNS_SEEN: std::sync::LazyLock<std::sync::Mutex<BTreeSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(BTreeSet::new()));

/// Parse `ps -o pid=,etime=,args=` for the shells in `shells` into jobs.
fn background_jobs_from_ps(shells: &BTreeMap<String, Vec<String>>, ps_args: &str) -> BTreeMap<String, Vec<BackgroundJob>> {
    let mut by_pid: BTreeMap<String, (i64, String)> = BTreeMap::new();
    for line in ps_args.lines() {
        let mut f = line.split_whitespace();
        let (Some(pid), Some(et)) = (f.next(), f.next()) else { continue };
        let args = f.collect::<Vec<_>>().join(" ");
        if let Some(secs) = etime_secs(et) { by_pid.insert(pid.to_string(), (secs, args)); }
    }
    let mut out = BTreeMap::new();
    for (session, pids) in shells {
        let mut jobs: Vec<BackgroundJob> = pids.iter().filter_map(|p| by_pid.get(p).filter(|(secs, args)| {
            if !is_claude_helper_spawn(args) { return true; }
            if HELPER_SPAWNS_SEEN.lock().map(|mut seen| seen.insert(format!("{session}:{p}"))).unwrap_or(false) {
                tracing::info!(session = %session, pid = %p, elapsed_s = *secs, measured = true, n_considered = 1,
                    verdict = "background_job_skipped_claude_helper",
                    "a Claude Code helper shell is not the worker's background job");
            }
            false
        }).map(|(secs, args)| {
            let cmd = shell_command(args);
            let waiting = is_watch_command(&cmd);
            // The count needs every process on the machine, which this `ps`
            // (only the lanes' own shells) does not have: recount_waits fills it.
            let waits_on = waiting.then(|| watch_pgrep_pattern(&cmd)).flatten()
                .map(|pattern| WaitsOn { pattern, matching_now: 0, other_loops: 0 });
            let label = match &waits_on {
                Some(w) => format!("waiting until no {} runs", w.pattern),
                None => job_label(&cmd),
            };
            BackgroundJob { pid: p.clone(), label, elapsed_s: *secs, waiting, waits_on }
        })).collect();
        jobs.sort_by_key(|j| std::cmp::Reverse(j.elapsed_s));
        if !jobs.is_empty() { out.insert(session.clone(), jobs); }
    }
    out
}

/// Each worker's jobs as last read, and when (unix seconds).
///
/// Measured 2026-12-26 at load 190 on 28 cores: `ps/jobs` missed its 5 s budget
/// 15 times in four minutes. Each miss read as no jobs at all, and a job that
/// was asleep between checks then counted as "only waiting", so seven Home
/// terminals with live jobs read Done.
static LAST_JOBS: std::sync::LazyLock<std::sync::Mutex<BTreeMap<String, (f64, Vec<BackgroundJob>)>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(BTreeMap::new()));

/// Keep a complete reading: every worker it looked at, one with no job included.
fn remember_jobs(pane_roots: &[(String, String)], jobs: &BTreeMap<String, Vec<BackgroundJob>>) {
    let now = crate::config::now_f64();
    if let Ok(mut last) = LAST_JOBS.lock() {
        for (session, _) in pane_roots {
            match jobs.get(session) {
                Some(j) => { last.insert(session.clone(), (now, j.clone())); }
                None => { last.remove(session); }
            }
        }
    }
}

/// The jobs of the last reading whose process is still there, for a pass that
/// could not read them. `shells` is this pass's own process list when it has one.
fn remembered_jobs(shells: Option<&BTreeMap<String, Vec<String>>>) -> BTreeMap<String, Vec<BackgroundJob>> {
    let last = LAST_JOBS.lock().map(|l| l.clone()).unwrap_or_default();
    jobs_still_there(&last, crate::config::now_f64(), |session, pid| match shells {
        Some(s) => s.get(session).is_some_and(|pids| pids.iter().any(|p| p == pid)),
        None => pid.parse::<i32>().is_ok_and(|p| p > 1 && unsafe { libc::kill(p, 0) } == 0),
    })
}

fn jobs_still_there(last: &BTreeMap<String, (f64, Vec<BackgroundJob>)>, now: f64, there: impl Fn(&str, &str) -> bool) -> BTreeMap<String, Vec<BackgroundJob>> {
    last.iter().filter_map(|(session, (at, jobs))| {
        let kept: Vec<BackgroundJob> = jobs.iter().filter(|j| there(session, &j.pid)).cloned()
            .map(|mut j| { j.elapsed_s += (now - at).max(0.0) as i64; j }).collect();
        (!kept.is_empty()).then(|| (session.clone(), kept))
    }).collect()
}

/// Only a shell whose command was read can be said to only wait.
fn known_to_only_wait(shells: Option<&Vec<String>>, jobs: Option<&Vec<BackgroundJob>>) -> bool {
    shells.is_some_and(|pids| pids.iter().all(|p| jobs.is_some_and(|j| j.iter().any(|j| &j.pid == p && j.waiting))))
}

/// Claude lanes whose Bash-tool shells are all just WAITING: every process
/// below the shell wrappers Claude starts is a shell, `sleep`, `tail` or a
/// similar idle helper, so nothing is being worked on.
///
/// Claude's footer counts "N shells" for any background Bash job, including an
/// `until ...; do sleep 15; done` watch whose condition never comes. Read
/// alone it kept long-form-videos labelled "Background job" for 16 hours on
/// three dead watchers (owner, 2026-10-15: "background job is inaccurate here
/// its not doing anything"), and held its queued messages as if mid-turn.
/// A lane qualifies only when the measurement saw a `claude` process with at
/// least one shell child under the pane root, and every process in those
/// shells' trees is a waiter.
fn claude_lanes_with_only_waiting_shells(
    pane_roots: &[(String, String)],
    ps_output: &str,
) -> BTreeSet<String> {
    const WAITERS: [&str; 10] = ["bash", "sh", "zsh", "dash", "sleep", "tail", "cat", "grep", "timeout", "wait"];
    let base = |c: &str| Path::new(c).file_name().and_then(|n| n.to_str()).unwrap_or(c).trim_start_matches('-').to_string();
    let mut children: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut comm_of: BTreeMap<String, String> = BTreeMap::new();
    for line in ps_output.lines() {
        let mut f = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (f.next(), f.next()) else { continue };
        let _state = f.next();
        let comm = base(f.next().unwrap_or(""));
        children.entry(ppid.to_string()).or_default().push((pid.to_string(), comm.clone()));
        comm_of.insert(pid.to_string(), comm);
    }
    let mut out = BTreeSet::new();
    for (session, root) in pane_roots {
        // Find the claude process under the pane root (breadth-first, bounded).
        let mut queue = vec![root.clone()];
        let mut claude = None;
        let mut seen = 0;
        while let Some(pid) = queue.pop() {
            seen += 1;
            if seen > 256 { break; }
            if comm_of.get(&pid).is_some_and(|c| c == "claude") { claude = Some(pid); break; }
            if let Some(k) = children.get(&pid) { queue.extend(k.iter().map(|(p, _)| p.clone())); }
        }
        let Some(claude) = claude else { continue };
        let shells: Vec<String> = children.get(&claude).map(|k| k.iter()
            .filter(|(_, c)| is_job_shell(c))
            .map(|(p, _)| p.clone()).collect()).unwrap_or_default();
        if shells.is_empty() { continue; }
        let mut all_waiting = true;
        let mut stack = shells;
        let mut n = 0;
        while let Some(pid) = stack.pop() {
            n += 1;
            if n > 512 { all_waiting = false; break; }
            if let Some(k) = children.get(&pid) {
                for (p, c) in k {
                    if !WAITERS.contains(&c.as_str()) && !is_tool_runner(c) { all_waiting = false; }
                    stack.push(p.clone());
                }
            }
            if !all_waiting { break; }
        }
        if all_waiting { out.insert(session.clone()); }
    }
    out
}

fn sessions_with_codex_tool_children(
    pane_roots: &[(String, String)],
    ps_output: &str,
) -> BTreeSet<String> {
    let mut processes: BTreeMap<String, (String, String, String)> = BTreeMap::new();
    for line in ps_output.lines() {
        let mut fields = line.split_whitespace();
        let Some(pid) = fields.next() else { continue };
        let Some(ppid) = fields.next() else { continue };
        let state = fields.next().unwrap_or("").to_string();
        let command = fields.next().unwrap_or("").to_string();
        processes.insert(pid.to_string(), (ppid.to_string(), state, command));
    }
    let mut active = BTreeSet::new();
    for (session, root) in pane_roots {
        for (pid, (ppid, state, _)) in &processes {
            // A persistent sleeping provider helper (for example an MCP
            // process) is not current tool execution. Require a process the
            // kernel observes running or in an active/uninterruptible I/O wait.
            if !matches!(state.chars().next(), Some('R' | 'D' | 'U')) {
                continue;
            }
            let mut cursor = ppid.as_str();
            let mut below_codex = false;
            let mut reached_root = false;
            for _ in 0..32 {
                if cursor == root {
                    reached_root = true;
                    break;
                }
                let Some((parent, _, command)) = processes.get(cursor) else {
                    break;
                };
                if Path::new(command)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name == "codex")
                {
                    below_codex = true;
                }
                if parent == cursor {
                    break;
                }
                cursor = parent;
            }
            if reached_root && below_codex {
                // `pid` is below native codex because the codex process was an
                // ancestor, not the candidate itself.
                let _ = pid;
                active.insert(session.clone());
                break;
            }
        }
    }
    active
}

pub struct FleetSignals {
    /// Gemini has no structured report/rollout bridge; its idle UI is its only
    /// boundary signal and must still be sampled after it stops repainting.
    pub(crate) hookless_workers: BTreeSet<String>,
    /// tmux session name (`amux-<n>`) -> when its pane last PAINTED, i.e.
    /// `max(#{session_activity}, #{window_activity})`.
    ///
    /// It has to be the max, and that is not a belt-and-braces choice.
    /// `#{session_activity}` does not track pane output for a DETACHED
    /// session, and every amux lane is detached: measured on tmux 3.6a,
    /// 2026-08-09, 60 of 63 live sessions had a `session_activity` more than
    /// 60s older than their `window_activity`, and `amux-rust` — mid-turn,
    /// spinner repainting ~6/s — reported a `session_activity` that had not
    /// moved in 34.5 HOURS (it was still equal to `session_created`).
    ///
    /// Everything downstream read that as silence, so the two places this
    /// derivation consults physical liveness were both dead: the
    /// `now - act < 60` fallback could never say `active`, and the guard that
    /// demotes a stale `active` transition fired for EVERY session on every
    /// request. The fleet's status was therefore whatever the self-reports
    /// said and nothing else — which is precisely why one wrong report could
    /// not be contradicted by anything.
    pub activity: BTreeMap<String, i64>,
    /// tmux session name -> `#{session_created}`.
    pub created: BTreeMap<String, i64>,
    /// Live tmux session names.
    pub running: BTreeSet<String>,
    /// tmux session names whose pane is sitting in a bare SHELL — the tmux
    /// session exists but the agent inside it is gone. `stop` deliberately
    /// leaves the tmux session alive (Python parity), so tmux-existence alone
    /// says "there is a window", not "there is a worker": a stopped lane read
    /// as running=true forever on the card while `/api/sessions/<n>/info`
    /// (which checks the pane) said false. Two answers to one question, and
    /// the card is the one the user is looking at — clicking Stop appeared to
    /// do nothing. Measured 2026-08-09.
    pub shell_only: BTreeSet<String>,
    /// The persisted self-report store (prefs `session_reports`,
    /// amux-server.py:3943) — the same bytes Python hydrates at boot.
    pub reports: serde_json::Value,
    /// session -> (status, ts) of its latest working/idle/waiting transition.
    pub transitions: BTreeMap<String, (String, f64)>,
    /// session -> ts of its latest `session.started` event.
    pub started: BTreeMap<String, f64>,
    /// Codex/ollama worker -> latest structured rollout turn boundary. This is
    /// the hook-equivalent signal for providers whose terminal UI can redraw
    /// without advancing tmux's activity timestamp.
    pub(crate) codex_turns: BTreeMap<String, crate::api::session_verbs::CodexTurnSignal>,
    /// Codex/ollama worker names with a process below the provider process
    /// (for example a running shell/test command). This is the positive
    /// process-side control for a quiet structured rollout: a stale Working
    /// footer cannot vote, but a live tool child can.
    pub(crate) provider_child_activity: BTreeSet<String>,
    pub(crate) provider_children_measured: bool,
    /// Claude lanes whose background shells are only waiting (see
    /// [`claude_lanes_with_only_waiting_shells`]).
    pub(crate) claude_waiting_shells: BTreeSet<String>,
    /// session -> the background jobs its Claude Bash-tool shells run, with
    /// their age (MSG-99658). Shown on the session row.
    pub(crate) background_jobs: BTreeMap<String, Vec<BackgroundJob>>,
    /// session name -> raw pane capture, for lanes that PAINTED recently.
    ///
    /// The only physical evidence in this struct: everything else is a claim
    /// somebody wrote down. Populated by [`FleetSignals::capture_panes`] and
    /// read only through [`FleetSignals::pane_of`], which re-applies the same
    /// candidacy predicate the capture used — so a caller that captures more
    /// (the session list, which already has every running pane in hand for
    /// previews) and one that captures less (the board) still derive the same
    /// status for the same lane. A view that disagrees with the mechanism it
    /// describes is worse than no view.
    pub panes: BTreeMap<String, String>,
    /// session -> newest mtime across its SUBAGENT transcripts
    /// (`~/.claude/projects/<proj>/<conv>/subagents/*.jsonl`).
    ///
    /// A lane's Stop hook fires when the MAIN turn ends, so a lane whose
    /// background agents are still working reports `idle` — correctly, about
    /// the main turn, and misleadingly about the lane. Measured 2026-08-11:
    /// wingtip read `idle` while a subagent had written 20 seconds earlier.
    ///
    /// This is the structured answer to that, not a pane marker: it is durable,
    /// survives a lane that is not painting, and does not break when Claude
    /// Code changes a glyph (D1). One walk per pass — 21ms for 1844 transcripts
    /// on this machine, 0.16% of a scan tick.
    pub subagent_activity: BTreeMap<String, f64>,
    pub now: f64,
}

fn no_current_hook_report(report: Option<&Value>, started: f64) -> bool {
    let ts = report
        .and_then(|r| r.get("ts"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    ts <= 0.0 || ts < started
}

/// How long a fleet listing stays usable after the tmux probe last answered.
const FLEET_LISTING_REUSE: std::time::Duration = std::time::Duration::from_secs(120);

static LAST_FLEET_LISTING: std::sync::Mutex<Option<(std::time::Instant, String)>> = std::sync::Mutex::new(None);

/// The `list-sessions` text to read the fleet from. A fleet-wide probe that
/// times out (or cannot spawn tmux) reuses the last good listing for up to two minutes
/// instead of reading as "no worker is running": on 2026-11-11 at 15:42 a load
/// spike (49.6 on 28 cores) made two probes miss their budget, and the
/// dashboard showed every worker stopped while 48 ran (owner: "why did all my
/// workers stop"). A single-lane probe never reuses: it asks about one session.
fn fleet_listing(single_lane: bool, out: &Result<std::process::Output, ()>, now: std::time::Instant) -> Option<String> {
    match out {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout).into_owned();
            if !single_lane {
                *LAST_FLEET_LISTING.lock().unwrap_or_else(|e| e.into_inner()) = Some((now, text.clone()));
            }
            Some(text)
        }
        // tmux ran and answered: a non-zero exit with empty output is a real
        // "no sessions" or "no server", which a cached listing would hide.
        Ok(o) => Some(String::from_utf8_lossy(&o.stdout).into_owned()),
        Err(_) if single_lane => None,
        Err(_) => {
            let last = LAST_FLEET_LISTING.lock().unwrap_or_else(|e| e.into_inner()).clone();
            match last {
                Some((at, text)) if now.saturating_duration_since(at) <= FLEET_LISTING_REUSE => {
                    tracing::warn!(age_s = now.saturating_duration_since(at).as_secs(), measured = true, n_considered = 1,
                        verdict = "fleet_probe_reused_last",
                        "tmux did not answer the fleet probe; showing the last listing it gave instead of an empty fleet");
                    Some(text)
                }
                _ => None,
            }
        }
    }
}

impl FleetSignals {
    pub fn load(conn: &rusqlite::Connection) -> Self {
        Self::load_scoped(conn, None)
    }

    /// Fresh send-time check of one worker, using the Workers derivation.
    /// Only this worker's rollout and pane are read; a fleet tick loads once.
    pub(crate) fn load_lane(conn: &rusqlite::Connection, name: &str) -> Self {
        let mut signals = Self::load_scoped(conn, Some(name));
        let pt = pane_target(&format!("amux-{name}"));
        if let Some(raw) = capture_pane_bounded(&pt, name) {
            signals.panes.insert(name.to_string(), raw);
        }
        signals
    }

    /// Target the worker's active window for fields such as
    /// `#{window_activity}` and `#{pane_pid}`. Tmux accepts a bare `=session`
    /// target for `display-message` but expands those fields to empty strings,
    /// which made single-worker steering probes see no running lane while the
    /// fleet-wide status path correctly reported the same worker as IDLE.
    fn lane_probe_target(name: &str) -> String {
        pane_target(&format!("amux-{name}"))
    }

    fn load_scoped(conn: &rusqlite::Connection, lane: Option<&str>) -> Self {
        let mut activity = BTreeMap::new();
        let mut created = BTreeMap::new();
        let mut running = BTreeSet::new();
        // The Ok() only means the SPAWN worked — tmux exiting non-zero (no
        // server, wrong socket) still lands here with empty stdout, and an
        // empty fleet is indistinguishable from a dead probe (ethos rule 4;
        // live incident 2026-08-09: launchd build served running=0 for 116
        // cards while 62 tmux sessions ran, with nothing in the log).
        //
        // Separator is ':' NOT '\t': under launchd there is no LANG, and in
        // the POSIX locale tmux sanitizes non-printable output chars to '_',
        // so a tab-separated format came back as `name_123_456` and every
        // parse silently missed (the same 2026-08-09 incident — /api/debug/tmux
        // is what caught it). ':' is safe because tmux forbids it in session
        // names (target syntax), and printable chars are never sanitized.
        //
        // `#{window_activity}` is the 4th field because `#{session_activity}`
        // is not a liveness signal for a detached session — see the `activity`
        // field's doc for the measurement. It resolves to the session's
        // CURRENT window; amux creates one window per session, and the agent
        // runs in it.
        // BOUNDED (AF-301). This was a bare `.output()`, which blocks until the
        // child exits with no timeout; a wedged tmux held this request open for
        // 697s on 2026-08-28. `run_bounded_output` rather than `run_bounded`
        // because the WARN below needs `status` and `stderr`.
        let mut lsc = std::process::Command::new("tmux");
        let format = "#{session_name}:#{session_activity}:#{session_created}:#{window_activity}";
        if let Some(name) = lane {
            // One worker: its pane's own facts come in the same answer. Two more tmux calls
            // asked for them, and each is a process start that a send waited for.
            let pt = Self::lane_probe_target(name);
            lsc.args(["list-panes", "-t", &pt, "-F", &format!("{format}{LANE_PANE_FIELDS}")]);
        } else {
            lsc.args(["list-sessions", "-F", format]);
        }
        lsc.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut tmux_out = run_bounded_output(lsc, probe_budget(), "list-sessions").ok_or(());
        let lane_pane = match &mut tmux_out {
            Ok(o) if lane.is_some() && o.status.success() => {
                let (listing, dead, pid) = split_lane_probe(&String::from_utf8_lossy(&o.stdout));
                o.stdout = listing.into_bytes();
                Some((dead, pid))
            }
            _ => None,
        };
        match &tmux_out {
            // One worker with no terminal is a stopped worker, not a lost fleet.
            Ok(o) if lane.is_some() && String::from_utf8_lossy(&o.stderr).contains("can't find session") => {}
            Ok(o) if !o.status.success() => tracing::warn!(
                status = %o.status,
                stderr = %String::from_utf8_lossy(&o.stderr).trim(),
                "tmux list-sessions failed — fleet will read as not-running"
            ),
            Err(_) => tracing::warn!(
                "tmux list-sessions did not answer within the probe budget, or failed to \
                 spawn — the last listing under two minutes old is used; with none, the \
                 fleet reads as not-running (AF-301)"
            ),
            _ => {}
        }
        // A SESSION WHOSE PANES ARE ALL DEAD HOSTS NOTHING (AMUX-2644).
        //
        // amux sets `remain-on-exit on` at spawn (backend/tmux.rs:208,
        // session_verbs.rs:5993) so a finished or failed command leaves a DEAD
        // PANE behind and its exit status stays observable, instead of the
        // whole session vanishing. That is deliberate and worth keeping. The
        // consequence nobody carried through to here: `list-sessions` still
        // lists such a session, so a worker whose pane died AT LAUNCH landed in
        // `running`, `agent_running` returned true at its first branch (a dead
        // pane is not "shell only"), and the lane reported running:true/idle
        // forever. It looks alive and it is a corpse.
        //
        // backend/tmux.rs has known how to see this since it was written — it
        // reads `#{pane_dead}` via list-panes for exactly this reason — and the
        // fleet listing never asked. One tmux call, not one per session, so the
        // cost is a second subprocess rather than N.
        //
        // FAILS OPEN, and that is the load-bearing half. If the query fails,
        // returns nothing, or tmux is absent, EVERY session stays in `running`.
        // Dropping the fleet on an unreadable probe is the failure this card's
        // own probe warning records: the obvious measurement reported "48 of 48
        // running lanes have no tmux session", which was absurd on its face and
        // entirely an artifact. A liveness filter that can empty the fleet is
        // worse than the bug it fixes.
        // BOUNDED (AF-301) — was a bare `.output()`.
        let all_panes_dead = if lane.is_some() {
            lane_pane.as_ref().map(|(dead, _)| sessions_with_all_panes_dead(dead)).unwrap_or_default()
        } else {
            let mut c = std::process::Command::new("tmux");
            c.args(["list-panes", "-a", "-F", "#{session_name}:#{pane_dead}"]);
            c.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null());
            run_bounded(c, probe_budget(), "list-panes/dead")
                .map(|out| sessions_with_all_panes_dead(&out))
                .unwrap_or_default()
        };
        if !all_panes_dead.is_empty() {
            tracing::warn!(
                target: "sessions",
                count = all_panes_dead.len(),
                sessions = %all_panes_dead.iter().take(10).cloned().collect::<Vec<_>>().join(","),
                "tmux sessions whose panes are ALL DEAD — excluded from running \
                 (remain-on-exit keeps the session after the command exits; AMUX-2644)"
            );
        }
        let listing = fleet_listing(lane.is_some(), &tmux_out, std::time::Instant::now());
        if let Some(text) = listing {
            for l in text.lines() {
                let Some((n, a, c)) = parse_list_sessions_line(l) else {
                    continue;
                };
                if lane.is_some_and(|lane| n != format!("amux-{lane}"))
                    || all_panes_dead.contains(n)
                {
                    continue;
                }
                running.insert(n.to_string());
                if let Some(ts) = a {
                    activity.insert(n.to_string(), ts);
                }
                if let Some(ts) = c {
                    created.insert(n.to_string(), ts);
                }
            }
        }
        // ONE extra batched tmux call for the whole fleet (not per session):
        // which panes are a bare shell. `#{pane_current_command}` is the
        // foreground command, so an agent shows as `claude`/`node`/`codex`
        // and a stopped lane shows as `bash`. A session with several panes
        // counts as shell-only only if EVERY pane is a shell.
        let mut shell_only = BTreeSet::new();
        let mut provider_child_activity = BTreeSet::new();
        let mut claude_waiting_shells = BTreeSet::new();
        let mut background_jobs: BTreeMap<String, Vec<BackgroundJob>> = BTreeMap::new();
        let mut provider_children_measured = false;
        // BOUNDED (AF-301) — was a bare `.output()`.
        let panes_probe = if lane.is_some() {
            lane_pane.map(|(_, pid)| pid)
        } else {
            let mut c = std::process::Command::new("tmux");
            c.args(["list-panes", "-a", "-F", "#{session_name}:#{pane_pid}:#{pane_current_command}"]);
            c.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null());
            run_bounded(c, probe_budget(), "list-panes/pids")
        };
        if let Some(o) = panes_probe {
            const SHELLS: [&str; 8] = ["bash", "zsh", "sh", "fish", "dash", "ksh", "tcsh", "csh"];
            let mut any_live: BTreeSet<String> = BTreeSet::new();
            let mut seen: BTreeSet<String> = BTreeSet::new();
            let mut pane_roots: Vec<(String, String)> = Vec::new();
            // Panes whose FOREGROUND command is a shell but which might still host
            // an agent as a CHILD: (session, pane_pid). Collected here and probed
            // below only for sessions not already proven live by another pane.
            let mut shell_panes: Vec<(String, String)> = Vec::new();
            for l in o.lines() {
                // format is session:pid:cmd, but a session NAME can contain ':',
                // so split from the RIGHT twice: cmd, then pid.
                let Some((rest, cmd)) = l.rsplit_once(':') else {
                    continue;
                };
                let Some((sess, pid)) = rest.rsplit_once(':') else {
                    continue;
                };
                if !running.contains(sess) {
                    continue;
                }
                seen.insert(sess.to_string());
                pane_roots.push((pane_root_key(sess), pid.trim().to_string()));
                let cmd = cmd.trim().trim_start_matches('-');
                if !SHELLS.contains(&cmd) {
                    any_live.insert(sess.to_string());
                } else {
                    shell_panes.push((sess.to_string(), pid.trim().to_string()));
                }
            }
            // AMUX-3: a foreground SHELL can still host a live agent as a child.
            // ai-video-editor read as not-running while claude (working, 80k tokens)
            // ran as a child of its pane's bash, so #{pane_current_command}="bash".
            // The live is_running() already uses pgrep -P; do the same here so the
            // fleet list agrees with it instead of hiding a running lane behind a
            // shell it never actually returned to. Bounded: only shell-foreground
            // panes whose session is not already proven live by another pane.
            // BOUNDED PER CALL *AND* IN TOTAL (AF-301). This was a bare
            // `.output()` inside a per-shell-pane loop, so a 50-lane fleet did
            // ~50 unbounded subprocess spawns per cache miss (TTL 2s) — the
            // densest place in the request for a wedge to start. A per-call
            // bound alone is not enough: 50 calls each just under budget is
            // still minutes, so the LOOP carries its own deadline.
            //
            // Skipping is disclosed rather than silent (ethos rule 4). A lane
            // dropped here is simply not proven live by its children, which
            // reads as shell-only — so the count has to be visible or the fleet
            // quietly looks idler than it is.
            // ONE `ps`, NOT N `pgrep`s (AMUX-3894, 2026-08-29).
            //
            // The loop deadline above did its job and then BECAME the defect. Every
            // amux lane is launched as `bash -c "... ; claude ..."`, so its pane's
            // `#{pane_current_command}` is `bash` and essentially EVERY lane needs
            // this child rescue — the rescue is the common path, not the rare one.
            // At 57 lanes the cumulative 5s budget ran out partway through, and the
            // remainder were counted as unproven, which reads as shell-only, which
            // reads as `running: false`.
            //
            // Measured 2026-08-29 21:00, load 25, 57 tmux sessions and 122 live
            // claude processes: `skipped=22 budget_s=5.0`, and three consecutive
            // GETs of /api/sessions returned 40, 37 and 32 running out of 58, with a
            // DIFFERENT set each time. Nothing had died. The set flapped because
            // which lanes fell past the deadline depended on scheduling.
            //
            // That is not cosmetic. `steering skipped session=<x> reason=not-running`
            // appeared 143 times in the same window, so queued steering was being
            // dropped for lanes that were alive and idle — which is exactly the
            // `queue.has_live_consumer` invariant firing on AMUX-3883 ("a live
            // consumer sitting IDLE with an old item in front of it"). One bad
            // liveness read produced a false fleet view, silent message loss, and a
            // failing invariant that read as a delivery bug.
            //
            // The budget was the right instinct against a wedge and the wrong shape
            // for the load: N sequential subprocesses cannot be made safe by timing
            // them, only by not being N. `pgrep -P <pid>` asks "does this pid have a
            // child"; `ps -eo ppid=` answers that for EVERY pid in one call, so the
            // whole question costs one subprocess regardless of fleet size. That is
            // the same move already made directly above for the per-session tmux
            // calls ("One tmux call, not one per session").
            //
            // FAILS DISCLOSED, not silent (ethos rule 4). If the single probe fails
            // there is no partial answer to misread: nothing is proven live by
            // children, the WARN says so once, and the count it reports is the whole
            // shell-pane set rather than a scheduling-dependent slice of it.
            let mut ppids_with_children: std::collections::BTreeSet<String> =
                std::collections::BTreeSet::new();
            let ps_probe = {
                let mut c = std::process::Command::new("ps");
                c.args(["-eo", "pid=,ppid=,state=,comm="])
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null());
                run_bounded(c, probe_budget(), "ps/ppid")
            };
            match &ps_probe {
                Some(out) => {
                    provider_children_measured = !out.trim().is_empty();
                    for line in out.lines() {
                        let mut fields = line.split_whitespace();
                        let _pid = fields.next();
                        if let Some(ppid) = fields.next() {
                            ppids_with_children.insert(ppid.to_string());
                        }
                    }
                    provider_child_activity = sessions_with_codex_tool_children(&pane_roots, out);
                    claude_waiting_shells = claude_lanes_with_only_waiting_shells(&pane_roots, out);
                    // Name each lane's background jobs, with their age: one more
                    // `ps`, and only for the Bash-tool shells found above.
                    let shells = claude_shell_pids(&pane_roots, out);
                    if shells.values().any(|pids| !pids.is_empty()) {
                        let mut c = std::process::Command::new("ps");
                        // The whole list, of which only the shells' rows are read: on macOS
                        // `ps -p` with two or more pids costs 12 times as much (0.95 s of
                        // CPU against 0.08 s, 2026-12-26).
                        c.args(["-axo", "pid=,etime=,args="])
                            .stdout(std::process::Stdio::piped())
                            .stderr(std::process::Stdio::null());
                        let args_out = run_bounded(c, probe_budget(), "ps/jobs").filter(|o| !o.is_empty());
                        if args_out.is_none() {
                            // The shells are there; what they run was not read.
                            background_jobs = remembered_jobs(Some(&shells));
                            claude_waiting_shells.retain(|s| known_to_only_wait(shells.get(s), background_jobs.get(s)));
                        }
                        if let Some(args_out) = args_out {
                            background_jobs = background_jobs_from_ps(&shells, &args_out);
                            if background_jobs.values().flatten().any(|j| j.waits_on.is_some()) {
                                let mut all = std::process::Command::new("ps");
                                all.args(["-axo", "pid=,args="])
                                    .stdout(std::process::Stdio::piped())
                                    .stderr(std::process::Stdio::null());
                                if let Some(all_args) = run_bounded(all, probe_budget(), "ps/wait-patterns") {
                                    note_held_wait_loops(recount_waits(&mut background_jobs, &all_args));
                                }
                            }
                            // A shell running a script is work even while that
                            // script sleeps between writes; only lanes whose
                            // every job is a watch loop stay "only waiting".
                            claude_waiting_shells.retain(|s| {
                                background_jobs.get(s).is_none_or(|jobs| jobs.iter().all(|j| j.waiting))
                            });
                            remember_jobs(&pane_roots, &background_jobs);
                        }
                    } else if provider_children_measured {
                        remember_jobs(&pane_roots, &background_jobs);
                    }
                }
                None => {
                    background_jobs = remembered_jobs(None);
                    background_jobs.retain(|s, _| pane_roots.iter().any(|(root, _)| root == s));
                    claude_waiting_shells = background_jobs.iter().filter(|(_, jobs)| jobs.iter().all(|j| j.waiting)).map(|(s, _)| s.clone()).collect();
                    tracing::warn!(
                        target: "amux::sessions",
                        budget_s = probe_budget().as_secs_f64(),
                        "child-process liveness probe (ps -eo ppid=) did not answer — no lane can be \
                         proven live by its children this pass, so shell-foreground lanes will read \
                         as shell-only (AMUX-3894)"
                    )
                }
            }
            let mut pgrep_skipped = 0usize;
            for (sess, pid) in shell_panes {
                if any_live.contains(&sess) || pid.is_empty() {
                    continue;
                }
                if ps_probe.is_none() {
                    pgrep_skipped += 1;
                    continue;
                }
                if ppids_with_children.contains(&pid) {
                    any_live.insert(sess.clone());
                }
            }
            // Reached only when the single `ps` probe itself failed, so the count is
            // now the WHOLE shell-pane set rather than a scheduling-dependent slice
            // of it. That distinction is the point of AMUX-3894: this number used to
            // vary run to run on a healthy machine, which made it unreadable as a
            // signal. A non-zero count here now means one thing — `ps` did not
            // answer — and the advice is no longer "raise the timeout", because
            // there is no longer a per-lane cost for a timeout to be too small for.
            if pgrep_skipped > 0 {
                tracing::warn!(
                    target: "amux::sessions",
                    unproven = pgrep_skipped,
                    "child-process liveness could not be established for these shell-foreground \
                     lanes because `ps -eo ppid=` did not answer; they will read as shell-only \
                     (and therefore not-running) this pass. This is a wedged/absent ps, NOT a \
                     budget that needs raising (AMUX-3894)."
                );
            }
            for s in seen {
                if !any_live.contains(&s) {
                    shell_only.insert(s);
                }
            }
        }
        let mut reports = conn
            .query_row(
                "SELECT value FROM prefs WHERE key='session_reports'",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(serde_json::Value::Null);
        // Both event queries tolerate the table being absent (a fresh Rust-only
        // AMUX_HOME): no events simply means the activity fallback decides.
        let mut transitions = BTreeMap::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT session, type, MAX(ts) FROM session_events \
             WHERE type IN ('session.working','session.idle','session.waiting') \
             GROUP BY session",
        ) {
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, f64>(2)?,
                ))
            });
            if let Ok(rows) = rows {
                for row in rows.flatten() {
                    let st = match row.1.as_str() {
                        "session.working" => "active",
                        "session.waiting" => "waiting",
                        _ => "idle",
                    };
                    transitions.insert(row.0, (st.to_string(), row.2));
                }
            }
        }
        let mut started = BTreeMap::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT session, MAX(ts) FROM session_events \
             WHERE type='session.started' GROUP BY session",
        ) {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))
            {
                for (s, ts) in rows.flatten() {
                    started.insert(s, ts);
                }
            }
        }
        for name in running.iter().filter_map(|tmux| tmux.strip_prefix("amux-")) {
            let fallback = started.get(name).copied().unwrap_or(0.0);
            started.insert(
                name.to_owned(),
                super::native_status::launch_started_at(name, fallback),
            );
        }
        for name in running.iter().filter_map(|tmux| tmux.strip_prefix("amux-")) {
            if let Some(report) = reports.get_mut(name) {
                if let Some(ts) = crate::api::session_verbs::native_claude_interrupt(name, report) {
                    report["transcript_interrupt_ts"] = json!(ts);
                }
            }
        }
        let codex_turns = running
            .iter()
            .filter_map(|tmux| tmux.strip_prefix("amux-"))
            .filter_map(|name| {
                crate::api::session_verbs::codex_rollout_turn_signal(name)
                    .map(|signal| (name.to_string(), signal))
            })
            .collect();
        let hookless_workers = running
            .iter()
            .filter_map(|tmux| tmux.strip_prefix("amux-"))
            .filter(|name| {
                let no_current_report = no_current_hook_report(
                    reports.get(*name),
                    started.get(*name).copied().unwrap_or(0.0),
                );
                // A fresh Claude worker has no Stop hook yet. Its recognized idle
                // composer must stay observable after its last repaint ages out.
                no_current_report
                    || crate::config::parse_env_file(
                        &amux_home().join("sessions").join(format!("{name}.env")),
                    )
                    .get("CC_PROVIDER")
                    .is_some_and(|provider| provider == "gemini")
            })
            .map(str::to_string)
            .collect();
        running.extend(super::iterm2::running_workers(&amux_home(), lane));
        FleetSignals {
            hookless_workers,
            activity,
            created,
            running,
            shell_only,
            reports,
            transitions,
            started,
            codex_turns,
            provider_child_activity,
            provider_children_measured,
            claude_waiting_shells,
            background_jobs,
            panes: BTreeMap::new(),
            subagent_activity: subagent_activity_for_request(),
            now: chrono::Utc::now().timestamp() as f64,
        }
    }

    /// A derived idle is usable only with positive evidence. The activity
    /// fallback can label a silent/missing probe idle for display, never grant
    /// permission to send into an unknown worker.
    pub(crate) fn turn_boundary_status(&self, name: &str) -> Option<String> {
        if !self.worker_running(name) {
            return None;
        }
        let (status, ex) = self.derive_status_explain(name, true);
        // NOTHING AUTOMATED ACTS ON A GUESS. `unknown` means the only evidence
        // is an inferred screen read while this worker's status channel is not
        // healthy; dispatch and nudges wait for real evidence.
        // Only a guessed IDLE can trigger delivery; a guessed active already holds.
        if ex["projection"]["agent_state"] == "unknown" && status == "idle" {
            let key = format!("unknown-agent-state-boundary:{name}");
            if crate::log_dedupe::first_this_bucket(&key, crate::log_dedupe::hour_bucket(self.now)) {
                tracing::warn!(target: "status_truth", session = name, measured = true, n_considered = 1,
                    verdict = "boundary_refused_unknown_state",
                    telemetry = %ex["projection"]["telemetry"]["health"].as_str().unwrap_or(""),
                    decided_by = %ex["decided_by"].as_str().unwrap_or(""),
                    "no automated delivery: agent state is unknown (inferred evidence, unhealthy telemetry)");
            }
            return None;
        }
        let structured =
            ex["report"]["applied"] == true || ex["codex_rollout"]["from_this_life"] == true;
        let pane_boundary = self
            .pane_of(name)
            .map(crate::api::session_verbs::pane_is_at_boundary);
        let measured = structured || pane_boundary.is_some();
        if !structured && status == "idle" && pane_boundary != Some(true) {
            let key = format!("unrecognized-idle-boundary:{name}");
            if crate::log_dedupe::first_this_bucket(&key, crate::log_dedupe::hour_bucket(self.now))
            {
                tracing::warn!(target: "status_truth", session = name, measured = pane_boundary.is_some(),
                    verdict = "idle_display_without_delivery_boundary",
                    "worker displays idle but no recognized terminal boundary permits queued delivery; inspect provider UI drift");
            }
            return None;
        }
        if !structured && status == "idle" && pane_boundary == Some(true) {
            let key = format!("measured-fallback-boundary:{name}");
            if crate::log_dedupe::first_this_bucket(&key, crate::log_dedupe::hour_bucket(self.now))
            {
                tracing::info!(target: "status_truth", session = name, measured = true, n_considered = 1,
                    verdict = "idle_boundary_measured_without_current_hook",
                    "recognized live composer restores dispatch after absent or expired structured report");
            }
        }
        if measured && ex["decided_by"] == "codex_stale_active_refused" {
            let key = format!("structured-boundary:{name}");
            if crate::log_dedupe::first_this_bucket(&key, crate::log_dedupe::hour_bucket(self.now))
            {
                tracing::warn!(target: "status_truth", session = name, measured = true, n_considered = 1,
                    verdict = "boundary_stale_codex_footer_refused",
                    "Workers and steering agree: stale Codex footer has no live heartbeat or child; boundary is idle");
            }
        }
        measured.then_some(status)
    }

    /// Is `name`'s worker alive, through its OWN type's execution adapter
    /// (ACW-6) — the same dispatch `python_fleet_sessions` uses for the
    /// `running` field the fleet list shows.
    ///
    /// `agent_running(&format!("amux-{name}"))` answers a narrower, TERMINAL
    /// question: is there a live process inside this tmux pane. A chat
    /// worker has no tmux session at all (`chat_worker.rs`: "No tmux pane, no
    /// worktree"), so that call always reads `false` for one, regardless of
    /// whether its provider turn is genuinely running. Every caller that
    /// means "is this worker alive" — status derivation, the turn-boundary
    /// gate, steering delivery, stop verification — needs THIS function, not
    /// `agent_running` directly, or a chat worker reads `not_running` and
    /// `idle` no matter what it is actually doing (measured live 2026-09-26:
    /// `amux-chatbot` mid-turn, `/chat` reporting `busy: true`, while
    /// `/status-explain` — which called `agent_running` directly — said
    /// `decided_by: "not_running"`).
    pub fn worker_running(&self, name: &str) -> bool {
        match crate::api::worker_exec::adapter_for_session(name).running(name) {
            crate::api::worker_exec::Dispatch::Handled(r) => r,
            crate::api::worker_exec::Dispatch::Terminal => {
                self.agent_running(&format!("amux-{name}"))
            }
        }
    }

    /// Is there a WORKER in this tmux session, not merely a tmux session?
    /// This is the question the card is asking, and the one
    /// `session_verbs::is_running` answers for `/info`, restart and delete.
    /// Call this instead of touching `running` directly, or the two answers
    /// drift again.
    pub fn agent_running(&self, tmux_name: &str) -> bool {
        // The tmux SESSION must exist either way — a self-report cannot resurrect a
        // lane whose session is gone.
        if !self.running.contains(tmux_name) {
            return false;
        }
        // Primary: the pane scrape says an agent is the foreground command (or, via
        // the pgrep rescue, a child of a foreground shell).
        if !self.shell_only.contains(tmux_name)
            || tmux_name.strip_prefix("amux-").is_some_and(super::worker_exec::is_shell)
        {
            return true;
        }
        // A successful process-tree probe plus an empty shell is positive
        // termination evidence. Hooks cannot report SIGKILL, and a previous
        // active hook must not resurrect that process for the trust window.
        if self.provider_children_measured {
            return false;
        }
        // AF-82 / D1: a lane that SELF-REPORTED an active agent recently is running,
        // even when the pane scrape reads shell-only — an agent launched as a child
        // of a wrapper shell, or nested a level deeper than the pgrep rescue reaches.
        // The self-report is the harness reporting its own state (the D1 exit) and
        // the scrape is the FALLBACK; `running` ignored it while `status` already
        // honoured it, so ai-video-editor read running=False with an `active` report
        // 57s old. Same freshness guards the status override uses (from_this_life +
        // live), active/waiting only (an idle report does not assert a live agent).
        if let Some(name) = tmux_name.strip_prefix("amux-") {
            if let Some(rep) = self.reports.get(name) {
                let st = rep["state"].as_str().unwrap_or("");
                let ts = rep["ts"].as_f64().unwrap_or(0.0);
                let from_this_life = self.started.get(name).copied().unwrap_or(0.0) <= ts;
                let live = self.now - ts < env_secs("AMUX_HOOKS_LIVE_S", 1800.0);
                if from_this_life && live && (st == "active" || st == "waiting" || st == "blocked")
                {
                    return true;
                }
            }
        }
        false
    }

    /// How recent must physical evidence be to falsify a reported `idle`, and
    /// how old must that report be before evidence is allowed to falsify it?
    ///
    /// One number for both halves because it is one question: how long after a
    /// lane last spoke do we keep taking its word for it. Inside the window the
    /// report wins (it is the D1 exit — the harness reporting its own state
    /// beats any scrape of it, and this is where the report/repaint race
    /// lives); outside it, a pane that is demonstrably mid-turn wins.
    pub(super) fn contradiction_window(&self) -> f64 {
        env_secs("AMUX_IDLE_CONTRADICTION_S", 60.0)
    }

    /// Is this lane's pane worth reading, and worth believing?
    ///
    /// ONE predicate, two callers — [`Self::capture_panes`] decides what to
    /// capture and [`Self::pane_of`] decides what to believe. If they ever
    /// drift, the derivation reads a pane the capture never took (or refuses
    /// one it did) and two readers of the same struct disagree about the same
    /// lane. Keeping it here also means a caller CANNOT make a parked lane's
    /// scrollback count as evidence by stuffing the map.
    pub fn pane_probe_candidate(&self, name: &str) -> bool {
        let act = self
            .activity
            .get(&format!("amux-{name}"))
            .copied()
            .unwrap_or(0) as f64;
        let report_current = self.reports.get(name).is_some_and(|r| {
            report_applies(
                r["state"].as_str().unwrap_or(""),
                r["ts"].as_f64().unwrap_or(0.0),
                self.started.get(name).copied().unwrap_or(0.0),
                self.now,
            )
        });
        // Losing a hook must not also disable its fallback. A quiet worker
        // whose report expired still needs a bounded current pane observation.
        // This admits measurement, never delivery: the boundary classifier
        // still requires a recognized nonempty composer and rejects live work.
        self.now - act < self.contradiction_window()
            || self.hookless_workers.contains(name)
            || (self.agent_running(&format!("amux-{name}")) && !report_current)
    }

    /// An `active` report whose last hook edge is over 5 minutes old: the lane
    /// may be frozen on a prompt that fires no hook. A prompt already seen is
    /// looked at every pass until it is gone: it does not repaint, so between one
    /// and five minutes nothing else captured it and the lane read active again.
    fn active_report_quiet(&self, name: &str) -> bool {
        crate::api::prompt_block::current(name).is_some() || self.reports.get(name).is_some_and(|r| {
            r["state"].as_str() == Some("active") && self.now - r["ts"].as_f64().unwrap_or(self.now) > 300.0
        })
    }

    /// A current, applying `idle` report: the main turn ended and nothing newer
    /// has superseded it.
    pub(super) fn idle_report_current(&self, name: &str) -> bool {
        self.reports.get(name).is_some_and(|r| {
            r["state"].as_str() == Some("idle")
                && report_applies(
                    "idle",
                    r["ts"].as_f64().unwrap_or(0.0),
                    self.started.get(name).copied().unwrap_or(0.0),
                    self.now,
                )
        })
    }

    /// Raw pane for a lane whose evidence is admissible: recently painted and
    /// non-empty.
    ///
    /// An EMPTY capture is `None`, never "no markers, therefore idle". A herdr
    /// lane refuses a history read while it is working, so mid-turn its
    /// capture is empty BY DESIGN — reading that as idle would label a working
    /// lane idle, which is this whole bug in a different costume.
    pub(super) fn pane_of(&self, name: &str) -> Option<&str> {
        if !self.pane_probe_candidate(name) {
            return None;
        }
        let raw = self.panes.get(name)?;
        (!raw.trim().is_empty()).then_some(raw.as_str())
    }

    /// Does the pane show UNAMBIGUOUS work — the evidence that may contradict
    /// a claim of idle?
    ///
    /// Composed from the two detectors that already exist rather than a third
    /// one: `pane_bar_says_generating` (the status bar's `esc to interrupt`,
    /// scoped to the bottom 3 lines by AMUX-2642 so a lane quoting the phrase
    /// cannot self-block) and `detect_claude_status` (the live spinner). Both
    /// answer "is the MAIN turn generating", which is the same question the
    /// steering gate asks — so a lane this reports as working is exactly a
    /// lane that would refuse a mid-turn delivery. A second spelling of the
    /// detector would be a second thing to keep in step with Claude Code's UI.
    /// Has a background agent of this lane written within the contradiction
    /// window? Reported `idle` describes the MAIN turn; this describes the lane.
    pub(super) fn subagents_working(&self, name: &str) -> bool {
        // A SUBAGENT'S CADENCE IS NOT THE MAIN PANE'S. The main pane paints ~6/s,
        // so 60s of silence (contradiction_window) means it went stale. A
        // subagent transcript is touched ONLY when the subagent emits a message
        // or tool result — an xhigh-effort THINKING subagent can go minutes
        // between writes while very much working. Gating on the 60s window read
        // a lane whose subagent was "still thinking with xhigh effort" as IDLE
        // while it was visibly crunching (wingtip, 2026-08-13: header IDLE over a
        // "✻ Crunching… still thinking" pane with 2 live agents). Use a window
        // sized to the subagent write cadence, not the pane's. idle -> active is
        // one-way, so the worst case of a generous window is a bounded LATE
        // CORRECTION after the agents actually finish — never a false "busy" that
        // sticks, which is the property this whole derivation protects.
        let window = env_secs("AMUX_SUBAGENT_WORKING_S", 240.0);
        // AMUX-3048: an EVENT-DRIVEN live count, when the lane reports one, is the
        // durable answer the mtime window could not give. A subagent transcript's
        // mtime cannot tell "thinking, will write in 90s" from "finished 30s ago";
        // a start (SubagentStart) / stop (SubagentStop) event pair can. A
        // positive reported count means a subagent is live RIGHT NOW even while
        // its transcript sits silent (the xhigh-thinking case, AMUX-3030), so it
        // flips the lane working where the mtime window read it idle.
        //
        // This is the SAFE half of the durable exit: it only ADDS a working
        // verdict (OR with the window), so it cannot regress a hookless lane —
        // gemini/codex send no such event, so there is no `subagents` key and the
        // verdict is pure mtime, unchanged. The count-AUTHORITATIVE "off"
        // direction (a count of 0 overriding a still-warm mtime — AMUX-3047's
        // up-to-4-minute false WORKING after a turn is done) is deliberately NOT
        // wired here yet: it needs a leak-safe reset that does not zero a live
        // run_in_background agent (which outlives the main turn, AMUX-2904).
        // Tracked as the follow-up on AMUX-3048.
        //
        // AMUX-4024: THE COUNT IS NOW AUTHORITATIVE IN BOTH DIRECTIONS, because
        // it finally exists. The paragraph above deferred the "off" direction
        // for a good reason and a wrong one. The good reason: zeroing on a
        // stale signal would kill a live `run_in_background` agent, which
        // outlives the main turn (AMUX-2904). The wrong one: it assumed the
        // count was being reported and only the rule was missing. It was not
        // being reported by anybody — `subagents_live` was null for 125 of 125
        // lanes on 2026-09-02, because no hook ever POSTed a lifecycle event
        // (now fixed in `scripts/hooks/hook-report.sh`). So this OR was not a
        // conservative choice between two signals; it was the mtime window
        // alone, wearing a second name.
        //
        // With real start/stop events the deferral's own condition is met: a
        // background agent's `stop` fires when IT finishes, not when the main
        // turn does, so a count that is still positive is exactly the live
        // background agent the comment was protecting. Preferring the count
        // where we have one ends AMUX-3047's up-to-four-minute false WORKING —
        // The owner, 2026-09-02, mvs-pitr: header WORKING with an AGENTS badge over
        // an empty composer, decided_by `contradiction_subagents_working`, on
        // nothing but a warm transcript from agents that had already finished.
        //
        // `None` still means the mtime window, unchanged, and that is the whole
        // blast radius for a lane amux cannot hook: gemini and codex send no
        // events, have no `subagents` key, and read exactly as they did before.
        // A LOST `stop` is the residual and it is one-directional (a lane stuck
        // WORKING, never a lane stuck idle); `subagents_live` is published in
        // the sessions payload and in every status-history row so the leak is
        // countable rather than mysterious.
        //
        // A COUNT NOBODY HAS REPORTED IN A DAY IS A LEAK, NOT A LIVE AGENT
        // (owner, 2026-11-08: "This status is wrong" on mixpeek-general, WORKING
        // with an AGENTS badge over a finished turn). Three SubagentStop events
        // were lost, its last report said count=3, and that report was 36h old
        // while the three transcripts had not been written for 114h. A live
        // subagent keeps its lane reporting (its tool calls fire hooks), so a
        // positive count is believed only while the report that carries it is
        // inside the idle trust window; past it, the transcripts decide.
        let mtime = || self.subagent_activity.get(name).is_some_and(|m| self.now - m < window);
        match self.reported_subagent_count(name) {
            Some(c) if c > 0 && !self.subagent_count_current(name) => {
                warn_subagent_count_expired(name, c);
                mtime()
            }
            Some(c) => c > 0,
            None => mtime(),
        }
    }

    /// Is the report carrying the live-subagent count young enough to believe?
    pub(super) fn subagent_count_current(&self, name: &str) -> bool {
        // The count's own stamp when the lane sent one, else its report's.
        let ts = self
            .reports
            .get(name)
            .and_then(|r| r["subagents"]["ts"].as_f64().or_else(|| r["ts"].as_f64()))
            .unwrap_or(0.0);
        self.now - ts < env_secs("AMUX_HOOKS_LIVE_IDLE_S", 86400.0)
    }

    /// The raw event-driven live-subagent count a lane last reported (AMUX-3048),
    /// or `None` when the lane has never reported one (a hookless / mtime-only
    /// lane, e.g. gemini/codex). Exposed in the sessions payload so a LEAKED
    /// count — a lost SubagentStop pinning a lane "working" — is diagnosable
    /// rather than hidden. It is also the field the count-AUTHORITATIVE "off"
    /// direction follow-up (AMUX-3047) will read to override a warm mtime.
    pub(super) fn reported_subagent_count(&self, name: &str) -> Option<i64> {
        self.reports
            .get(name)
            .and_then(|r| r.get("subagents"))
            .and_then(|s| s.get("count"))
            .and_then(serde_json::Value::as_i64)
    }

    /// Provider agent identities behind `subagents_live`. Empty is distinct
    /// from unavailable through the sibling count: count=null means this lane
    /// has no lifecycle producer; count=0 plus [] means it reported a final
    /// stop. Keeping the ids in status-explain makes duplicate/missing-agent
    /// failures visible without reconstructing hook delivery from text logs.
    pub(super) fn reported_subagent_ids(&self, name: &str) -> Option<Vec<String>> {
        self.reports
            .get(name)
            .and_then(|r| r.get("subagents"))
            .and_then(|s| s.get("live_ids"))
            .and_then(serde_json::Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
    }

    pub(super) fn pane_says_working(&self, name: &str) -> bool {
        let Some(raw) = self.pane_of(name) else {
            return false;
        };
        // Codex/ollama have an explicit, ordered terminal boundary. If the
        // newest frame paints a fresh prompt/model bar, that current-state
        // evidence outranks stale "Working" rows, queued-message prose, and
        // the model-agnostic churn history below. Active Codex frames still
        // return true when their newest boundary is the working row. `None`
        // means this is not structurally a Codex-family pane, so Claude/Gemini
        // retain the existing hooks + bar + churn logic unchanged.
        if let Some(generating) = crate::backend::adapter::codex_pane_generation_state(raw) {
            return generating;
        }
        // THE BAR PHRASE ALONE NO LONGER PROVES A GENERATING MAIN TURN
        // (AMUX-2959, the owner at 1am: "this worker says working" over an idle
        // prompt). Claude Code now shows "esc to interrupt" in the status bar
        // whenever BACKGROUND AGENTS exist — including with the main turn idle
        // at an empty composer. Three lanes read WORKING that way while their
        // agents sat "awaiting input" (transcripts quiet, agents_working:false
        // in the same payload — the response was disagreeing with itself).
        //
        // pane_bar_says_generating's own doc records the ambiguity and decides
        // fail-CLOSED, which is right for its other consumer (steer_decide:
        // reading ambiguous as busy defers a message; reading it as idle types
        // into a live turn). For DISPLAY the costs invert: this predicate
        // feeds the idle->active contradiction, whose contract is UNAMBIGUOUS
        // work — and an agents-hint bar over an idle composer is ambiguous by
        // the detector's own documentation. So here the bar phrase only counts
        // when the bar does NOT carry the agents hint; a generating main turn
        // with agents still flips via the spinner (detect == "active"), which
        // the streaming-essay counterexample in that doc block also shows.
        let bar_generating = crate::api::session_verbs::pane_bar_says_generating(raw);
        let bar_has_agents = {
            let clean = crate::backend::adapter::strip_ansi(raw);
            clean
                .lines()
                .filter(|l| !l.trim().is_empty())
                .rev()
                .take(3)
                .any(|l| l.contains("agents") || l.contains("agent ·"))
        };
        (bar_generating && !bar_has_agents)
            || crate::api::session_verbs::detect_claude_status(raw) == "active"
            // The model-agnostic leg (AMUX-3433): several DISTINCT content
            // frames inside the window means something is REDRAWING above the
            // bar, whatever glyphs it uses. This is what catches the spinner
            // variant no string rule knows yet — the AMUX-3426 class without
            // the next screenshot. Observations exist only for admissible
            // captured panes, so a lane that stops painting goes quiet here
            // on its own.
            || self.pane_churning(name)
    }

    /// See the churn block above [`note_pane_frame`].
    pub(crate) fn pane_churning(&self, name: &str) -> bool {
        if self.pane_of(name).is_none() {
            return false;
        }
        pane_churn_distinct(name, self.now, self.contradiction_window()) >= CHURN_MIN_DISTINCT
    }

    /// Distinct content-frames observed in the last `age_s` seconds — i.e.
    /// SINCE a claim made that long ago (AMUX-3896).
    ///
    /// [`Self::pane_churning`] asks "is this lane redrawing?" over the fixed
    /// contradiction window. This asks the narrower question the fresh-idle
    /// gate needs: "has it redrawn since it told us it was DONE?" The window
    /// has to start at the claim, or the count includes frames from the turn
    /// the lane just finished and every stop-hook would look like live work.
    ///
    /// Zero when the pane is inadmissible, same as `pane_churning` — no
    /// captured frames means no evidence, never "therefore idle".
    pub(crate) fn pane_churn_since(&self, name: &str, age_s: f64) -> usize {
        if self.pane_of(name).is_none() {
            return 0;
        }
        pane_churn_distinct(name, self.now, age_s.max(0.0))
    }

    /// Capture the panes that could contradict a report.
    ///
    /// Only lanes that painted inside the contradiction window — typically a
    /// handful of a 60-lane fleet (measured: 4 of 63 on 2026-08-09). A lane
    /// that has not painted cannot be mid-turn: Claude Code repaints its
    /// spinner roughly six times a second.
    ///
    /// Behind a 2s cache, because the typical case is not the one that hurts.
    /// Measured on this box: 4 painting lanes cost 44ms, but a fleet-wide
    /// broadcast puts all 63 lanes in the candidate set and costs 473ms — and
    /// this runs on the board's `stale` computation, which the dashboard polls.
    /// A TTL two orders of magnitude below the contradiction window cannot
    /// change a verdict, and it makes the board and the session list read the
    /// SAME frame rather than two captures 20ms apart.
    pub fn capture_panes(&mut self) {
        let ttl = env_secs("AMUX_PANE_CACHE_TTL_S", 2.0);
        let cache = pane_cache();
        if let Ok(c) = cache.lock() {
            if self.now - c.0 < ttl {
                self.panes = c.1.clone();
                return;
            }
        }
        let names: Vec<String> = self
            .running
            .iter()
            .filter_map(|t| t.strip_prefix("amux-"))
            // Also an idle-reported lane: its footer is the only place a
            // background shell shows, and a static footer never repaints, so
            // the paint-recency gate alone never captured it (2026-09-30: three
            // gs12 workers read `idle` for an hour with pushes running). The
            // capture is used for that footer marker only; pane_of still
            // applies the freshness gate to every other pane-based claim.
            // And an `active` report with no new hook edge for 5 minutes: a lane
            // frozen on a permission prompt sends none and may not repaint
            // (gs12-mvs, 2026-10-07), so only its pane can say it is blocked.
            .filter(|n| self.pane_probe_candidate(n) || self.idle_report_current(n) || self.active_report_quiet(n))
            .map(String::from)
            .collect();
        for chunk in names.chunks(12) {
            let handles: Vec<_> = chunk
                .iter()
                .map(|name| {
                    let n = name.clone();
                    std::thread::spawn(move || {
                        let pt = pane_target(&format!("amux-{n}"));
                        capture_pane_bounded(&pt, &n).map(|raw| (n, raw))
                    })
                })
                .collect();
            for h in handles {
                if let Ok(Some((n, raw))) = h.join() {
                    // Churn evidence (AMUX-3433): only REAL captures record —
                    // a cache hit re-serves the same frame and adds no
                    // information about repainting.
                    note_pane_frame(&n, &raw, self.now, self.contradiction_window());
                    self.panes.insert(n, raw);
                }
            }
        }
        // Store even an EMPTY result: "nothing was painting" is an answer, and
        // a cache that only remembers hits re-probes hardest exactly when the
        // fleet is quiet and there is nothing to find.
        if let Ok(mut c) = pane_cache().lock() {
            *c = (self.now, self.panes.clone());
        }
    }

    /// Lanes whose pane was actually read, with the evidence verdict for each.
    ///
    /// The consistency check (`invariants::checks::status_agrees_with_pane`)
    /// reads its two sides from here and from `derive_status` — one struct,
    /// one capture, one pair of detectors. A check that re-derives either side
    /// its own way is a second implementation that can drift from the thing it
    /// audits, and then its verdict is about itself.
    ///
    /// Excludes shell-only lanes: those have a tmux window and no worker, so
    /// "the card disagrees with the pane" is not a meaningful question for
    /// them.
    pub fn probed_lanes(&self) -> Vec<(String, bool)> {
        self.panes
            .keys()
            .filter(|n| self.agent_running(&format!("amux-{n}")))
            .filter(|n| self.pane_of(n).is_some())
            .map(|n| (n.clone(), self.pane_says_working(n)))
            .collect()
    }
}

/// lane -> newest subagent-transcript mtime, in ONE pass over
/// `~/.claude/projects/<proj>/<conversation>/subagents/`.
///
/// The owning lane resolves through `session_verbs::conversation_owner` —
/// meta claim first, LAST title record second — the same resolution the
/// token-ledger indexer and the /subagents endpoint use, not a fourth
/// spelling of it. The first cut here read the parent's FIRST line, which
/// reintroduced the staleness AMUX-2612 fixed: the `amux` lane's conversation
/// is still titled 'amux-rust' on line 0, so its agents were attributed to a
/// lane that no longer exists and `amux` itself read as having none.
///
/// Only conversations with subagent activity in the last hour resolve an
/// owner — every consumer asks about minutes, and the title fallback is a
/// bounded tail read that is not worth paying for July's transcripts.
///
/// TTL-cached: FleetSignals::load runs per /api/sessions request AND the
/// stuck-composer sweep reads the same map; the underlying answer cannot
/// change faster than agents write, so [`SUBAGENT_SCAN_TTL_S`] of staleness
/// is free.
///
/// ONE SCAN AT A TIME (Mac hog RCA 20261026-235522). The walk covers every
/// conversation under ~/.claude/projects: 8,217 project dirs and 12,747
/// conversations on 2026-10-27, and under load one walk held a worker thread
/// for the whole 5s sample. With a 10s TTL and no guard, every /api/sessions
/// request that arrived after the cache expired started its own walk while
/// the first was still running (1,446 calls an hour), and the server ran at
/// 325% CPU on two cleanup ticks in a row. A caller that finds a scan in
/// flight now returns the previous answer; [`subagent_cache_step`] decides.
pub(crate) fn scan_subagent_activity() -> BTreeMap<String, f64> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static SCANNING: AtomicBool = AtomicBool::new(false);
    let now = chrono::Utc::now().timestamp() as f64;
    let cached = SUBAGENT_CACHE.lock().map(|g| (g.0, g.1.clone())).unwrap_or((0.0, BTreeMap::new()));
    match subagent_cache_step(now, cached.0, SCANNING.load(Ordering::SeqCst)) {
        SubagentCacheStep::Fresh => return cached.1,
        SubagentCacheStep::InFlight => {
            SUBAGENT_SCAN_SKIPPED.fetch_add(1, Ordering::Relaxed);
            return cached.1;
        }
        SubagentCacheStep::Scan => {}
    }
    // Lost the race to another caller between the load and here: same answer.
    if SCANNING.swap(true, Ordering::SeqCst) {
        SUBAGENT_SCAN_SKIPPED.fetch_add(1, Ordering::Relaxed);
        return cached.1;
    }
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            SCANNING.store(false, Ordering::SeqCst);
        }
    }
    let _done = Done;
    let started = std::time::Instant::now();
    let (out, n_conv) = scan_subagent_activity_walk(now);
    let ms = started.elapsed().as_millis();
    if ms >= 1000 {
        tracing::warn!(elapsed_ms = ms as u64, conversations = n_conv,
            skipped_while_running = SUBAGENT_SCAN_SKIPPED.load(Ordering::Relaxed),
            verdict = "subagent_scan_slow", measured = true, n_considered = n_conv,
            "subagent activity scan was slow; callers in the meantime got the previous answer");
    }
    if let Ok(mut g) = SUBAGENT_CACHE.lock() {
        *g = (now, out.clone());
    }
    out
}

/// When the last scan started, and what it found.
static SUBAGENT_CACHE: std::sync::Mutex<(f64, BTreeMap<String, f64>)> = std::sync::Mutex::new((0.0, BTreeMap::new()));

/// [`scan_subagent_activity`] for a request: the last answer now, and a scan in
/// the background when it is stale. The request that found it stale used to run
/// the walk itself, so one worker list every 30 s waited for it: 72 walks over a
/// second in two hours, median 4.8 s, one 104 s (2026-12-19).
pub(crate) fn subagent_activity_for_request() -> BTreeMap<String, f64> {
    let (at, last) = SUBAGENT_CACHE.lock().map(|g| (g.0, g.1.clone())).unwrap_or((0.0, BTreeMap::new()));
    last_answer_and_refresh(chrono::Utc::now().timestamp() as f64, at, last, || {
        // A second caller's scan returns at once: one runs at a time.
        if let Err(e) = std::thread::Builder::new().name("subagent-scan".into()).spawn(scan_subagent_activity) {
            tracing::warn!(error = %e, verdict = "subagent_scan_not_started", measured = false, n_considered = 0,
                "could not start the subagent activity scan; the worker list keeps the previous answer");
        }
    })
}

fn last_answer_and_refresh<T>(now: f64, cached_at: f64, last: T, refresh: impl FnOnce()) -> T {
    if subagent_cache_step(now, cached_at, false) == SubagentCacheStep::Scan {
        refresh();
    }
    last
}

/// How long a subagent activity scan is reused (was 10s).
pub(crate) const SUBAGENT_SCAN_TTL_S: f64 = 30.0;
/// Callers that got the previous answer because a scan was running.
pub(crate) static SUBAGENT_SCAN_SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SubagentCacheStep {
    /// The cached answer is young enough.
    Fresh,
    /// Stale, but another caller is already scanning: reuse the old answer.
    InFlight,
    /// Stale and nobody is scanning: this caller scans.
    Scan,
}

pub(crate) fn subagent_cache_step(now: f64, cached_at: f64, scanning: bool) -> SubagentCacheStep {
    if now - cached_at < SUBAGENT_SCAN_TTL_S {
        SubagentCacheStep::Fresh
    } else if scanning {
        SubagentCacheStep::InFlight
    } else {
        SubagentCacheStep::Scan
    }
}

/// Conversations known to have a `subagents/` dir, from the last full walk.
struct SubagentDirs {
    walked_at: f64,
    dirs: Vec<SubagentDir>,
}
/// One conversation's subagents dir and what the last read of it saw.
struct SubagentDir {
    /// The conversation transcript.
    conv: std::path::PathBuf,
    /// Its `subagents/` dir.
    subs: std::path::PathBuf,
    /// The dir's own mtime at the last read: it moves when a subagent file is
    /// added, so a new subagent in a cold conversation is still read at once.
    dir_mtime: f64,
    /// Newest subagent transcript mtime at the last read (0 when none).
    newest: f64,
}
/// Between full walks a known dir is re-read only when its newest transcript
/// is this recent or the dir itself changed. Profile 2026-12-07 (desktop):
/// re-reading all 570 dirs and stat-ing 7,299 transcripts every 30 s was the
/// server's top active CPU frame (`subagent_mtimes`, 13% of active samples)
/// while 4 of those dirs had changed in 24 h. The cost: a subagent transcript
/// idle for over an hour that is APPENDED to again (not a new file) shows on
/// the next full walk, at most SUBAGENT_FULL_WALK_S later.
pub(crate) const SUBAGENT_HOT_S: f64 = 3600.0;
static SUBAGENT_DIRS: std::sync::Mutex<Option<SubagentDirs>> = std::sync::Mutex::new(None);
/// A full walk of ~/.claude/projects runs at most this often; between, only the
/// subagent dirs it found are read. Hog RCA 20261030-044026: the walk covered
/// 8,257 project dirs and 12,806 conversations every 30 s to find the 272 that
/// have subagents, and was the server's top steady CPU share (14.7%). A first
/// subagent in a conversation shows on the next full walk; a lane's REPORTED
/// subagent count, which outranks this mtime fallback, is unaffected.
pub(crate) const SUBAGENT_FULL_WALK_S: f64 = 600.0;

/// The walk itself: lane -> newest subagent mtime, and how many
/// conversations it looked at.
fn scan_subagent_activity_walk(now: f64) -> (BTreeMap<String, f64>, usize) {
    let projects = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
        .join(".claude/projects");
    let claims = crate::api::session_verbs::conversation_claims();
    let mut known = SUBAGENT_DIRS.lock().unwrap_or_else(|p| p.into_inner());
    let (newest, n_conv, full, _read) = subagent_newest(&projects, now, &mut known, SUBAGENT_FULL_WALK_S);
    if full {
        tracing::debug!(conversations = n_conv, subagent_dirs = newest.len(), verdict = "subagent_full_walk", "subagent scan walked every conversation");
    }
    let mut out: BTreeMap<String, f64> = BTreeMap::new();
    for (conv, t) in newest {
        let owner = crate::api::session_verbs::conversation_owner(&conv, &claims);
        if owner.is_empty() {
            continue;
        }
        let slot = out.entry(owner).or_insert(0.0);
        if t > *slot {
            *slot = t;
        }
    }
    (out, n_conv)
}

/// Conversation -> newest subagent transcript mtime, for conversations whose
/// subagents wrote in the last hour. A full walk when `known` is missing or
/// older than `full_every`, otherwise only the recorded dirs that are hot or
/// changed (SUBAGENT_HOT_S). Returns the conversations (full walk) or known
/// dirs (between walks) it considered, whether this was a full walk, and how
/// many subagents dirs it actually read.
fn subagent_newest(
    projects: &std::path::Path,
    now: f64,
    known: &mut Option<SubagentDirs>,
    full_every: f64,
) -> (Vec<(std::path::PathBuf, f64)>, usize, bool, usize) {
    let full = known.as_ref().is_none_or(|k| now - k.walked_at >= full_every);
    if full {
        let mut dirs = Vec::new();
        let mut n_conv = 0usize;
        if let Ok(projs) = std::fs::read_dir(projects) {
            for proj in projs.flatten() {
                let Ok(entries) = std::fs::read_dir(proj.path()) else {
                    continue;
                };
                for e in entries.flatten() {
                    let conv = e.path();
                    if conv.extension().and_then(|x| x.to_str()) != Some("jsonl") {
                        continue;
                    }
                    n_conv += 1;
                    let subs = conv.with_extension("").join("subagents");
                    if subs.is_dir() {
                        dirs.push(SubagentDir { conv, subs, dir_mtime: 0.0, newest: 0.0 });
                    }
                }
            }
        }
        for d in dirs.iter_mut() {
            d.dir_mtime = mtime_secs(&d.subs);
            d.newest = subagent_dir_newest(&d.subs);
        }
        let out = recent_subagents(&dirs, now);
        let read = dirs.len();
        *known = Some(SubagentDirs { walked_at: now, dirs });
        return (out, n_conv, true, read);
    }
    let k = known.as_mut().expect("checked above");
    let (mut read, mut skipped) = (0usize, 0usize);
    for d in k.dirs.iter_mut() {
        let dm = mtime_secs(&d.subs);
        if now - d.newest <= SUBAGENT_HOT_S || dm != d.dir_mtime {
            d.dir_mtime = dm;
            d.newest = subagent_dir_newest(&d.subs);
            read += 1;
        } else {
            skipped += 1;
        }
    }
    tracing::trace!(read, skipped, verdict = "subagent_scan_cold_skipped", measured = true, n_considered = read + skipped,
        "subagent scan re-read only the hot or changed dirs");
    (recent_subagents(&k.dirs, now), read + skipped, false, read)
}

fn mtime_secs(p: &std::path::Path) -> f64 {
    std::fs::metadata(p)
        .ok()
        .and_then(|md| md.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Newest `*.jsonl` mtime in one subagents dir (0 when none can be read).
fn subagent_dir_newest(subs: &std::path::Path) -> f64 {
    let Ok(files) = std::fs::read_dir(subs) else {
        return 0.0;
    };
    let mut newest = 0.0f64;
    for f in files.flatten() {
        if !f.file_name().to_string_lossy().ends_with(".jsonl") {
            continue;
        }
        // Through a link: a transcript storage tiering moved keeps its own time.
        if let Some(m) = std::fs::metadata(f.path())
            .ok()
            .and_then(|md| md.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        {
            newest = newest.max(m.as_secs_f64());
        }
    }
    newest
}

/// Conversations whose newest subagent transcript is under an hour old.
fn recent_subagents(dirs: &[SubagentDir], now: f64) -> Vec<(std::path::PathBuf, f64)> {
    dirs.iter()
        .filter(|d| d.newest > 0.0 && now - d.newest <= 3600.0)
        .map(|d| (d.conv.clone(), d.newest))
        .collect()
}

#[cfg(test)]
mod subagent_walk_tests {
    use super::*;

    /// Owner, 2026-12-10: a task says what it created. The cards and
    /// schedules the worker made while the task ran are in `outcome`, and a
    /// peer's, or one made before the task, are not; a task with no finished
    /// turn says why it has no reply rather than reading as an empty one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_task_names_the_cards_and_schedules_it_created() {
        use axum::extract::{Query, State};
        let dir = tempfile::tempdir().unwrap();
        let state = AppState {
            store: std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap()),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let t0 = 1_800_000_000.0_f64;
        state.store.write_async(move |c| {
            c.execute("INSERT INTO session_events (ts, session, type, data) VALUES (?1, 'w1', 'task.renamed', '{\"to\":\"ship it\"}')", [t0])?;
            c.execute("INSERT INTO session_events (ts, session, type, data) VALUES (?1, 'w1', 'task.renamed', '{\"to\":\"next\"}')", [t0 + 1000.0])?;
            for (id, who, at) in [("W-1", "w1", t0 + 10.0), ("W-2", "peer", t0 + 10.0), ("W-3", "w1", t0 - 5000.0), ("W-4", "w1", t0 + 2000.0)] {
                c.execute("INSERT INTO issues (id, title, status, session, creator, created, updated) VALUES (?1, ?1, 'todo', ?2, ?2, ?3, ?3)",
                    rusqlite::params![id, who, at as i64])?;
            }
            c.execute("INSERT INTO schedules (id, title, session, command, created, updated, created_by, schedule_expr, kind, enabled) \
                VALUES ('SCHED-9', 'nightly', 'w1', 'x', ?1, ?1, 'worker:w1', 'daily at 3am', 'shell', 1)", [(t0 + 20.0) as i64])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        let q: std::collections::HashMap<String, String> = [("session".to_string(), "w1".to_string()), ("ts".to_string(), t0.to_string())].into();
        let resp = task_links(State(state), Query(q)).await;
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let ids: Vec<&str> = v["outcome"]["cards"].as_array().unwrap().iter().filter_map(|c| c["id"].as_str()).collect();
        assert_eq!(ids, vec!["W-1"], "only this worker's cards made during the task: {v}");
        assert_eq!(v["outcome"]["schedules"][0]["id"], "SCHED-9");
        assert_eq!(v["outcome"]["schedules"][0]["when"], "daily at 3am");
        assert_eq!(v["outcome"]["reply"]["measured"], false);
        assert!(v["outcome"]["reply"]["why_unmeasured"].as_str().unwrap().contains("no turn"), "{v}");
    }

    /// AF-1060: the worker card's request line uses the same states as
    /// `amux requests`, including a repo the server never deploys.
    #[test]
    fn owner_requests_classify_like_amux_requests() {
        use std::collections::HashMap;
        let msgs = vec![
            (1, 10, "continue".to_string()),
            (2, 20, "make cmd k open the worker tab".to_string()),
            (3, 30, "fix the editor button when zoomed".to_string()),
            (4, 40, "hows the mac performing?".to_string()),
            (5, 50, "add a scheduler wakeup".to_string()),
        ];
        let landed: HashMap<i64, String> = [(2, "aaaaaaaaaaaa".to_string()), (3, "bbbbbbbbbbbb".to_string())].into();
        let closed: HashMap<i64, (String, Option<String>)> = [(4, ("answered in chat".to_string(), None))].into();
        let rows = classify_requests(msgs.clone(), &landed, &closed, &|sha| Some(sha.starts_with('a')), &HashMap::new());
        let got: Vec<(i64, &str)> = rows.iter().map(|r| (r.id, r.status)).collect();
        assert_eq!(got, vec![(2, "live"), (3, "on-main"), (4, "closed"), (5, "open")], "the ack is dropped: {rows:?}");
        assert_eq!(rows[0].evidence, "aaaaaaaaa");
        assert_eq!(rows[2].evidence, "answered in chat");
        // A repo this server does not deploy: a landed commit is on main, never "not live".
        let other = classify_requests(msgs, &landed, &closed, &|_| None, &HashMap::new());
        assert_eq!(other.iter().filter(|r| r.status == "on-main").count(), 2);
        assert!(other.iter().all(|r| r.status != "live"));
        // Closed WITH a sha (land review F1): the caller keeps the sha only when it
        // is on origin/main. Kept, the request is on main; dropped, it is closed.
        let msgs2 = vec![(6, 60, "answer this in chat please".to_string())];
        let kept: HashMap<i64, (String, Option<String>)> = [(6, ("landed".to_string(), Some("cccccccccccc".to_string())))].into();
        assert_eq!(classify_requests(msgs2.clone(), &HashMap::new(), &kept, &|_| Some(false), &HashMap::new())[0].status, "on-main");
        let dropped: HashMap<i64, (String, Option<String>)> = [(6, ("answered in chat".to_string(), None))].into();
        assert_eq!(classify_requests(msgs2, &HashMap::new(), &dropped, &|_| Some(false), &HashMap::new())[0].status, "closed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cold_cache_answers_computing_at_once_and_the_next_ask_gets_the_answer() {
        // AF-1083: after a restart every card asked at once and each computed
        // inline, 34-74 s per request. The first ask now answers at once.
        use axum::extract::{Query, State};
        let state = crate::api::standing_approvals::tests::test_state();
        let q = || Query(std::collections::HashMap::from([("session".to_string(), format!("af1083-{}", std::process::id()))]));
        let body = |r: Response| async move {
            serde_json::from_slice::<Value>(&axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap()
        };
        let t0 = std::time::Instant::now();
        let first = body(owner_requests(State(state.clone()), q()).await).await;
        assert!(t0.elapsed() < std::time::Duration::from_secs(2), "the first ask waited {:?}", t0.elapsed());
        assert_eq!((first["measured"].as_bool(), first["computing"].as_bool()), (Some(false), Some(true)), "{first}");
        let mut got = Value::Null;
        for _ in 0..100 {
            got = body(owner_requests(State(state.clone()), q()).await).await;
            if got["measured"].as_bool() == Some(true) { break; }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(got["measured"].as_bool(), Some(true), "the background compute never landed: {got}");
    }

    #[test]
    fn an_expired_answer_is_served_and_refreshed_and_a_missing_one_is_computed_behind_the_reply() {
        use std::time::Duration;
        assert_eq!(cached_answer(Some(Duration::from_secs(299))), CachedAnswer::Fresh, "a minute-old count is served, not recomputed");
        assert_eq!(cached_answer(Some(Duration::from_secs(300))), CachedAnswer::Stale);
        assert_eq!(cached_answer(Some(Duration::from_secs(3600))), CachedAnswer::Stale);
        assert_eq!(cached_answer(None), CachedAnswer::Missing);
    }

    #[test]
    fn concurrent_callers_share_one_git_read_and_a_failed_read_is_not_kept() {
        // AF-1081: ~40 cards asked at once, each running its own git log.
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let key = format!("test|{}", std::process::id());
        let handles: Vec<_> = (0..8).map(|_| {
            let (reads, key) = (reads.clone(), key.clone());
            std::thread::spawn(move || shared_git_stdout(key, || {
                reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(100));
                Some("abc".to_string())
            }))
        }).collect();
        for h in handles {
            assert_eq!(h.join().unwrap().as_deref().map(String::as_str), Some("abc"));
        }
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1, "eight concurrent callers, one read");
        let failing = format!("test-fail|{}", std::process::id());
        assert!(shared_git_stdout(failing.clone(), || None).is_none());
        assert_eq!(shared_git_stdout(failing, || Some("ok".into())).as_deref().map(String::as_str), Some("ok"), "a failed read is retried");
    }

    #[test]
    fn one_scan_sliced_per_window_matches_a_query_per_window() {
        // AF-1081: the handler now scans the turn events once and slices them.
        // Overlapping day-long windows, an event 3 s before a question (inside
        // the 5 s lead) and one exactly at `until` (outside) must all agree
        // with filtering the events window by window, as the old query did.
        let ev = |ts: f64, e: &str, sid: &str| (ts, e.to_string(), sid.to_string());
        let events = vec![
            ev(97.0, "UserPromptSubmit", "a"), ev(150.0, "Stop", "a"),
            ev(200.0, "UserPromptSubmit", "b"), ev(300.0, "Stop", "b"),
            ev(400.0, "UserPromptSubmit", "c"), ev(500.0, "Stop", "c"),
        ];
        let windows = vec![(1, 100.0, 180.0, 180.0), (2, 210.0, 400.0, 300.0), (3, 205.0, 1000.0, 1000.0), (4, 402.0, 900.0, 900.0)];
        let naive: Vec<_> = windows.iter().filter_map(|&(id, at, next, until)| {
            let w: Vec<_> = events.iter().filter(|e| e.0 >= at - 5.0 && e.0 < until).cloned().collect();
            own_turn_stop(&w, at, next).map(|(b, s, sid)| (id, b, s, sid))
        }).collect();
        assert_eq!(stops_in_windows(&events, &windows), naive);
        assert!(naive.iter().any(|r| r.0 == 1), "the prompt 3 s before the question still counts");
        assert!(!naive.iter().any(|r| r.0 == 2), "a Stop exactly at until is outside the window");
    }

    /// AF-1059: a question answered in its own turn reads answered with the
    /// reply; an ask, or anything landed or closed, is untouched.
    #[test]
    fn a_question_answered_in_its_own_turn_reads_answered() {
        use std::collections::HashMap;
        for q in ["hows mac perf", "how's the mac performing", "is it live?", "Does cmd k open the tab"] {
            assert!(is_question(q), "{q}");
        }
        for a in ["make sure u fix it", "try again", "push to remote", "scan the devices on my network",
                  "can you fix the editor button?", "could you add a scheduler wakeup", "should we push it?",
                  "please check the deploy?", "do the rename too"] {
            assert!(!is_question(a), "an ask is not a question: {a}");
        }
        let jsonl = [
            r#"{"type":"user","timestamp":"2026-10-25T13:08:00Z","message":{"content":"hows the mac peforming?"}}"#,
            r#"{"type":"assistant","timestamp":"2026-10-25T13:08:10Z","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-10-25T13:08:31Z","message":{"content":[{"type":"text","text":"Let me check."}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-10-25T13:09:00Z","message":{"content":[{"type":"text","text":"The Mac is\nhealthy right now."}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-10-25T14:00:00Z","message":{"content":[{"type":"text","text":"a later turn"}]}}"#,
        ].join("\n");
        let t = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp() as f64;
        assert_eq!(last_assistant_text(&jsonl, t("2026-10-25T13:08:00Z"), t("2026-10-25T13:09:05Z")).as_deref(), Some("The Mac is healthy right now."));
        assert_eq!(last_assistant_text(&jsonl, t("2026-10-25T15:00:00Z"), t("2026-10-25T16:00:00Z")), None, "nothing said in the window");
        let msgs = vec![(7, 70, "hows the mac peforming?".to_string()), (8, 80, "make sure u fix it".to_string())];
        let answered: HashMap<i64, String> = [(7, "replied: The Mac is healthy".to_string())].into();
        let rows = classify_requests(msgs, &HashMap::new(), &HashMap::new(), &|_| None, &answered);
        assert_eq!((rows[0].status, rows[0].evidence.as_str()), ("answered", "replied: The Mac is healthy"));
        assert_eq!(rows[1].status, "open", "an ask with no commit stays open");
        // The window ends at the owner's NEXT message, an ack included: a turn
        // that message joined cannot be credited to the question.
        let ms = vec![
            (21, 200_000, "is it live?".to_string()),
            (20, 100_000, "hows mac perf".to_string()),
            (22, 150_000, "continue".to_string()),
            (23, 300_000, "push to remote".to_string()),
            (24, 400_000, "does cmd k work?".to_string()),
        ];
        // The question's own turn (land review F1). The worker was mid-turn when
        // the question arrived at 100: that earlier turn stops at 120, and the
        // question is submitted at 121 and answered by the Stop at 140.
        let e = |ts: f64, ev: &str, sid: &str| (ts, ev.to_string(), sid.to_string());
        let busy = vec![e(120.0, "Stop", "old"), e(121.0, "UserPromptSubmit", "s"), e(140.0, "Stop", "s")];
        assert_eq!(own_turn_stop(&busy, 100.0, 150.0), Some((121.0, 140.0, "s".to_string())), "not the earlier turn's Stop at 120");
        assert_eq!(own_turn_stop(&busy, 100.0, 130.0), None, "the next message (130) joined the question's turn");
        assert_eq!(own_turn_stop(&[e(101.0, "UserPromptSubmit", "s")], 100.0, f64::INFINITY), None, "a turn that never stopped");
        assert_eq!(own_turn_stop(&[e(97.0, "UserPromptSubmit", "p"), e(99.0, "Stop", "p")], 100.0, 150.0), None,
            "a turn that began within the tolerance but ended before the question arrived");
        let w = question_windows(&ms, &|id| id == 21);
        assert_eq!(w, vec![(20, 100.0, 150.0), (24, 400.0, f64::INFINITY)], "settled 21 skipped, asks skipped: {w:?}");
    }

    /// AF-1081: the file reader streams and filters lines before parsing, and
    /// must answer exactly what the whole-text reader answers, including when
    /// a tool input carries its own earlier timestamp key.
    #[test]
    fn the_streamed_transcript_reader_agrees_with_the_whole_text_reader() {
        let t = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp() as f64;
        let line = |ty: &str, at: &str, content: &str| format!(
            r#"{{"type":"{ty}","message":{{"content":{content}}},"uuid":"u","timestamp":"{at}"}}"#);
        let jsonl = [
            line("user", "2026-10-25T13:08:00Z", r#"[{"type":"text","text":"is the assistant done?"}]"#),
            line("assistant", "2026-10-25T13:08:30Z", r#"[{"type":"tool_use","input":{"timestamp":"2026-10-25T09:00:00Z"}},{"type":"text","text":"Checked the job."}]"#),
            line("assistant", "2026-10-25T13:09:00Z", r#"[{"type":"text","text":"It finished at noon."}]"#),
            line("assistant", "2026-10-25T14:00:00Z", r#"[{"type":"text","text":"Later reply."}]"#),
        ].join("\n");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, &jsonl).unwrap();
        for (from, to) in [("2026-10-25T13:08:00Z", "2026-10-25T13:09:05Z"), ("2026-10-25T13:08:00Z", "2026-10-25T13:08:40Z"),
                           ("2026-10-25T15:00:00Z", "2026-10-25T16:00:00Z")] {
            assert_eq!(last_assistant_text_in_file(&path, t(from), t(to)).unwrap().0, last_assistant_text(&jsonl, t(from), t(to)), "{from}..{to}");
        }
        assert_eq!(last_assistant_text_in_file(&path, t("2026-10-25T13:08:00Z"), t("2026-10-25T13:08:40Z")).unwrap().0.as_deref(),
            Some("Checked the job."), "the tool input's earlier timestamp does not move the line out of its window");
    }

    fn touch(p: &std::path::Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "{}\n").unwrap();
    }

    #[test]
    fn between_full_walks_only_the_known_subagent_dirs_are_read() {
        let t = tempfile::tempdir().unwrap();
        let projects = t.path().join("projects");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        touch(&projects.join("p1/c1.jsonl"));
        touch(&projects.join("p1/c1/subagents/a.jsonl"));
        touch(&projects.join("p1/c2.jsonl")); // no subagents
        let mut known = None;
        let (found, n, full, _) = subagent_newest(&projects, now, &mut known, 600.0);
        assert!(full);
        assert_eq!(n, 2, "a full walk looks at every conversation");
        assert_eq!(found.len(), 1);
        // A conversation that starts its first subagent between full walks...
        touch(&projects.join("p2/c3.jsonl"));
        touch(&projects.join("p2/c3/subagents/b.jsonl"));
        let (found, n, full, read) = subagent_newest(&projects, now + 30.0, &mut known, 600.0);
        assert!(!full, "a pass inside the window walked everything again");
        assert_eq!(n, 1, "only the known subagent dir is considered");
        assert_eq!(read, 1, "the known hot dir is read");
        assert_eq!(found.len(), 1);
        // ...shows on the next full walk.
        let (found, n, full, _) = subagent_newest(&projects, now + 601.0, &mut known, 600.0);
        assert!(full);
        assert_eq!(n, 3);
        assert_eq!(found.len(), 2);
    }

    fn set_mtime(p: &std::path::Path, secs: f64) {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(secs);
        std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }

    #[test]
    fn between_full_walks_a_cold_dir_is_skipped_until_it_gains_a_file() {
        let t = tempfile::tempdir().unwrap();
        let projects = t.path().join("projects");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let cold = projects.join("p1/c1/subagents/old.jsonl");
        touch(&projects.join("p1/c1.jsonl"));
        touch(&cold);
        set_mtime(&cold, now - 2.0 * SUBAGENT_HOT_S);
        touch(&projects.join("p1/c2.jsonl"));
        touch(&projects.join("p1/c2/subagents/hot.jsonl"));
        let mut known = None;
        let (found, _, full, _) = subagent_newest(&projects, now, &mut known, 600.0);
        assert!(full);
        assert_eq!(found.len(), 1, "only the hot conversation is recent: {found:?}");
        let (found, n, full, read) = subagent_newest(&projects, now + 30.0, &mut known, 600.0);
        assert!(!full);
        assert_eq!(n, 2, "every known dir is considered, so n_considered stays the population");
        assert_eq!(read, 1, "the cold dir was re-read between full walks");
        assert_eq!(found.len(), 1);
        // A new subagent in the cold conversation moves the dir's mtime, so it is read at once.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        touch(&projects.join("p1/c1/subagents/new.jsonl"));
        let (found, _, _, read) = subagent_newest(&projects, now + 60.0, &mut known, 600.0);
        assert_eq!(read, 2, "a cold dir that gained a file was not re-read");
        assert_eq!(found.len(), 2, "the new subagent did not show: {found:?}");
    }
}

/// The set of sessions currently `active` — the board's `stale` flag reads
/// this (Python: `_session_prev_status[sess] == "active"`, py:15671-15697).
/// Shares `FleetSignals` with the session list: one derivation, two readers.
pub fn active_python_sessions(conn: &rusqlite::Connection) -> BTreeSet<String> {
    // NO REGISTERED LANE, NOTHING TO PROBE (AF-1027). The answer is built from
    // the sessions directory below, so with no `.env` there it is empty
    // whatever tmux and the process table say. Probing them anyway made
    // GET /api/board/derived wait on a fleet scan in a hermetic test home, and
    // route_table's probe timed out at 15 s under the land gate's load.
    let has_lane = std::fs::read_dir(amux_home().join("sessions"))
        .map(|d| d.flatten().any(|e| e.path().extension().and_then(|x| x.to_str()) == Some("env")))
        .unwrap_or(false);
    if !has_lane {
        return BTreeSet::new();
    }
    let mut signals = FleetSignals::load(conn);
    // The board must see the same evidence the session list sees, or a lane
    // reads active on one screen and idle on the other. Bounded: only lanes
    // that painted inside the contradiction window are probed.
    signals.capture_panes();
    active_set_from_signals(&signals)
}

/// The `active` set from signals that are already loaded AND have had their
/// panes captured. Split out of [`active_python_sessions`] so the status-history
/// job, which loads exactly these signals every tick anyway, can publish the set
/// for the board instead of every board read deriving it again (AMUX-5374).
pub fn active_set_from_signals(signals: &FleetSignals) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(entries) = std::fs::read_dir(amux_home().join("sessions")) else {
        return out;
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("env") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let running = signals.agent_running(&format!("amux-{name}"));
        if signals.derive_status(name, running) == "active" {
            out.insert(name.to_string());
        }
    }
    out
}

/// How long a board read may reuse the last active set. Longer than two
/// status-history ticks (20s), so a set that job publishes stays usable until
/// its next one lands; negligible against the 30-minute `stale` threshold.
const BOARD_ACTIVE_SET_TTL: std::time::Duration = std::time::Duration::from_secs(45);

type ActiveSetSlot = Option<(std::path::PathBuf, std::time::Instant, BTreeSet<String>)>;

fn active_set_cache() -> &'static std::sync::Mutex<ActiveSetSlot> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<ActiveSetSlot>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

/// The cached set, if it belongs to `home` and is still recent.
fn cached_active_set(slot: &ActiveSetSlot, home: &std::path::Path) -> Option<BTreeSet<String>> {
    let (h, at, set) = slot.as_ref()?;
    (h == home && at.elapsed() < BOARD_ACTIVE_SET_TTL).then(|| set.clone())
}

/// Store a freshly derived active set for the board to reuse. Called by the
/// status-history job after it loads and captures the fleet signals.
pub fn publish_active_set(set: BTreeSet<String>) {
    let mut slot = active_set_cache().lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some((amux_home(), std::time::Instant::now(), set));
}

/// [`active_python_sessions`] for the BOARD, reused while recent (AMUX-5374).
/// Normally served from the set the status-history job publishes every tick;
/// derived here only when nothing recent is cached (startup, or the job off).
///
/// The board needs this set only for the `stale` flag, which fires after 30
/// MINUTES without an update, so a set under a minute old changes no answer. But
/// deriving it runs the fleet probes: `tmux list-sessions`, pane captures, `ps`,
/// the transcript scan. Measured 2026-09-30 with the new `board_list_slow`
/// phase split on a 68-session machine: sessions_ms=1900 of a 2197ms board read
/// whose SQL took 165ms and whose rows took 129ms. The dashboard polls the board
/// constantly, so every poll paid for a fleet scan the status-history job had
/// already done.
///
/// Same derivation, same function; only the reuse is new, so the two views
/// still share one predicate. Keyed by home so parallel tests with their own
/// AMUX_HOME never read each other's set. The lock is held across the probe on
/// purpose: concurrent board reads wait for one scan instead of each running
/// their own.
pub fn active_python_sessions_recent(conn: &rusqlite::Connection) -> BTreeSet<String> {
    let home = amux_home();
    let mut slot = active_set_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(set) = cached_active_set(&slot, &home) {
        return set;
    }
    let set = active_python_sessions(conn);
    *slot = Some((home, std::time::Instant::now(), set.clone()));
    set
}

// ---- preview (AMUX-2588) -------------------------------------------------

/// Python's strip_ansi (amux-server.py:20225) — ported verbatim, OSC
/// hyperlink forms included: Claude panes emit `\x1b]8;` constantly, and a
/// simpler regex leaves fragments the intelligibility filter then rejects.
pub(crate) fn strip_ansi(s: &str) -> String {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            "\\x1b\\[[0-9;?]*[a-zA-Z]|\\x1b\\]8;[^\\x1b]*\\x1b\\\\|\\x1b\\][^\\x07]*\\x07|\\x1b\\][^\\x1b]*\\x1b\\\\|\\x1b[()][A-Z0-9]|\\x1b[\\x20-\\x2f]*[\\x40-\\x7e]",
        )
        .expect("strip_ansi regex")
    });
    re.replace_all(s, "").into_owned()
}

fn chars_truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// True when a line — already ANSI-stripped and trimmed — is TUI CHROME
/// rather than real content: a status-bar hint ("bypass permissions",
/// "plan mode"), a box-drawing/separator row, or too little alphanumeric
/// content to be a genuine line of text. Extracted from `preview_of`'s
/// "intelligible" pass (2026-08-30), when a Telegram screen relay (since
/// deleted) shared it: the bottom status bar and box-drawing dividers are
/// what leaked into that relay before this existed (found live,
/// `@frontstage status` producing "[38;5;231m...bypass permissions on..."
/// and walls of "─" instead of the model's actual reply).
pub(crate) fn is_chrome_line(cl: &str) -> bool {
    if cl.is_empty() {
        return true;
    }
    let lower = cl.to_lowercase();
    if cl.contains("⏵⏵") || lower.contains("bypass permissions") || lower.contains("plan mode")
    {
        return true;
    }
    // Claude Code's own "shared session" footer card: a fixed boilerplate
    // block CC prints under an OSC-8 hyperlink. The escape FRAMING gets
    // stripped upstream, but the URL and label text inside it are genuine
    // visible characters, not escape-sequence payload — ANSI stripping alone
    // cannot remove them (found live 2026-08-30, alongside the ANSI leak:
    // this card survived stripping and reached Telegram as a raw link plus
    // "Claude Code" / "A shared Claude Code session on claude.ai/code").
    if cl.contains("claude.ai/code/session_") || lower.contains("a shared claude code session") {
        return true;
    }
    // The card's own EXACT heading line. An exact match (not `contains`) on
    // purpose — prose that genuinely mentions "Claude Code" mid-sentence must
    // still survive; only the standalone title line, printed verbatim by
    // every instance of this card, is chrome.
    if cl == "Claude Code" {
        return true;
    }
    let n_chars = cl.chars().count();
    if n_chars <= 2 {
        return true;
    }
    let alnum = cl
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ')
        .count();
    if n_chars > 3 && (alnum as f64) / (n_chars as f64) < 0.3 {
        return true;
    }
    let distinct: BTreeSet<char> = cl.chars().filter(|c| *c != ' ').collect();
    distinct.len() <= 2
}

/// What is above an agent's input box. The box and what is under it (the account's
/// status line, key hints, the list of subagents) are on every screen and say
/// nothing of the work; they were up to three of a card's five lines.
fn above_composer<'a>(lines: &'a [&'a str]) -> &'a [&'a str] {
    let text = |l: &str| strip_ansi(l).trim().to_string();
    let from = lines.len().saturating_sub(16);
    let at = (from..lines.len()).rev().find(|&i| {
        let l = text(lines[i]);
        // Claude Code's box is under a rule. Codex's has none, and is near the end.
        (l.starts_with('\u{276f}') && i > 0 && text(lines[i - 1]).starts_with("\u{2500}\u{2500}\u{2500}"))
            || (l.starts_with('\u{203a}') && lines.len() - i <= 5)
    });
    &lines[..at.unwrap_or(lines.len())]
}

/// A line the CLI prints about itself: its spinner, its key hints, a bare timer.
fn is_cli_note(cl: &str) -> bool {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(concat!(
            r"^[^\w\s(] \p{Lu}[\p{L}-]+(\x{2026}|\.\.\.| for \d)",                    // a spinner, or "Cooked for 2m"
            r"|^\(?ctrl\+\w.*\)?$",                                                    // "(ctrl+b twice to run in background)"
            r"|^(\x{23bf}\s*)?(\x{2026}|\.\.\.)?\s*(\+\d+ lines\s*)?\([^()]*(ctrl\+|timeout|\d+s)[^()]*\)$", // "+109 lines (ctrl+o to expand)", "(45s)"
            r"|^(\x{23bf}\s*)?(Shell cwd was reset to |Running\x{2026}|Waiting\x{2026}|Referenced file |Skills restored )",
            r"|^(\x{23bf}\s*|\x{2514}\s*)?Tip: |^\x{2237} Compacted |Update installed .*restart",
            r"|esc to interrupt",
        )).expect("cli note regex")
    }).is_match(cl)
}

/// A card's preview: its last line of work (`preview`, up to 120 chars), and up to 5
/// lines of it (`preview_lines`, an ARRAY: the page calls `.map()` on it, AMUX-2588),
/// with how many there were. A screen with only the CLI's own notes shows those.
fn preview_of(raw: &str) -> (String, Vec<String>, usize) {
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    let clean = |l: &&str| strip_ansi(l).trim().to_string();
    let kept: Vec<String> = above_composer(&lines).iter().map(clean).filter(|cl| !is_chrome_line(cl)).collect();
    let work: Vec<&String> = kept.iter().filter(|cl| !is_cli_note(cl)).collect();
    let shown: Vec<String> = if work.is_empty() { kept.iter().collect() } else { work }
        .into_iter()
        .map(|l| strip_elapsed_suffix(&chars_truncate(l, 200)))
        .collect();
    let total = shown.len();
    let last5 = |v: Vec<String>| v[v.len().saturating_sub(5)..].to_vec();
    let preview_lines = if shown.is_empty() {
        last5(lines.iter().map(|l| strip_elapsed_suffix(&chars_truncate(&clean(l), 200))).filter(|l| !l.is_empty()).collect())
    } else {
        last5(shown)
    };
    let preview = preview_lines.last().filter(|l| l.chars().any(char::is_alphanumeric) && !l.contains('\u{23f5}'));
    // On a line of its own the terminal's bullet or branch mark means nothing.
    let preview = preview.map(|l| chars_truncate(l.trim_start_matches(['\u{23fa}', '\u{23bf}', '\u{2514}', '\u{2022}', ' ']), 120)).unwrap_or_default();
    (preview, preview_lines, total)
}

/// Drop a trailing elapsed-time counter — `3m 17s`, `47s`, `1h 2m 3s` —
/// separated from the line's text by a run of 2+ spaces (Claude Code's
/// column-padded subagent status lines). The counter ticks every repaint, so
/// with 40+ live lanes SOME preview churned on every poll and the sessions
/// ETag (AMUX-3504) could never 304: measured, 5 of 119 rows differed across
/// an idle 3s and every diff was this suffix. The counter is decoration in a
/// 5-line preview; the TEXT still churns when activity is real, which is the
/// correct invalidation. A line without the shape passes through untouched.
fn strip_elapsed_suffix(line: &str) -> String {
    let trimmed = line.trim_end();
    let Some(gap) = trimmed.rfind("  ") else {
        return trimmed.to_string();
    };
    let suffix = trimmed[gap..].trim_start();
    let is_elapsed = !suffix.is_empty()
        && suffix.split_whitespace().all(|tok| {
            // Char-based, not split_at: a byte index panics on a multi-byte
            // final char, and pane text is arbitrary UTF-8.
            let mut cs = tok.chars();
            let Some(unit) = cs.next_back() else {
                return false;
            };
            let num = cs.as_str();
            matches!(unit, 'h' | 'm' | 's')
                && !num.is_empty()
                && num.chars().all(|c| c.is_ascii_digit())
        });
    if is_elapsed {
        trimmed[..gap].trim_end().to_string()
    } else {
        trimmed.to_string()
    }
}

/// Saved-log tail for a STOPPED session (py:20218-20223): last 16KB of
/// ~/.amux/logs/<name>.log, last 30 lines.
fn stopped_session_raw(name: &str) -> String {
    let p = amux_home().join("logs").join(format!("{name}.log"));
    let Ok(mut f) = std::fs::File::open(&p) else {
        return String::new();
    };
    use std::io::{Read, Seek, SeekFrom};
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    if size > 16_384 {
        let _ = f.seek(SeekFrom::Start(size - 16_384));
    }
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(30);
    lines[start..].join("\n")
}

// ---- misc shared helpers -------------------------------------------------

use crate::config::amux_home;

/// ~/.amux/sessions/<name>.meta.json (py:_load_meta) — last_send,
/// last_started, task_summary live here.
///
/// Cached per build_array call via a process-global with a 2s TTL.
/// load_meta is called TWICE per session in build_array (once in
/// python_fleet_sessions, once in board linkage) — 226 filesystem reads
/// per request collapsed to ~113.
fn load_meta(name: &str) -> serde_json::Value {
    // Also keyed on the meta write generation: a list built right after a
    // write (a model change recorded, then the dashboard refetching within
    // 2 s) read the pre-write meta from this cache, so the card showed no
    // pending change (land gate, model-change.spec.ts).
    type MetaCache = (f64, u64, BTreeMap<String, serde_json::Value>);
    fn meta_cache() -> &'static std::sync::Mutex<MetaCache> {
        static CACHE: std::sync::OnceLock<std::sync::Mutex<MetaCache>> = std::sync::OnceLock::new();
        CACHE.get_or_init(|| std::sync::Mutex::new((0.0, 0, BTreeMap::new())))
    }
    let now = chrono::Utc::now().timestamp() as f64;
    let generation = crate::api::session_verbs::meta_generation();
    if let Ok(c) = meta_cache().lock() {
        if now - c.0 < 2.0 && c.1 == generation {
            if let Some(v) = c.2.get(name) {
                return v.clone();
            }
        }
    }
    let p = amux_home()
        .join("sessions")
        .join(format!("{name}.meta.json"));
    let val = std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(serde_json::Value::Null);
    if let Ok(mut c) = meta_cache().lock() {
        if now - c.0 >= 2.0 || c.1 != generation {
            c.2.clear();
            c.0 = now;
            c.1 = generation;
        }
        c.2.insert(name.to_string(), val.clone());
    }
    val
}

/// Whether a running model is the one asked for. The picker sends aliases
/// (`opus`, `sonnet`) while workers report full ids (`claude-opus-5-5`): a
/// bare alias matches a full id that has it as one dash-separated part. A full
/// id matches only itself, or itself plus a date suffix (`-20251001`) or a
/// context tag (`[1m]`): `gpt-4o` is not `gpt-4o-mini` (land review F1).
pub(crate) fn model_matches(active: &str, want: &str) -> bool {
    let norm = |s: &str| s.trim().to_ascii_lowercase().split('[').next().unwrap_or("").to_string();
    let (a, w) = (norm(active), norm(want));
    if a.is_empty() || w.is_empty() {
        return false;
    }
    if a == w {
        return true;
    }
    let dated = |long: &str, short: &str| {
        long.strip_prefix(short).and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|d| d.len() >= 6 && d.chars().all(|c| c.is_ascii_digit()))
    };
    if dated(&a, &w) || dated(&w, &a) {
        return true;
    }
    let alias = |x: &str| !x.contains('-') && !x.contains('/');
    (alias(&w) && a.split('-').any(|p| p == w)) || (alias(&a) && w.split('-').any(|p| p == a))
}

/// Whether a reported model can be one `provider` runs. Only a name that says
/// another vendor's is refused; an unknown one is kept.
fn model_may_run_on(model: &str, provider: &str) -> bool {
    let m = model.to_ascii_lowercase();
    // OpenAI's reasoning models are o1, o3, o4-mini...: no "gpt-" in front.
    let o_series = m.strip_prefix('o').is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()));
    let vendor = [("claude", "claude"), ("gpt-", "codex"), ("gemini", "gemini"), ("grok", "grok")]
        .iter().find(|(prefix, _)| m.starts_with(prefix)).map(|(_, p)| *p)
        .or(o_series.then_some("codex"));
    match (vendor, provider) {
        (None, _) | (_, "ollama" | "opencode") => true,
        (Some(v), "") => v == "claude",
        (Some(v), p) => v == p,
    }
}


/// True once per (worker, request): a sweep runs every poll, the log line once.
fn model_change_first_sight(name: &str, at: i64) -> bool {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<(String, i64)>>> = std::sync::OnceLock::new();
    SEEN.get_or_init(Default::default).lock().map(|mut s| s.insert((name.to_string(), at))).unwrap_or(false)
}

/// The model a worker is running now, decided as its card decides it: a current
/// self-report, unless a confirmed switch is newer; else that confirmed switch;
/// else the model its transcript names. With the source, for the log line.
/// The Chat tab answers on this (owner, 2026-12-19: "make sure amux chat uses
/// the workers' model"), so it cannot disagree with the model on the card.
pub(crate) fn running_model(
    conn: &rusqlite::Connection,
    name: &str,
    provider: &str,
) -> Option<(String, &'static str)> {
    let meta = serde_json::Value::Object(crate::api::session_verbs::load_meta(name));
    let confirmed = confirmed_active_model(&meta, provider);
    let confirmed_at = meta["active_model_confirmed_at"].as_i64().unwrap_or(0);
    let reports: serde_json::Value = conn
        .query_row("SELECT value FROM prefs WHERE key='session_reports'", [], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if let Some(rep) = reports.get(name) {
        let ts = rep["ts"].as_f64().unwrap_or(0.0);
        let started: f64 = conn
            .query_row(
                "SELECT MAX(ts) FROM session_events WHERE type='session.started' AND session=?1",
                rusqlite::params![name],
                |r| r.get::<_, Option<f64>>(0),
            )
            .ok()
            .flatten()
            .unwrap_or(0.0);
        let started = crate::api::native_status::launch_started_at(name, started);
        let current = report_applies(rep["state"].as_str().unwrap_or(""), ts, started, crate::config::now_f64());
        let older_than_switch = !confirmed.is_empty() && (ts as i64) < confirmed_at;
        if current && !older_than_switch {
            if let Some(m) = rep["model"].as_str().filter(|m| !m.is_empty() && model_may_run_on(m, provider)) {
                return Some((m.to_string(), "self-report"));
            }
        }
    }
    if !confirmed.is_empty() {
        return Some((confirmed, "confirmed-switch"));
    }
    crate::api::session_verbs::transcript_evidence(name)
        .0
        .filter(|m| model_may_run_on(m, provider))
        .map(|m| (m, "transcript"))
}

fn confirmed_active_model(meta: &serde_json::Value, provider: &str) -> String {
    let same_provider = meta["active_model_provider"].as_str() == Some(provider);
    let from_this_life = meta["active_model_confirmed_at"].as_i64().unwrap_or(0)
        >= meta["last_started"].as_i64().unwrap_or(0);
    if same_provider && from_this_life {
        meta["active_model_confirmed"]
            .as_str()
            .unwrap_or("")
            .to_string()
    } else {
        String::new()
    }
}

/// The task label for a worker, in precedence order: a fresh board card, a
/// fresh generated summary, a stale board card, then the role description.
///
/// The owner's last message is deliberately NOT a source here (owner,
/// 2026-10-17: "tasks should be the worker (like claude) task names, thats it,
/// not messages" / "make sure the task name is Claude Code/LLM generated tasks
/// NOT messages"). Claude Code's own ai-title (resolved by `claude_ai_title`
/// and applied by the caller after this) is the real headline when present;
/// this function only picks the honest fallback when it is absent. An earlier
/// build ranked the owner's latest message above a stale card and the role
/// (AMUX, 2026-09-25), which is exactly what put his last message on the card.
fn resolve_task_name(
    board_title: Option<&str>,
    board_fresh: bool,
    summary: &str,
    summary_fresh: bool,
    desc: &str,
) -> (String, &'static str) {
    if board_fresh {
        (board_title.unwrap_or_default().to_string(), "board")
    } else if summary_fresh {
        (summary.to_string(), "summary")
    } else if let Some(t) = board_title {
        (t.to_string(), "board")
    } else {
        (desc.to_string(), "desc")
    }
}

/// Claude Code names a conversation itself: it writes `{"type":"ai-title",
/// "aiTitle":...}` records into the transcript and rewrites them as the work
/// moves, even for a worker amux launched with a custom title (measured
/// 2026-10-14: mixpeek-funnel held 1175, latest "Done cards awaiting
/// verification"). This title, when present, is the task headline.
pub(crate) fn latest_ai_title(records: &[Value]) -> Option<String> {
    records.iter().rev()
        .find(|r| r["type"] == "ai-title")
        .and_then(|r| r["aiTitle"].as_str())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

/// The latest title in a transcript written within the last day. Cached per
/// file and re-read at most once a minute, so a sessions poll stays cheap.
pub(crate) fn ai_title_from_file(path: &std::path::Path) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant, SystemTime};
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    if SystemTime::now().duration_since(modified).map(|d| d > Duration::from_secs(86_400)).unwrap_or(false) {
        return None;
    }
    type TitleCache = HashMap<std::path::PathBuf, (SystemTime, Instant, Option<String>)>;
    static CACHE: OnceLock<Mutex<TitleCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some((m, at, t)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(path) {
        if *m == modified || at.elapsed() < Duration::from_secs(60) {
            return t.clone();
        }
    }
    let title = latest_ai_title(&super::session_verbs::iter_jsonl_tail(path, 524_288));
    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(path.to_path_buf(), (modified, Instant::now(), title.clone()));
    title
}

/// Claude Code's own title for `name`'s current conversation, if it has one.
fn claude_ai_title(name: &str, report: Option<&Value>) -> Option<String> {
    let report = report?;
    // A Codex lane's session id names a Codex thread, which has no Claude
    // transcript; looking for one walked every Claude project directory
    // (34 of 49 missing transcripts on 2026-12-08).
    if report.get("provider").and_then(Value::as_str).is_some_and(|p| p != "claude") {
        return None;
    }
    let sid = report.get("session_id")?.as_str().filter(|s| !s.is_empty())?;
    let path = super::session_verbs::lifecycle_transcript_path(name, sid)?;
    ai_title_from_file(&path)
}

fn task_title_is_generated(source: Option<&str>) -> bool {
    source == Some("generated")
}

/// Reconcile the runtime verdict with the board attribution exposed by the
/// sessions API.
///
/// `active` is a stronger claim than "the pane exists": it says the model is
/// working on either one exact, still-owned `doing` card or on an explicitly
/// cardless informational/control turn. A missing or stale card reference must
/// not retain the ordinary WORKING status, because every dashboard consumer
/// would otherwise present runtime activity and board ownership as two
/// contradictory truths.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeBoardTruth {
    status: String,
    card_id: String,
    card_live: bool,
    verdict: &'static str,
    measured: bool,
    n_considered: usize,
    violation: bool,
}

/// A causal marker emitted by direct delivery or runtime task ownership.
///
/// Markers are retained as a timeline: a later control/cardless turn cannot
/// erase an earlier claim while that card still exists as this lane's Doing
/// work. The board row is the release signal, so no second, lossy ownership
/// state is needed here.
type TaskMarker = (f64, Option<String>, bool, String);

/// A cardless event must carry the semantic classification which licensed it.
/// Transport intent (`[no-board]`) is not such a classification: a substantive
/// turn remains work even when its sender asked not to mint a duplicate card.
pub(crate) fn cardless_event_allowed(data: &serde_json::Value) -> bool {
    matches!(
        data["reason"].as_str(),
        Some("informational-query") | Some("control-prompt") | Some("peer-coordination")
    )
}

struct RuntimeMarkerSelection<'a> {
    marker: Option<&'a TaskMarker>,
    conflicting_live_claims: bool,
    newer_cardless_suppressed: bool,
}

/// The surviving exact `task.claimed` identities behind runtime reconciliation.
///
/// Kept as a small shared primitive because recovery dispatch must make the
/// same ownership decision the sessions API publishes: one exact live claim is
/// actionable even beside unrelated Doing rows; two distinct ones are an
/// explicit ambiguity, never a newest-row guess.
pub(crate) fn surviving_claimed_card_ids(
    markers: &[TaskMarker],
    session: &str,
    doing_by_id: &BTreeMap<String, (String, String, i64)>,
) -> BTreeSet<String> {
    markers
        .iter()
        .filter_map(|marker| {
            let card = marker.1.as_deref()?;
            doing_by_id
                .get(card)
                .filter(|(owner, _, _)| owner == session)
                .map(|_| card.to_string())
        })
        .collect()
}

/// Select the causal marker which describes this runtime now.
///
/// A still-live claimed card is sticky across later informational/control
/// prompts. If two distinct claimed cards are live, naming either would be a
/// guess, so retain the newest only as diagnostic evidence and publish the
/// conflict to reconciliation instead.
fn select_runtime_marker<'a>(
    markers: &'a [TaskMarker],
    started_at: f64,
    session: &str,
    doing_by_id: &BTreeMap<String, (String, String, i64)>,
) -> RuntimeMarkerSelection<'a> {
    let live_claims: Vec<&TaskMarker> = markers
        .iter()
        .filter(|marker| {
            // A Doing row is the durable release boundary. A process/runtime
            // restart must not make an earlier claimed card stale while the
            // board still says this lane owns it.
            marker.1.as_deref().is_some_and(|card| {
                doing_by_id
                    .get(card)
                    .is_some_and(|(owner, _, _)| owner == session)
            })
        })
        .collect();
    let distinct_live_claims = surviving_claimed_card_ids(markers, session, doing_by_id);
    if let Some(marker) = live_claims
        .into_iter()
        .max_by(|left, right| left.0.total_cmp(&right.0))
    {
        return RuntimeMarkerSelection {
            marker: Some(marker),
            conflicting_live_claims: distinct_live_claims.len() > 1,
            newer_cardless_suppressed: markers
                .iter()
                .any(|other| other.0 >= started_at && other.2 && other.0 > marker.0),
        };
    }
    RuntimeMarkerSelection {
        marker: markers
            .iter()
            .filter(|marker| marker.0 >= started_at)
            .max_by(|left, right| left.0.total_cmp(&right.0)),
        conflicting_live_claims: false,
        newer_cardless_suppressed: false,
    }
}

fn reconcile_runtime_board(
    running: bool,
    runtime_status: &str,
    claimed_card: Option<&str>,
    claimed_card_valid: bool,
    conflicting_live_claims: bool,
    cardless_allowed: bool,
    doing_count: usize,
) -> RuntimeBoardTruth {
    let claimed = claimed_card.unwrap_or_default().trim();
    if !running {
        return RuntimeBoardTruth {
            status: String::new(),
            card_id: String::new(),
            card_live: false,
            verdict: "not-running",
            measured: true,
            n_considered: doing_count,
            violation: false,
        };
    }
    if runtime_status != "active" {
        return RuntimeBoardTruth {
            status: runtime_status.to_string(),
            card_id: if claimed_card_valid {
                claimed.to_string()
            } else {
                String::new()
            },
            card_live: false,
            verdict: "runtime-not-active",
            measured: true,
            n_considered: doing_count,
            violation: false,
        };
    }
    // One exact live causal marker is stronger evidence than an aggregate
    // count: other Doing rows can be stale, subagent-owned, or unrelated.
    // Only distinct surviving claimed identities make the runtime ambiguous.
    if !claimed.is_empty() && claimed_card_valid && !conflicting_live_claims {
        return RuntimeBoardTruth {
            status: "active".into(),
            card_id: claimed.to_string(),
            card_live: true,
            verdict: "linked",
            measured: true,
            n_considered: doing_count,
            violation: false,
        };
    }
    // Several claimed cards still Doing: the newest claim is the latest thing
    // this runtime did, so it names the live card. Before 2026-10-04 this was
    // a violation ("unattributed") for as long as any older claim stayed open,
    // which for an orchestrator holding standing ops cards was permanent: both
    // mixpeek-override and amux-helper read unattributed all day while working.
    // The older claims are still visible on the board; the verdict says so.
    if !claimed.is_empty() && claimed_card_valid && conflicting_live_claims {
        return RuntimeBoardTruth {
            status: "active".into(),
            card_id: claimed.to_string(),
            card_live: true,
            verdict: "linked-newest-of-several",
            measured: true,
            n_considered: doing_count,
            violation: false,
        };
    }
    if claimed.is_empty() && cardless_allowed && !conflicting_live_claims {
        return RuntimeBoardTruth {
            status: "active".into(),
            card_id: String::new(),
            card_live: false,
            verdict: "cardless-allowed",
            measured: true,
            n_considered: doing_count,
            violation: false,
        };
    }
    RuntimeBoardTruth {
        // Preserve the physical activity as a distinct state for diagnostics,
        // but do not publish the ordinary WORKING value without its board
        // operand. The build-array integration logs this violation.
        status: "unattributed".into(),
        card_id: String::new(),
        card_live: false,
        verdict: if conflicting_live_claims {
            "active-conflicting-claims"
        } else if claimed.is_empty() {
            "active-without-card"
        } else if claimed_card_valid {
            "active-multiple-doing"
        } else {
            "active-card-invalid"
        },
        measured: true,
        n_considered: doing_count,
        violation: true,
    }
}

/// How recent a lane's own verification write must be to explain its activity.
const VERIFYING_WINDOW_S: f64 = 7200.0;

/// A lane verifying its OWN finished card is working on that card (amux-helper,
/// 2026-10-04). Under self-verification (The owner 21:01 ET, item 2) a lane moves
/// its card out of Doing and spends the next hour on evidence and the
/// done -> verified move, and every claim emit fires only on Doing, so six gs12
/// lanes read `unattributed` (active-card-invalid) while doing exactly what they
/// were told. The causal fact is the lane's own latest successful write (status,
/// desc_append, evidence) to its own card that is now done or verified, newer
/// than its last claim and inside VERIFYING_WINDOW_S. A lane that parked its card to backlog
/// and wrote nothing since stays a violation.
fn apply_verifying(
    truth: RuntimeBoardTruth,
    verifying: Option<&(String, f64)>,
    last_claim_ts: Option<f64>,
    now: f64,
) -> RuntimeBoardTruth {
    if !truth.violation || !matches!(truth.verdict, "active-card-invalid" | "active-without-card") {
        return truth;
    }
    let Some((card, ts)) = verifying else {
        return truth;
    };
    if now - ts > VERIFYING_WINDOW_S || last_claim_ts.is_some_and(|claim| claim > *ts) {
        return truth;
    }
    RuntimeBoardTruth {
        status: "active".into(),
        card_id: card.clone(),
        card_live: true,
        verdict: "linked-verifying",
        violation: false,
        ..truth
    }
}

fn announce_runtime_board_truth(
    session: &str,
    runtime_status: &str,
    observed_card: &str,
    truth: &RuntimeBoardTruth,
) {
    // session -> (violation began, last warned). The WARN repeats hourly while
    // a violation lasts. Logged once, a violation that never healed left one
    // old line and then silence: mixpeek-override and amux-helper read
    // `unattributed` all day on 2026-10-04 and the harness check that exists
    // to catch a wrong status reported "harness healthy".
    static ACTIVE_VIOLATIONS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, (f64, f64)>>,
    > = std::sync::OnceLock::new();
    const REPEAT_S: f64 = 3600.0;
    let active = ACTIVE_VIOLATIONS.get_or_init(|| std::sync::Mutex::new(Default::default()));
    let Ok(mut active) = active.lock() else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    if truth.violation {
        let entry = active.entry(session.to_string()).or_insert((now, 0.0));
        if now - entry.1 >= REPEAT_S {
            entry.1 = now;
            tracing::warn!(
                target: "amux::sessions",
                %session,
                runtime_status,
                observed_card,
                verdict = truth.verdict,
                violation_age_s = (now - entry.0) as i64,
                measured = truth.measured,
                n_considered = truth.n_considered,
                "runtime/board truth violation: WORKING withheld until one exact live card is attributable"
            );
        }
    } else if let Some((began, _)) = active.remove(session) {
        tracing::info!(
            target: "amux::sessions",
            %session,
            verdict = truth.verdict,
            violation_age_s = (now - began) as i64,
            measured = truth.measured,
            n_considered = truth.n_considered,
            "runtime/board truth healed"
        );
    }
}

/// A cardless marker is a turn classification, not an implicit release. Log
/// the precedence once per active lane so a fleet sweep can find this causal
/// edge without turning normal polling into log noise.
fn announce_sticky_runtime_claim(session: &str, observed_card: &str, suppressed: bool) {
    static STICKY_CLAIMS: std::sync::OnceLock<std::sync::Mutex<BTreeSet<String>>> =
        std::sync::OnceLock::new();
    let active = STICKY_CLAIMS.get_or_init(|| std::sync::Mutex::new(BTreeSet::new()));
    let Ok(mut active) = active.lock() else {
        return;
    };
    if suppressed {
        if active.insert(session.to_string()) {
            tracing::info!(
                target: "amux::sessions",
                %session,
                observed_card,
                "runtime/board sticky claim preserved across a later cardless control marker"
            );
        }
    } else {
        active.remove(session);
    }
}

/// The legacy array as a JSON string, shared by the GET handler and the
/// SSE `sessions` pushes (one serializer, two transports).
///
/// Cached with a short TTL: the real work (tmux subprocesses, filesystem
/// reads, git calls) costs ~80-950ms and runs ~1/s from dashboard polling.
/// A 2s-stale response is invisible to a human and halves the subprocess
/// load.
pub fn legacy_sessions_array(store: &crate::db::SharedStore) -> anyhow::Result<String> {
    let json = legacy_sessions_array_built(store)?;
    Ok(apply_status_reports(apply_config_overlays(json)))
}

// A STATUS REPORT SHOWS AT ONCE, NOT AFTER THE NEXT FLEET BUILD (owner,
// 2026-11-01: "make the status of workers more accurate and timely"). A hook
// report pushes SSE immediately, but readers got the last snapshot, which is
// rebuilt only once a build's own length has passed (median 8 s measured, so a
// flip took 6-12 s to appear). Reports newer than the snapshot's build start
// are laid over it the way config writes are; the next build retires them.
// native_status::apply and report_post feed it.
fn status_reports() -> &'static std::sync::Mutex<std::collections::HashMap<String, (f64, String)>> {
    static R: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, (f64, String)>>> = std::sync::OnceLock::new();
    R.get_or_init(Default::default)
}

/// Record a report the writer just stored, for readers of the last snapshot.
pub fn note_status_report(name: &str, state: &str, ts: f64) {
    if let Ok(mut r) = status_reports().lock() {
        r.insert(name.to_string(), (ts, state.to_string()));
    }
}

#[cfg(test)]
pub(crate) fn pending_status_report(name: &str) -> Option<String> {
    status_reports().lock().ok()?.get(name).map(|(_, state)| state.clone())
}

// A PROVIDER THAT SAYS IT STARTED IS RUNNING, WHATEVER THE LAST SNAPSHOT SAW
// (2026-12-24). amux-research's SessionStart was applied at 15:11:19, but the
// snapshot readers got had sampled tmux at 15:11:01, before the CLI was up,
// and the next one published at 15:14:33 (builds of 54 s and 109 s at load
// 154). For those three minutes the worker read running=false with the start
// failure of a launch that had already been superseded, and every status
// report was ignored because `lay_status_report` leaves a stopped row alone.
// A SessionStart only fires from a live provider, so one newer than the
// snapshot's build start marks the row running; a SessionEnd withdraws it, and
// the next build retires it either way.
fn provider_starts() -> &'static std::sync::Mutex<std::collections::HashMap<String, f64>> {
    static S: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, f64>>> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

/// Record a provider lifecycle edge the native status hook just applied.
pub fn note_provider_lifecycle(name: &str, event: &str, ts: f64) {
    let Ok(mut s) = provider_starts().lock() else { return };
    match event {
        "SessionStart" => {
            s.insert(name.to_string(), ts);
        }
        "SessionEnd" => {
            s.remove(name);
        }
        _ => {}
    }
}

/// A row the snapshot read as stopped, whose provider has since reported
/// SessionStart. Returns whether it changed.
fn lay_provider_start(row: &mut Value, ts: f64) -> bool {
    if row["running"] == true {
        return false;
    }
    let name = row["name"].as_str().unwrap_or("").to_string();
    let had_failure = !row["start_failure"].is_null();
    row["running"] = json!(true);
    row["start_failure"] = Value::Null;
    row["idle_stopped_at"] = json!(0);
    row["idle_stop_reason"] = Value::Null;
    row["status"] = json!("idle");
    row["agent_state"] = json!("idle");
    row["status_authority"] = json!("authoritative");
    if row["status_evidence"]["projection"].is_object() {
        row["status_evidence"]["projection"]["process_state"] = json!("running");
    }
    // Once per start, not once per read: this runs on every list read.
    static SAID: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, u64>>> = std::sync::OnceLock::new();
    let first = SAID
        .get_or_init(Default::default)
        .lock()
        .map(|mut m| m.insert(name.clone(), ts.to_bits()) != Some(ts.to_bits()))
        .unwrap_or(false);
    if first {
        let verdict = if had_failure { "start_failure_cleared_by_session_start" } else { "sessions_running_from_session_start" };
        tracing::info!(target: "amux::sessions", session = %name, session_start_at = ts, had_failure,
            measured = true, n_considered = 1, verdict,
            "a SessionStart newer than the served snapshot marked a worker it read as stopped running");
    }
    true
}

#[cfg(test)]
pub(crate) fn pending_provider_start(name: &str) -> Option<f64> {
    provider_starts().lock().ok()?.get(name).copied()
}

fn apply_status_reports(json: String) -> String {
    let built_at = build_array_cache().lock().map(|c| c.stamp).unwrap_or(0.0);
    let pending: Vec<(String, (f64, String))> = {
        let Ok(mut r) = status_reports().lock() else { return json };
        r.retain(|_, (ts, _)| *ts >= built_at);
        r.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    };
    let starts: Vec<(String, f64)> = {
        let Ok(mut s) = provider_starts().lock() else { return json };
        s.retain(|_, ts| *ts >= built_at);
        s.iter().map(|(k, v)| (k.clone(), *v)).collect()
    };
    if pending.is_empty() && starts.is_empty() {
        return json;
    }
    let Ok(mut rows) = serde_json::from_str::<Vec<Value>>(&json) else { return json };
    let mut flipped = 0usize;
    for row in rows.iter_mut() {
        let name = row["name"].as_str().unwrap_or("").to_string();
        if let Some((_, ts)) = starts.iter().find(|(n, _)| *n == name) {
            flipped += lay_provider_start(row, *ts) as usize;
        }
        if let Some((_, (ts, state))) = pending.iter().find(|(n, _)| *n == name) {
            flipped += lay_status_report(row, state, *ts) as usize;
        }
    }
    tracing::debug!(target: "amux::sessions", flipped, pending = pending.len(), measured = true,
        n_considered = rows.len(), verdict = "sessions_status_report_applied",
        "status reports were laid over a session list built before them");
    serde_json::to_string(&rows).unwrap_or(json)
}

/// One report over one row. Returns whether the status moved. Only turn edges
/// move: a rate limit, an API error or a stopped worker stay what the build
/// decided, and a turn that ended with its own job or subagents still running
/// stays active.
fn lay_status_report(row: &mut Value, state: &str, ts: f64) -> bool {
    if row["running"] != true {
        return false;
    }
    if row["self_report"].is_object() {
        row["self_report"]["state"] = json!(state);
        row["self_report"]["ts"] = json!(ts as i64);
    }
    if row["last_progress_at"].as_f64().unwrap_or(0.0) < ts {
        row["last_progress_at"] = json!(ts);
    }
    let busy = row["agents_working"].as_i64().unwrap_or(0) > 0
        || row["background_jobs"].as_array().is_some_and(|j| j.iter().any(|b| b["waiting"] != true));
    let current = row["status"].as_str().unwrap_or("");
    let (status, turn, activity) = match (state, current) {
        ("active", "idle" | "waiting" | "blocked") => ("active", "running", "working"),
        ("idle", "active") if !busy => ("idle", "completed", "none"),
        ("waiting", "active" | "idle") => ("waiting", "waiting", "waiting_for_input"),
        ("blocked", "active" | "idle") => ("blocked", "waiting", "waiting_for_approval"),
        _ => return false,
    };
    row["status"] = json!(status);
    row["agent_state"] = json!(status);
    row["turn_state"] = json!(turn);
    row["activity"] = json!(activity);
    row["status_authority"] = json!("authoritative");
    if let Some(o) = row.as_object_mut() {
        o.remove("waiting_reason");
        o.remove("waiting_prompt");
    }
    true
}

// A CONFIG WRITE SHOWS AT ONCE, NOT AFTER THE NEXT FLEET BUILD (owner,
// 2026-10-20: removing a worker's group "did not update"). The PATCH stored
// the new groups, but a full list build takes 11 to 16 s on the live fleet
// (sessions_build_exceeds_ttl build_ms=11046..15621) and callers are served the
// previous snapshot meanwhile, so the dashboard's next poll put the removed
// group back on screen for ~15 s. The write records the fields it changed for
// that worker; every snapshot whose build STARTED before the write carries
// them over the stale values, and the first snapshot built after the write
// retires them.
type ConfigOverlays = std::collections::HashMap<String, (f64, serde_json::Map<String, Value>)>;

fn config_overlays() -> &'static std::sync::Mutex<ConfigOverlays> {
    static O: std::sync::OnceLock<std::sync::Mutex<ConfigOverlays>> = std::sync::OnceLock::new();
    O.get_or_init(Default::default)
}

/// Record fields a config write changed for one worker (e.g. `tags`).
pub fn overlay_session_fields(name: &str, fields: serde_json::Map<String, Value>) {
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    if let Ok(mut o) = config_overlays().lock() {
        let e = o.entry(name.to_string()).or_insert((now, serde_json::Map::new()));
        e.0 = now;
        e.1.extend(fields);
    }
}

/// A worker's model, effort or provider was set: lay what is stored now over the
/// list being served. Read back, not taken from the request, so a change that was
/// refused or only recorded for later shows as that.
pub fn overlay_model(name: &str) {
    let env = crate::config::parse_env_file(&amux_home().join("sessions").join(format!("{name}.env")));
    if env.is_empty() { return }
    overlay_session_fields(name, model_fields(&env, &load_meta(name)));
}

fn model_fields(env: &std::collections::BTreeMap<String, String>, meta: &Value) -> serde_json::Map<String, Value> {
    let get = |k: &str| env.get(k).cloned().unwrap_or_default();
    let provider = env.get("CC_PROVIDER").cloned().unwrap_or_else(|| "claude".into());
    let mut f = serde_json::Map::new();
    f.insert("flags".into(), json!(get("CC_FLAGS")));
    f.insert("model".into(), json!(get("CC_MODEL")));
    f.insert("model_change".into(), meta[crate::api::session_verbs::MODEL_CHANGE_KEY].clone());
    // Unconfirmed, the row keeps what it was seen running: that is still true.
    let running = confirmed_active_model(meta, &provider);
    if !running.is_empty() {
        f.insert("active_model".into(), json!(running));
        f.insert("model_source".into(), json!("confirmed-switch"));
        f.insert("model_confirmed_at".into(), meta["active_model_confirmed_at"].clone());
    }
    f.insert("provider".into(), json!(provider));
    f
}

/// A worker's message queue changed: lay the queue as it is now over the list
/// being served. Returns false when the queue could not be read, and then the
/// list is dropped instead, so a reader never sees the queue from before.
pub async fn overlay_steering_queue(store: &crate::db::SharedStore, name: &str) -> bool {
    // One at a time: two messages queued together must not publish the older
    // reading last and hide the newer message until the next build.
    static ORDER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _order = ORDER.lock().await;
    let lane = name.to_string();
    match store.read_async(move |conn| Ok(steering_with_transport(conn)?.remove(&lane).unwrap_or_default())).await {
        Ok(queue) => {
            let mut f = serde_json::Map::new();
            f.insert("steering".into(), json!(queue));
            overlay_session_fields(name, f);
            invalidate_sessions_runtime_cache();
            true
        }
        Err(error) => {
            tracing::warn!(target: "amux::sessions", session = name, %error, measured = false, n_considered = 0,
                verdict = "sessions_queue_overlay_unread",
                "the queue could not be read back; the worker list is rebuilt instead");
            invalidate_sessions_cache();
            false
        }
    }
}

/// Lay pending config writes over a snapshot built before them.
fn apply_config_overlays(json: String) -> String {
    let built_at = build_array_cache().lock().map(|c| c.stamp).unwrap_or(0.0);
    let pending: Vec<(String, serde_json::Map<String, Value>)> = {
        let Ok(mut o) = config_overlays().lock() else { return json };
        if o.is_empty() {
            return json;
        }
        let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        // Retired by a build that started after the write, or after 10 minutes
        // so an overlay can never outlive a write made some other way.
        o.retain(|_, (at, _)| built_at <= *at && now - *at < 600.0);
        o.iter().map(|(k, (_, f))| (k.clone(), f.clone())).collect()
    };
    if pending.is_empty() {
        return json;
    }
    overlay_rows(&json, &pending).unwrap_or(json)
}

fn overlay_rows(json: &str, pending: &[(String, serde_json::Map<String, Value>)]) -> Option<String> {
    let mut rows: Vec<Value> = serde_json::from_str(json).ok()?;
    let mut applied = 0usize;
    for row in rows.iter_mut() {
        let Some(name) = row.get("name").and_then(Value::as_str).map(str::to_string) else { continue };
        if let Some((_, fields)) = pending.iter().find(|(n, _)| *n == name) {
            if let Some(obj) = row.as_object_mut() {
                for (k, v) in fields {
                    obj.insert(k.clone(), v.clone());
                }
                applied += 1;
            }
        }
    }
    tracing::debug!(target: "amux::sessions", applied, pending = pending.len(), measured = true,
        n_considered = rows.len(), verdict = "sessions_config_overlay_applied",
        "a config write was laid over a session list built before it");
    serde_json::to_string(&rows).ok()
}

/// A build that raced a structural change is rebuilt once before the reader
/// is refused: the change has already happened, so the rebuild includes it.
/// Only a second race in a row answers 503. The dashboard got 198 of these
/// 503s in a day, each after a ~12 s build, almost all of them the first and
/// only race (GitHub #487).
fn legacy_sessions_array_built(store: &crate::db::SharedStore) -> anyhow::Result<String> {
    retry_once_on_race(|| legacy_sessions_array_built_once(store))
}

fn retry_once_on_race(mut build: impl FnMut() -> anyhow::Result<String>) -> anyhow::Result<String> {
    match build() {
        Err(e) if e.downcast_ref::<DiscoveryRaced>().is_some() => {
            let again = build();
            tracing::warn!(target: "amux::sessions", served = again.is_ok(), measured = true, n_considered = 2,
                verdict = "sessions_build_race_retried",
                "a session-list build raced a structural change; it was rebuilt once instead of refusing the reader");
            again
        }
        other => other,
    }
}

fn legacy_sessions_array_built_once(store: &crate::db::SharedStore) -> anyhow::Result<String> {
    let store_key = std::sync::Arc::downgrade(store);
    let ttl = env_secs("AMUX_SESSIONS_CACHE_TTL_S", 2.0);
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    let epoch_now = SESSIONS_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
    adopt_persisted_snapshot(&store_key, epoch_now, now);
    if let Ok(c) = build_array_cache().lock() {
        if snapshot_fresh(now, c.published, c.build_s, ttl)
            && c.store.ptr_eq(&store_key)
            && !c.json.is_empty()
            && c.epoch == epoch_now
        {
            // Substrate guard (AMUX-2960): a fresh-looking snapshot whose
            // worker SET no longer matches the registry on disk means an
            // env file was created/deleted by a path that never called
            // invalidate_sessions_cache(). Rebuild — and say so, because
            // this line firing is how the next missing call site announces
            // itself instead of shipping another flaky-stale list.
            //
            // UNMEASURED IS NOT A MATCH, and here that is the conservative
            // direction rather than the damaging one (AMUX-4838). This arm only
            // decides whether to reuse a cached list: an unreadable registry
            // means the guard cannot confirm the cached worker set is still
            // current, so it rebuilds. That costs one build. The race check at
            // the end of the build makes the OPPOSITE call on the same
            // `None` because the cost there is a 503 for every caller, and a
            // rebuild is not a refusal.
            if registry_fingerprint().is_some_and(|f| c.registry == f) {
                return Ok(c.json.clone());
            }
            tracing::info!(
                target: "amux::sessions",
                "sessions registry changed on disk without an API invalidation — rebuilding \
                 (a write path is missing invalidate_sessions_cache, or an out-of-band env-file write)"
            );
        }
    }
    // SINGLE-FLIGHT, STALE-WHILE-REVALIDATE (AR-135). This build historically
    // held a pooled read connection across ~100 tmux + git subprocesses
    // (80-950ms), and the pool is only CPU-count deep. When the 2s TTL expired under a client
    // burst, EVERY concurrent request became a builder, each holding a
    // connection for the better part of a second — and the pool starved.
    // Measured 08-10 13:03-13:05: ten "timed out waiting for connection" 5xxs
    // across /api/sessions, /api/board/statuses, /api/board/session-gates and
    // /api/calendar.ics, real iPhone/macOS clients; two more 08-11 14:38. The
    // victims were endpoints that never shell out at all — they just could not
    // get a connection because five copies of THIS function held them.
    //
    // Blocking here is safe: both callers (this handler and graph.rs's
    // fleet_graph) run this function inside spawn_blocking (AF-300), so a
    // wait costs one blocking-pool thread, never an executor slot — the
    // "try_lock, never lock" rule this comment used to state predates that
    // migration and no longer holds.
    //
    // A COLD cache (no snapshot yet — true on every restart) used to bypass
    // the guard entirely: try_lock's Err arm found `c.json` empty and fell
    // through to an INDEPENDENT build, one per concurrent caller. That is
    // the exact N-builders-one-pool failure AR-135 exists to prevent, just
    // gated on "cache empty" instead of "TTL expired" — and it is the worse
    // moment to hit it, since a restart is when every dashboard/fleet client
    // reconnects and hits this endpoint at once. Confirmed live 2026-09-09:
    // a post-restart reconnect burst held `read_pool_exhausted` for minutes
    // (152 failures/60s), sessions_legacy.rs's own single-flight guard doing
    // nothing because it only ever guarded the warm path.
    //
    // Fix, first attempt (2026-09-09 morning): a loser WAITS (bounded 3s) for
    // the in-flight build's result instead of racing it, falling back to an
    // independent build past the deadline. THAT BOUND ALONE DOES NOT BOUND
    // THE BUILDER COUNT: under a single instantaneous burst it works (one
    // straggler, at most), but under SUSTAINED reconnect pressure — the real
    // shape of a restart, where clients keep arriving over many seconds, not
    // in one instant — every new wave of waiters can independently miss the
    // same 3s deadline and each spin up its own build. Confirmed live
    // 2026-09-09 afternoon: read_pool_exhausted recurred in bursts for
    // minutes AFTER this fix was deployed, box load average at 62 (4 cores),
    // amux-server-rs itself at 400%+ CPU — N independent builds each
    // spawning ~100 subprocesses, stacking faster than any of them finished,
    // which is the same failure this whole guard exists to prevent, just
    // arriving in waves instead of one instant.
    //
    // FINAL SHAPE: exactly ONE builder. The former fallback lock started a
    // second identical fleet scrape immediately whenever two clients arrived
    // on a cold cache. On the live 127-lane fleet that doubled hundreds of
    // tmux captures, made tmux miss its own deadlines, and stretched both
    // builds long enough that every later caller got the persistent
    // "Worker updates are unavailable" banner. A fallback doing the same work
    // against the same substrate cannot rescue a slow primary; it only makes
    // that substrate slower.
    //
    // Runtime reports preserve the last structurally safe snapshot. While one
    // caller refreshes it, every other caller may serve that snapshot even if
    // its status epoch is old. Structural/config changes still clear it, so a
    // peer can never see a worker that was just isolated or deleted.
    static FLIGHT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let wait_s = env_secs("AMUX_SESSIONS_BUILD_WAIT_S", 30.0);
    let stall_s = env_secs("AMUX_SESSIONS_BUILDER_STALL_S", 120.0);
    let served = || {
        let c = build_array_cache().lock().ok()?;
        c.answers(&store_key, epoch_now, registry_fingerprint).then(|| c.json.clone())
    };
    // THE CALLER THAT WOULD BUILD SERVES THE LAST SNAPSHOT TOO (AF-1011).
    // Waiters already got the previous snapshot; the one request that won
    // FLIGHT paid the whole build: 6 s at the median and up to 104 s on
    // the live fleet (sessions_build_exceeds_ttl), so /api/sessions was the
    // top slow path at steady state, not just after a restart. With a
    // structurally valid snapshot in hand, the build runs on its own thread
    // and this caller returns at once. Only a cold or invalidated cache (no
    // snapshot to serve) still builds in the request.
    if !REFRESH_INLINE.with(|f| f.get()) {
        if let Some(json) = served() {
            match spawn_background_refresh(store) {
                Ok(()) | Err(RefreshSpawn::AlreadyRunning) => return Ok(json),
                Err(RefreshSpawn::Failed(error)) => tracing::warn!(
                    target: "amux::sessions", verdict = "sessions_refresh_spawn_failed",
                    measured = true, n_considered = 1, %error,
                    "background fleet refresh could not start; this request builds inline"),
            }
        }
    }
    let (_flight, _watch) = match wait_for_flight(
        &FLIGHT,
        &BUILD_WATCH,
        std::time::Duration::from_secs_f64(wait_s),
        std::time::Duration::from_secs_f64(stall_s),
        served,
    ) {
        FlightWait::Held(g) => {
            BUILD_WATCH.begin(chrono::Utc::now().timestamp_millis());
            (Some(g), Some(BuildWatchGuard(&BUILD_WATCH)))
        }
        FlightWait::Served(json) => return Ok(json),
        FlightWait::Shed { held_ms, phase } => {
            // The holder is stuck (a hung subprocess, a lock it never gets).
            // One extra build may finish where it cannot; if it sticks too,
            // the substrate is what is stuck and the stack below says where.
            tracing::error!(
                target: "amux::sessions",
                verdict = "sessions_builder_shed", measured = true, n_considered = 1,
                held_ms, phase, stall_s,
                "the single sessions builder is stalled past the stall line; shedding it: \
                 this reader builds without its lock (once per stuck build)"
            );
            capture_stall_stack(held_ms, phase);
            (None, None)
        }
        FlightWait::Busy { stalled: Some((held_ms, phase)) } => {
            static LAST: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
            let now_s = chrono::Utc::now().timestamp();
            if now_s - LAST.swap(now_s, std::sync::atomic::Ordering::Relaxed) >= 60 {
                tracing::error!(
                    target: "amux::sessions",
                    verdict = "sessions_builder_stalled", measured = true, n_considered = 1,
                    held_ms, phase, stall_s, shed_used = true,
                    "the sessions builder is still stalled and its one shed build was spent; \
                     the substrate it scans is stuck, see sessions_stall_stack_captured"
                );
            }
            return Err(BuilderBusy { waited_s: wait_s }.into());
        }
        FlightWait::Busy { stalled: None } => {
            tracing::error!(
                target: "amux::sessions",
                verdict = "sessions_cache_stuck",
                waited_ms = (wait_s * 1000.0) as u64,
                "the single sessions builder did not publish a structurally safe snapshot \
                 before the wait deadline; refusing duplicate fleet work"
            );
            return Err(BuilderBusy { waited_s: wait_s }.into());
        }
    };
    let holder = _watch.is_some();
    let phase = |i: usize| {
        if holder {
            BUILD_WATCH.phase(i);
        }
    };
    // Double-check under the flight lock: the previous holder may have just
    // refreshed, and rebuilding immediately would waste its work.
    if let Ok(c) = build_array_cache().lock() {
        if snapshot_fresh(chrono::Utc::now().timestamp_millis() as f64 / 1000.0, c.published, c.build_s, ttl)
            && c.answers(&store_key, epoch_now, registry_fingerprint)
        {
            return Ok(c.json.clone());
        }
    }
    // Snapshot both guards BEFORE the build: a create/delete racing the build
    // then fails the epoch check (API path) or the fingerprint check on the
    // next read (out-of-band path), instead of hiding inside the snapshot.
    let epoch_start = SESSIONS_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
    // Snapshot runtime evidence before the SQL read too. If a report lands
    // during the build, tagging pre-report JSON with the post-report epoch
    // would make stale status look current until some later report happened.
    let runtime_epoch_start = SESSIONS_RUNTIME_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
    let registry_start = registry_fingerprint();
    // Never reserve one of the request pool's readers while external probes
    // run. Cheap board/status requests remain independent of fleet discovery.
    phase(1);
    let conn = store.dedicated_read()?;
    phase(2);
    let arr = build_array(&conn)?;
    phase(3);
    record_task_changes(store, &conn, &arr);
    phase(4);
    let json = serde_json::to_string(&arr)?;
    phase(5);
    match race_verdict(
        epoch_start,
        SESSIONS_EPOCH.load(std::sync::atomic::Ordering::SeqCst),
        registry_start,
        registry_fingerprint(),
    ) {
        RaceVerdict::Fresh => {
            // `Fresh` is only reachable with both samples measured, so this
            // binding always takes. It is written as a conditional rather than
            // an unwrap because an unwrap here would be a panic in the request
            // path if the verdict ever gained a fourth state.
            if let (Ok(mut c), Some(registry)) = (build_array_cache().lock(), registry_start) {
                let published = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
                let build_s = (published - now).max(0.0);
                // Status reports that landed since the previous snapshot: each
                // one used to force a rebuild on its own.
                let reports_since_last = runtime_epoch_start.saturating_sub(c.runtime_epoch);
                if build_s > ttl && build_slow_first_in_minute() {
                    tracing::warn!(
                        target: "amux::sessions",
                        verdict = "sessions_build_exceeds_ttl", measured = true, n_considered = 1,
                        build_ms = (build_s * 1000.0) as u64, ttl_s = ttl, reports_since_last,
                        "fleet snapshot build outlasted its TTL; the next build waits as long as this one took"
                    );
                }
                *c = ListSnapshot {
                    store: store_key,
                    stamp: now,
                    json: json.clone(),
                    epoch: epoch_start,
                    runtime_epoch: runtime_epoch_start,
                    registry,
                    published,
                    build_s,
                };
                drop(c);
                persist_snapshot(&json, registry, published);
            }
        }
        RaceVerdict::Raced => {
            // Fail closed as well as refusing the cache write. Returning JSON that
            // predates an isolation/delete/config change would leak the old fleet
            // shape to the one request that happened to race the change.
            tracing::warn!(
                target: "amux::sessions",
                verdict = "sessions_build_raced", measured = true, n_considered = 1,
                "session-list build raced a structural change — refusing the stale response"
            );
            return Err(DiscoveryRaced.into());
        }
        RaceVerdict::Unverifiable => {
            // SERVE, BUT DO NOT CACHE (AMUX-4838). The registry could not be
            // read, so "did anything move" has no answer; the old code called
            // that a race and 503'd, which is a positive asserted from a probe
            // that never fired. `measured = false` is the field a sweep reads,
            // and it is the same contract every /api/debug route already keeps:
            // publish whether the measurement ran, beside the thing it decided.
            tracing::warn!(
                target: "amux::sessions",
                verdict = "sessions_registry_unmeasured", measured = false, n_considered = 0,
                "registry fingerprint could not be sampled; serving this build without \
                 caching it, since whether it raced cannot be established"
            );
        }
    }
    Ok(json)
}

/// The session-list build raced a structural change and refused to serve it.
///
/// AMUX-4637: this was a `bail!`, which every handler turned into a 500, so a
/// documented, retryable race reached each 5xx sweep as a server fault
/// (AMUX-4513, then AMUX-4637 once that card closed). The request was fine and
/// the answer exists a moment later, so handlers answer 503 with Retry-After,
/// the status the other readers of this projection (commit mentions, deleted
/// substrate, session detail) already give a discovery failure. Display keeps
/// the old message, which clients and tests quote.
#[derive(Debug)]
pub struct DiscoveryRaced;

impl std::fmt::Display for DiscoveryRaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("sessions list changed during discovery; retry")
    }
}

impl std::error::Error for DiscoveryRaced {}

/// The single sessions builder was still working when this reader's wait ran
/// out. Like [`DiscoveryRaced`] this is amux DECLINING, not amux failing: the
/// request was well-formed and the answer exists once the in-flight build
/// publishes. Refusing is deliberate, so a saturated builder does not get N
/// duplicate fleet scans piled on top of it.
///
/// AMUX-4764: AMUX-4637 typed the discovery RACE and left this `bail!` untyped,
/// so the second refusal in the same function kept reaching every 5xx sweep as
/// a server fault. It filed as a new card the moment AMUX-4637 closed and
/// stopped suppressing. One defect, fixed once, in the arm nobody re-read.
///
/// Display keeps the old message verbatim, the convention `DiscoveryRaced` set,
/// because clients and tests quote it.
#[derive(Debug)]
pub struct BuilderBusy {
    pub waited_s: f64,
}

impl std::fmt::Display for BuilderBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sessions list temporarily unavailable: builder busy after {:.1}s",
            self.waited_s
        )
    }
}

impl std::error::Error for BuilderBusy {}

/// Serve a finished build only if neither the epoch nor the on-disk registry
/// moved while it ran. Extracted so the construction of [`DiscoveryRaced`] is
/// pinned by a test rather than only the classifier that reads it.
/// Three answers, because there are three states (AMUX-4838).
#[derive(Debug, PartialEq, Eq)]
enum RaceVerdict {
    /// Nothing moved and both registry samples were measured. Safe to serve AND
    /// to cache.
    Fresh,
    /// Something demonstrably moved. The caller gets a 503 with `Retry-After`.
    Raced,
    /// A registry sample could not be taken, so whether anything moved is
    /// unknown. Serve the build, but do NOT cache it.
    Unverifiable,
}

/// Serve a finished build only if neither the epoch nor the on-disk registry
/// moved while it ran. Extracted so the construction of [`DiscoveryRaced`] is
/// pinned by a test rather than only the classifier that reads it.
///
/// THE THIRD CASE IS A DELIBERATE CHOICE, and the card asked for it to be named
/// rather than defaulted (AMUX-4838). When a registry sample is `None` the
/// honest answer is "cannot tell", and the two obvious policies are both wrong
/// on their own:
///
/// - Failing closed treats a non-measurement as proof of a change, which is the
///   defect being fixed: it asserts a positive from a probe that could not fire.
///   Worse, it does not degrade gracefully. A read failure that PERSISTS makes
///   every `GET /api/sessions` 503 forever, and every retry re-fails the same
///   way, so a filesystem blip becomes a total outage of the endpoint the whole
///   fleet polls.
/// - Treating it as unchanged removes the 503 but lets a snapshot that really
///   did race get written into the cache, where later callers keep reading it
///   long after the blip ended.
///
/// So the choice is neither: SERVE, BUT DO NOT CACHE. The caller gets an answer
/// built from a real read of the database, which is the thing they asked for,
/// and the one durable consequence of being wrong is refused. The cost is a
/// rebuild on the next request instead of a cache hit, which is the same cost
/// the old code paid on every one of these — it just paid it behind a 503.
///
/// An epoch move is still decisive on its own: those counters are in-process
/// and always measured, so `None` never reaches this branch.
fn race_verdict(
    epoch_start: u64,
    epoch_now: u64,
    registry_start: Option<u64>,
    registry_now: Option<u64>,
) -> RaceVerdict {
    if epoch_now != epoch_start {
        return RaceVerdict::Raced;
    }
    match (registry_start, registry_now) {
        (Some(a), Some(b)) if a == b => RaceVerdict::Fresh,
        (Some(_), Some(_)) => RaceVerdict::Raced,
        // At least one sample never ran. `Some(0)` is NOT this case: an empty
        // registry is a measured 0 and compares like any other value.
        _ => RaceVerdict::Unverifiable,
    }
}

/// 503 with `Retry-After` for the two REFUSALS, 500 for any other build
/// failure, all as `{"error": message}`. Decided on the TYPE, so rewording the
/// message cannot move the status.
///
/// The two refusals get different hints because they are different waits.
/// [`DiscoveryRaced`] means the answer exists a moment later, so `1`.
/// [`BuilderBusy`] means the caller already burned `AMUX_SESSIONS_BUILD_WAIT_S`
/// (30s by default) and the build is still going, so `1` would mostly bounce.
/// `5` comes off the measured distribution rather than taste: over 48h to
/// 2026-09-18, n=6708, 78.2% of `GET /api/sessions` finished within 5s
/// (27.7% served from cache under 100ms, 49.9% in the 1-5s build band), 95.2%
/// within 10s, and 0.3% reached 30s at all.
fn is_discovery_race(e: &anyhow::Error) -> bool {
    e.downcast_ref::<DiscoveryRaced>().is_some()
}

fn retry_after_hint(e: &anyhow::Error) -> Option<&'static str> {
    if is_discovery_race(e) {
        Some("1")
    } else if e.downcast_ref::<BuilderBusy>().is_some() {
        Some("5")
    } else {
        None
    }
}

pub(crate) fn discovery_failure(e: &anyhow::Error, message: String) -> Response {
    match retry_after_hint(e) {
        Some(secs) => {
            let mut r = (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": message })),
            )
                .into_response();
            r.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from_static(secs),
            );
            r
        }
        None => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": message })),
        )
            .into_response(),
    }
}

fn dashboard_race_retry_delay(attempt: usize, e: &anyhow::Error) -> Option<std::time::Duration> {
    if is_discovery_race(e) && attempt < 3 {
        Some(std::time::Duration::from_millis(125 * attempt as u64))
    } else {
        None
    }
}

async fn legacy_sessions_array_for_dashboard(
    store: crate::db::SharedStore,
) -> anyhow::Result<String> {
    let mut attempt = 1usize;
    loop {
        let build_store = store.clone();
        let built = tokio::task::spawn_blocking(move || legacy_sessions_array(&build_store)).await;
        let result = built.unwrap_or_else(|e| Err(anyhow::anyhow!("sessions build panicked: {e}")));
        match result {
            Ok(json) => return Ok(json),
            Err(e) => {
                let Some(delay) = dashboard_race_retry_delay(attempt, &e) else {
                    return Err(e);
                };
                tracing::info!(
                    target: "amux::sessions",
                    attempt,
                    retry_ms = delay.as_millis(),
                    verdict = "sessions_build_race_retried",
                    measured = true,
                    n_considered = 1,
                    "session-list build raced a structural change; retrying inside the dashboard request"
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
        }
    }
}

/// Parsed access to the shared sessions projection for sibling APIs.
///
/// Keeping this async seam prevents a new endpoint from calling `build_array`
/// directly, bypassing the fleet-wide single flight, and from running the
/// synchronous tmux/git projection on a Tokio worker.
pub(crate) async fn legacy_sessions_values(
    store: crate::db::SharedStore,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let json = tokio::task::spawn_blocking(move || legacy_sessions_array(&store))
        .await
        .map_err(|e| anyhow::anyhow!("sessions build task failed: {e}"))??;
    Ok(serde_json::from_str(&json)?)
}

/// The projection rows THIS caller may see: the same build `/api/sessions`
/// serves (single flight, race retry), through the same isolation and
/// local-member filters. `/api/workers` reads the fleet through this so a peer
/// cannot find an isolated worker on one route that the other hides.
pub(crate) async fn caller_sessions_values(
    store: crate::db::SharedStore,
    headers: &axum::http::HeaderMap,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let json = legacy_sessions_array_for_dashboard(store).await?;
    let body = filter_isolated_for_peer(&json, headers);
    let body = filter_for_local_member(&body, headers);
    Ok(serde_json::from_str(&body)?)
}

/// Drop the cached fleet snapshot when its build began at or before `ts`
/// (epoch seconds), so the next read rebuilds. Returns whether it did.
///
/// Typed workers are written by paths that do not invalidate the list (the
/// typed lifecycle verbs, the orchestrator's event processor), so a snapshot
/// can predate a typed row it carries. `/api/workers` asks with the newest
/// typed `updated_at` it read, which keeps its record no older than the row.
pub(crate) fn invalidate_if_built_before(ts: f64) -> bool {
    let stale = build_array_cache()
        .lock()
        .map(|c| !c.json.is_empty() && c.stamp <= ts)
        .unwrap_or(false);
    if stale {
        invalidate_sessions_cache();
    }
    stale
}

/// `GET /api/sessions?view=picker`: the few fields a worker PICKER needs
/// (the iOS share sheet), from the cheap sources only (AMUX-5386).
///
/// The full list costs ~3.8s to build under fleet load (tmux calls and a
/// process scan per worker, pane previews, status evidence) and ~773 KB before
/// gzip, and the share sheet read nine fields of it. This reads each worker's
/// env file and meta and makes ONE `tmux list-sessions` call. `running` here
/// means "has a live tmux session", not the full list's agent-process check:
/// enough for a picker's dot and sort, and cheaper by a scan per worker. The
/// same isolation and local-member filters apply as on the full list.
/// True for a Chat tab's companion session, which the share picker hides.
fn is_chat_companion_row(name: &str, companion_of: Option<&str>) -> bool {
    super::chat_worker::companion_parent(name).is_some() || companion_of.is_some_and(|c| !c.trim().is_empty())
}

async fn picker_sessions() -> String {
    let home = amux_home();
    let live: BTreeSet<String> = crate::api::session_verbs::run_cmd(
        "tmux", &["list-sessions", "-F", "#{session_name}"], std::time::Duration::from_secs(3),
    )
    .await
    .filter(|o| o.status.success())
    .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect())
    .unwrap_or_default();
    let mut rows: Vec<Value> = Vec::new();
    let Ok(dir) = std::fs::read_dir(home.join("sessions")) else {
        return "[]".to_string();
    };
    for entry in dir.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("env") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        let env = crate::api::session_verbs::EnvFile::load(&path);
        // A Chat tab's companion is part of its worker, never a share target.
        // A companion is marked by CC_COMPANION_OF (or an `@chat` name).
        // AMUX_CHAT_COMPANION=1 means the OPPOSITE: chat is turned ON for this
        // worker. Filtering on it dropped every worker with Chat on from the
        // iOS share list (amux and mixpeek-override among them, 2026-10-01).
        if is_chat_companion_row(&name, env.get("CC_COMPANION_OF")) {
            continue;
        }
        let archived = env.get("CC_ARCHIVED") == Some("1");
        let paused = env.get("CC_PAUSED") == Some("1");
        let meta = crate::api::session_verbs::load_meta(&name);
        let last_activity = meta.get("last_send").and_then(Value::as_i64).filter(|v| *v != 0)
            .or_else(|| meta.get("last_started").and_then(Value::as_i64))
            .unwrap_or(0);
        let tags: Vec<String> = env.get("CC_TAGS").unwrap_or("").split(',')
            .map(|t| t.trim().trim_matches('"').to_string()).filter(|t| !t.is_empty()).collect();
        rows.push(json!({
            "name": name,
            "lifecycle": crate::api::session_verbs::lifecycle_label(archived, paused),
            "archived": archived,
            "running": live.contains(&format!("amux-{name}")),
            "last_activity": last_activity,
            "dir": env.get("CC_DIR").unwrap_or(""),
            "task_name": meta.get("task_name").and_then(Value::as_str).unwrap_or(""),
            "tags": tags,
        }));
    }
    rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    tracing::debug!(n = rows.len(), live = live.len(), measured = true, n_considered = rows.len(),
        verdict = "sessions_picker_view", "worker picker list built from env, meta and one tmux call");
    Value::Array(rows).to_string()
}

pub async fn list_sessions_legacy(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(q): axum::extract::RawQuery,
) -> Response {
    let qs = crate::api::fs::parse_qs(q.as_deref().unwrap_or(""));
    // A header as well as the query: the dashboard sends the header, so its
    // request URL (which tests and the service worker match on) is unchanged.
    let dashboard_view = qs.iter().any(|(k, v)| k == "view" && v == "dashboard")
        || headers.get("x-amux-view").and_then(|v| v.to_str().ok()) == Some("dashboard");
    if qs.iter().any(|(k, v)| k == "view" && v == "picker") {
        let body = picker_sessions().await;
        let body = filter_isolated_for_peer(&body, &headers);
        let body = filter_for_local_member(&body, &headers);
        return ([(axum::http::header::CONTENT_TYPE, "application/json")], body).into_response();
    }
    // OFF THE ASYNC RUNTIME (AF-300). `legacy_sessions_array` is synchronous and
    // shells out — `tmux list-sessions`, two `tmux list-panes`, and a `pgrep`
    // PER SESSION — so awaiting it inline blocks a tokio WORKER thread, and
    // there are only as many of those as CPUs. On 2026-08-28 eight concurrent
    // requests from one iPhone each ran ~696s (18:17:19 -> 18:28:58); while
    // they held worker threads, every other read failed `timed out waiting for
    // connection` at 30s — 22 x 500 across /api/sessions, /api/board,
    // /api/board/statuses and /api/board/session-gates, all dashboard UAs. The
    // same burst happened on 08-24 (29 rows). This is the most-polled endpoint
    // in the system (81,935 requests in 24h), so it is the worst possible place
    // to block on a subprocess.
    //
    // `spawn_blocking` moves it to the blocking pool (512 threads by default),
    // where a hung tmux costs one pool thread instead of starving the runtime.
    // NOT A NEW PATTERN: api/graph.rs:123 already calls this exact function this
    // exact way. The fix existed on the LOW-traffic caller and was missing on
    // the hot one.
    //
    // It does not stop a single request taking 11 minutes — the four unbounded
    // `.output()` calls in this file are AF-301 — but it stops one client's slow
    // request from taking the server down for everyone else.
    let store = state.store.clone();
    match legacy_sessions_array_for_dashboard(store).await {
        Ok(json) => {
            let body = filter_isolated_for_peer(&json, &headers);
            let body = filter_for_local_member(&body, &headers);
            let (body, etag) = sessions_body_etag(body, dashboard_view);
            // CONTENT-hash ETag (AMUX-3504), not a store-rev one: this payload
            // is part store, part scrape (pane previews, token counts), so a
            // rev ETag would serve stale 304s when scrape state moved. The
            // hash costs the build either way; what the 304 saves is the 19KB
            // gzipped transfer — which is the whole bill on the reconnect and
            // resume refetches an intermittent mobile client fires constantly.
            // Only meaningful because the payload is now byte-stable between
            // real changes (age_s/task_board_age churn fixed above); hashed
            // over the FILTERED body, since peers and the owner see different
            // fleets and must never share a validator.
            if let Some(inm) = headers.get("if-none-match").and_then(|v| v.to_str().ok()) {
                if inm == etag || inm == format!("W/{etag}") {
                    let mut h = axum::http::HeaderMap::new();
                    if let Ok(v) = etag.parse() {
                        h.insert("etag", v);
                    }
                    return (StatusCode::NOT_MODIFIED, h).into_response();
                }
            }
            let mut h = axum::http::HeaderMap::new();
            h.insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            );
            if let Ok(v) = etag.parse() {
                h.insert("etag", v);
            }
            if headers.contains_key(DELTA_HEADER) {
                let base = headers.get("if-none-match").and_then(|v| v.to_str().ok()).unwrap_or("");
                if let Some(delta) = sessions_delta(base, &etag, &body) {
                    h.insert(DELTA_HEADER, axum::http::HeaderValue::from_static("1"));
                    return (StatusCode::OK, h, delta).into_response();
                }
            }
            (StatusCode::OK, h, String::clone(&body)).into_response()
        }
        Err(e) => discovery_failure(&e, e.to_string()),
    }
}

/// The body to send and its ETag, reused while the list is unchanged
/// (2026-12-09). Every request, a 304 included, re-parsed and re-serialized the
/// 1.17 MB list in `dashboard_slim` and SHA-256'd it: 676 ms on average for
/// the Mac app, which asks on every worker change. A fast hash of the filtered
/// list now finds the last answer for the same view; only a changed list pays
/// for the slim and the content hash. Keyed per view, so owner, peer and
/// member bodies never share an entry's validator unless their bytes match.
fn sessions_body_etag(body: String, dashboard_view: bool) -> (std::sync::Arc<String>, String) {
    type Memo = std::collections::HashMap<bool, (u64, usize, std::sync::Arc<String>, String)>;
    static MEMO: std::sync::LazyLock<std::sync::Mutex<Memo>> = std::sync::LazyLock::new(Default::default);
    let key = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        body.hash(&mut h);
        h.finish()
    };
    if let Some((k, len, out, etag)) = MEMO.lock().ok().and_then(|m| m.get(&dashboard_view).cloned()) {
        if k == key && len == body.len() {
            return (out, etag);
        }
    }
    let len = body.len();
    let out = std::sync::Arc::new(if dashboard_view { dashboard_slim(&body) } else { body });
    let etag = {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        h.update(out.as_bytes());
        format!("\"sess-{}\"", &hex::encode(h.finalize())[..16])
    };
    if let Ok(mut m) = MEMO.lock() {
        m.insert(dashboard_view, (key, len, out.clone(), etag.clone()));
    }
    (out, etag)
}

/// Sent by a client that can patch its copy of the list; echoed on an answer
/// that is a patch.
const DELTA_HEADER: &str = "x-amux-delta";
/// How many recent lists a client may be behind and still get a patch.
const DELTA_BASES: usize = 32;

/// Each worker's name and a hash of its row, in list order.
type RowIndex = Vec<(String, u64)>;

/// The changed rows between the list a client holds (`base`, its ETag) and
/// `body` (ETag `etag`), or `None` when it must have the whole list.
///
/// Every shown tab re-read all 317 rows (1.4 MB) about every 2.3 s, because
/// some worker always changes; measured 2026-12-26, 0 to 3 rows had changed.
/// Rows come only from `body`, which is already filtered for this caller, and
/// a base is named by the hash of its own bytes, so a caller with a narrower
/// view cannot be handed another caller's rows.
fn sessions_delta(base: &str, etag: &str, body: &str) -> Option<String> {
    use serde_json::value::RawValue;
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, LazyLock, Mutex};
    /// Recent lists, each under its ETag, oldest first.
    type Bases = VecDeque<(String, Arc<RowIndex>)>;
    static BASES: LazyLock<Mutex<Bases>> = LazyLock::new(Default::default);
    #[derive(serde::Deserialize)]
    struct Named {
        name: String,
    }
    let find = |tag: &str| {
        let bases = BASES.lock().unwrap_or_else(|p| p.into_inner());
        bases.iter().find(|(t, _)| t == tag).map(|(_, i)| i.clone())
    };
    let base = base.trim().trim_start_matches("W/");
    let old = find(base);
    let known = find(etag);
    if old.is_none() && known.is_some() {
        return None;
    }
    let rows: Vec<&RawValue> = serde_json::from_str(body).ok()?;
    let index = match known {
        Some(i) => i,
        None => {
            let index = rows
                .iter()
                .map(|r| {
                    use std::hash::{Hash, Hasher};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    r.get().hash(&mut h);
                    serde_json::from_str::<Named>(r.get()).map(|n| (n.name, h.finish()))
                })
                .collect::<Result<RowIndex, _>>()
                .ok()?;
            let index = Arc::new(index);
            let mut bases = BASES.lock().unwrap_or_else(|p| p.into_inner());
            if !bases.iter().any(|(t, _)| t == etag) {
                bases.push_back((etag.to_string(), index.clone()));
                while bases.len() > DELTA_BASES {
                    bases.pop_front();
                }
            }
            index
        }
    };
    let old = old?;
    let was: HashMap<&str, u64> = old.iter().map(|(n, h)| (n.as_str(), *h)).collect();
    // A list that names one worker twice cannot be patched by name.
    if was.len() != old.len() || index.iter().map(|(n, _)| n).collect::<BTreeSet<_>>().len() != index.len() {
        return None;
    }
    let changed: Vec<&str> = index
        .iter()
        .zip(&rows)
        .filter(|((n, h), _)| was.get(n.as_str()) != Some(h))
        .map(|(_, r)| r.get())
        .collect();
    // The whole list is the better answer once most of it moved.
    if changed.iter().map(|r| r.len()).sum::<usize>() * 2 > body.len() {
        return None;
    }
    let same_order = old.len() == index.len() && old.iter().zip(index.iter()).all(|(a, b)| a.0 == b.0);
    let order = if same_order {
        "null".to_string()
    } else {
        serde_json::to_string(&index.iter().map(|(n, _)| n).collect::<Vec<_>>()).ok()?
    };
    Some(format!(
        "{{\"base\":{},\"order\":{order},\"rows\":[{}]}}",
        serde_json::to_string(base).ok()?,
        changed.join(",")
    ))
}

/// Fields the dashboard never reads, dropped from `?view=dashboard`.
///
/// Measured 2026-10-19 over 197 sessions: worktree_integration was 166KB and
/// status_evidence 80KB of a 920KB list, and the dashboard parses and
/// re-stringifies the whole list on every change (~8 a minute on a busy
/// fleet). CLI and API callers keep the full shape; only the dashboard asks.
const DASHBOARD_UNREAD_FIELDS: &[&str] = &[
    "worktree_integration",
    "status_evidence",
    // Read by no file in static/, desktop/ or ios/ (2026-12-26): 138 KB of 1.46 MB.
    "self_report",
    "task_override_updated",
    "background_jobs_total",
    "standing_orders",
    "standing_orders_raw",
    "standing_orders_own",
    "model_confirmed_at",
    "model_source",
    "subagent_live_ids",
    "subagents_live",
    "tokens_source",
    "preview_truncated",
    "preview_lines_total",
    "steering_queue",
    "idle_reason",
    "worktree_repo",
];

fn dashboard_slim(body: &str) -> String {
    let Ok(Value::Array(mut rows)) = serde_json::from_str::<Value>(body) else {
        return body.to_string();
    };
    for row in &mut rows {
        if let Some(o) = row.as_object_mut() {
            for k in DASHBOARD_UNREAD_FIELDS {
                o.remove(*k);
            }
        }
    }
    Value::Array(rows).to_string()
}

/// Whether the caller is a PEER worker rather than the owner. A peer's request
/// carries a server-verified worker/session header (the `amux` CLI stamps it);
/// the owner's dashboard is a browser and sends neither. Same owner-vs-peer
/// split the send guard uses (empty origin = owner).
pub(crate) fn caller_is_peer(headers: &axum::http::HeaderMap) -> bool {
    if crate::api::org::is_verified_local_member(headers) {
        return false;
    }
    ["x-amux-worker", "x-amux-session"].iter().any(|k| {
        headers
            .get(*k)
            .and_then(|v| v.to_str().ok())
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    })
}

/// A human invited at worker/group scope sees only the fleet slice they were
/// granted. Filtering happens before the content ETag is computed, so a scope
/// change cannot reuse a validator for a broader response.
fn filter_for_local_member(json: &str, headers: &axum::http::HeaderMap) -> String {
    let Some(scope) = crate::api::org::local_member_scope(headers) else {
        return json.to_string();
    };
    if scope.is_global() {
        return json.to_string();
    }
    let Ok(mut rows) = serde_json::from_str::<Vec<serde_json::Value>>(json) else {
        return json.to_string();
    };
    rows.retain(|row| {
        row.get("name")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|worker| scope.allows_worker(worker))
    });
    serde_json::to_string(&rows).unwrap_or_else(|_| "[]".into())
}

/// ISOLATED (AMUX-3232): strip isolated (raw-agent) workers from the fleet list
/// a PEER sees, so they are undiscoverable to other sessions. The OWNER
/// dashboard sees the full fleet (it must still control them), so the shared
/// cache stays owner-complete and the peer view is applied per request here.
/// Greppable trace on a real strip so the exclusion is not silent.
fn filter_isolated_for_peer(json: &str, headers: &axum::http::HeaderMap) -> String {
    if !caller_is_peer(headers) {
        return json.to_string();
    }
    let Ok(mut arr) = serde_json::from_str::<Vec<serde_json::Value>>(json) else {
        return json.to_string();
    };
    let before = arr.len();
    arr.retain(|s| {
        !s.get("isolated")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    });
    let hidden = before - arr.len();
    if hidden > 0 {
        tracing::debug!(
            hidden,
            "sessions list: isolated worker(s) hidden from a peer caller"
        );
    }
    serde_json::to_string(&arr).unwrap_or_else(|_| json.to_string())
}

// ---- POST /api/sessions — CREATE a fleet worker --------------------------
//
// The cutover carried GET across and left POST behind, so the dashboard's
// "New worker" dialog has been 405ing: the toast said "Create failed: error
// 405" and the dialog stayed open, which reads as the Create button doing
// nothing. `POST /api/workers` is NOT the same thing — it inserts a row in
// the `workers` table, a different substrate from the ~/.amux/sessions/*.env
// registry this list (and tmux, and every session verb) reads, so a worker
// created there is invisible to the fleet.
//
// A fleet worker IS its env file. This writes exactly the file the Python
// server wrote (`# updated:` header, K="V", 0600 atomic) and nothing else —
// `/start` does the rest, as it already does for a duplicated session.

/// Python's sanitizer, same as `duplicate`'s: anything outside
/// `[A-Za-z0-9_-]` becomes `-`, so a name can never escape the sessions dir.
fn sanitize_session_name(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// `# updated:` header + K="V" lines, 0600, atomic rename — byte-compatible
/// with `EnvFile::write` in session_verbs (which is private to that module;
/// duplicating ~15 lines here is cheaper than widening a file another lane is
/// actively editing).
fn write_env_file(path: &std::path::Path, pairs: &[(&str, String)]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut out = format!(
        "# updated: {}\n",
        chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.6f")
    );
    for (k, v) in pairs {
        out.push_str(&format!("{k}=\"{v}\"\n"));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // ONE implementation, shared with session_verbs::EnvFile::write (AF-104).
    // The pid-only temp name lived in BOTH copies, so the same race had to be
    // found twice; the header above still explains why the ~15 lines around it
    // were duplicated, and this is the line where that duplication cost money.
    let tmp = crate::api::session_verbs::unique_tmp_path(path);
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

/// Provider-shaped model -> env wiring for a newly created worker. Pure and
/// unit-tested (ethos rule 7) so the rule cannot be re-derived subtly wrong at
/// the call site, and matches env_config::render_worker_env so the create route
/// and the env-apply route agree about one worker's model (ethos rule 4).
///
/// Returns `(cc_flags, cc_model, resolved_model)`:
/// - Agent CLIs (claude/codex/gemini): the model rides in `cc_flags` as
///   `--model X`; `cc_model` is empty. An empty caller model falls back to
///   `default_model`.
/// - Ollama: the model rides in `cc_model` (the ollama start arm reads CC_MODEL
///   and never appends CC_FLAGS); `cc_flags` stays empty unless the caller sent
///   explicit `flags`. `default_model` is NEVER applied — a local-model worker
///   must not inherit the Claude default (AMUX-3182); an empty model lets the
///   start path use the ollama default (qwen3.8:27b).
///
/// Explicit `flags` always win (AMUX-3114): honoured verbatim as `cc_flags`.
/// `resolved_model` is what the create response echoes so a defaulted/unpinned
/// model is visible at create time.
pub(crate) fn worker_model_env(
    provider: &str,
    raw_model: &str,
    explicit_flags: &str,
    default_model: &str,
) -> (String, String, String) {
    let is_ollama = provider == "ollama";
    // THE CLAUDE DEFAULT MODEL BELONGS TO CLAUDE ONLY (owner, 2026-08-27,
    // screenshot of gtm-researcher-gemini).
    //
    // AMUX-3182 fixed this for ollama BY NAME — `is_ollama` — and left the same
    // defect for every other non-Claude provider. A gemini worker created with
    // no model got CC_FLAGS="--model sonnet", and a Claude model name is not a
    // thing the Gemini API can be asked for: every request died with
    // `models/sonnet is not found for API version v1beta`. The worker was dead
    // on arrival and the failure named a model the user never chose.
    // Reproduced before fixing: POST {"provider":"gemini"} -> "--model sonnet".
    //
    // An UNSPECIFIED model now means "let the provider's own CLI decide", which
    // is the only answer that is right for a provider amux does not have a
    // model table for. Guessing a gemini model name here would be the same bug
    // one name over — the enumeration is what failed, not the value in it.
    let model = if is_ollama || !raw_model.is_empty() {
        raw_model.to_string()
    } else if provider == "claude" {
        default_model.to_string()
    } else {
        String::new()
    };
    let cc_flags = if !explicit_flags.is_empty() {
        explicit_flags.to_string()
    } else if !is_ollama && !model.is_empty() {
        format!("--model {model}")
    } else {
        String::new()
    };
    let cc_model = if is_ollama {
        model.clone()
    } else {
        String::new()
    };
    let resolved_model = if is_ollama {
        model
    } else {
        cc_flags
            .split_whitespace()
            .skip_while(|t| *t != "--model")
            .nth(1)
            .unwrap_or("")
            .to_string()
    };
    (cc_flags, cc_model, resolved_model)
}

/// The six Board-tab automation toggles, off, for every newly created worker.
pub(crate) const NEW_WORKER_AUTOMATION_OFF: [(&str, &str); 6] = [
    ("AMUX_DISPATCH_BACKLOG_WHEN_IDLE", "0"),
    ("CC_AUTO_PICKUP", "0"),
    ("CC_AUTO_CONTINUE", "0"),
    ("CC_STANDING_ORDERS", "0"),
    ("AMUX_COMMAND_LIFECYCLE", "0"),
    ("AMUX_BOARD_FORCE_ADHERENCE", "0"),
];

/// Is a worker's Chat tab on? On unless switched off (owner, 2026-11-02: "make it
/// so chat is default enabled for all workers"). It is a flag: nothing runs until
/// the first chat message. A worker turns it off with AMUX_CHAT_COMPANION=0, and a
/// companion row has no Chat tab of its own.
pub(crate) fn chat_on(value: Option<&str>, companion_of: Option<&str>) -> bool {
    companion_of.is_none_or(|c| c.trim().is_empty())
        && !value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"))
}

#[cfg(test)]
mod chat_default_tests {
    use super::chat_on;
    #[test]
    fn chat_is_on_unless_switched_off() {
        assert!(chat_on(None, None), "a worker nobody configured has Chat");
        assert!(chat_on(Some("1"), None), "one already on stays on");
        assert!(!chat_on(Some("0"), None), "an explicit off stays off");
        assert!(!chat_on(None, Some("amux")), "a companion row has no Chat tab");
        assert!(chat_on(None, Some("")));
    }
}

/// The groups a create request names, or `None` when it names none. Accepts
/// the array the dashboard and API send and the comma string older clients
/// send (AMUX-3114). `Some([])` is an explicit "no groups".
fn requested_tags(body: &serde_json::Value) -> Option<Vec<String>> {
    let clean = |s: &str| s.trim().trim_matches('"').trim().to_string();
    match body.get("tags")? {
        serde_json::Value::Array(items) => Some(
            items.iter().filter_map(|x| x.as_str()).map(clean).filter(|s| !s.is_empty()).collect(),
        ),
        serde_json::Value::String(s) => Some(s.split(',').map(clean).filter(|s| !s.is_empty()).collect()),
        serde_json::Value::Null => None,
        _ => Some(Vec::new()),
    }
}

/// The worker behind a create request, or `None` for a person (the owner's
/// dashboard, a signed-in local member). Same owner-vs-worker split as
/// `membership_patch_refusal`.
fn spawning_worker(headers: &HeaderMap) -> Option<String> {
    if crate::api::org::local_member_actor(headers).is_some() {
        return None;
    }
    Some(crate::api::groups::hdr_worker(headers)).filter(|w| !w.is_empty())
}

/// Whether `creator`'s new workers inherit its groups:
/// `AMUX_SPAWN_INHERIT_GROUPS` over its worker > group > global scope. On
/// unless set to an off value.
fn spawn_inherit_on(creator: &str) -> bool {
    crate::environment::resolve(crate::environment::Scope::Lane(creator), "AMUX_SPAWN_INHERIT_GROUPS")
        .is_none_or(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"))
}

/// What a worker-created worker's groups become.
#[derive(Debug, PartialEq, Eq)]
enum SpawnGroups {
    /// Use the groups the request named (or none).
    Requested,
    /// The request named none: start in the creator's groups.
    Inherited(Vec<String>),
    /// The request named none and the creator's `AMUX_SPAWN_INHERIT_GROUPS`
    /// is off: start in no group.
    InheritOff,
    /// The request named groups the creator is not in.
    Refused(Vec<String>),
}

/// WHY A NEW WORKER JOINS ITS CREATOR'S GROUPS (owner, 2026-12-04: "Without it
/// it doesn't allow for the workers that are spawned off to communicate back
/// to the worker who created the task"). Messaging reach is shared groups, and
/// a worker may not edit membership (`membership_patch_refusal`), so a worker
/// that created a helper had no sanctioned way to put it where it could
/// report back: the child landed in no group and every send between the two
/// was refused. Inheriting the creator's own groups grants nothing the creator
/// does not already hold.
///
/// The same reasoning bounds an explicit request. Groups decide reach and
/// scope layers, so a worker naming a group it is not in would widen
/// authority through create, which the PATCH path already refuses. An
/// owner-equivalent creator (a chat, an admin-group worker) may name any.
///
/// `admin` is never inherited: owner reach is the owner's to hand out, so an
/// admin creator that wants an admin child names it explicitly.
///
/// The owner turns inheritance off with `AMUX_SPAWN_INHERIT_GROUPS=0` at
/// worker, group or global scope (the creator's scope).
fn spawn_groups(
    creator_groups: &std::collections::BTreeSet<String>,
    requested: Option<&[String]>,
    owner_equivalent: bool,
    inherit: bool,
) -> SpawnGroups {
    match requested {
        None if !inherit => SpawnGroups::InheritOff,
        None => SpawnGroups::Inherited(
            creator_groups
                .iter()
                .filter(|g| g.as_str() != crate::api::session_verbs::ADMIN_GROUP)
                .cloned()
                .collect(),
        ),
        Some(_) if owner_equivalent => SpawnGroups::Requested,
        Some(req) => {
            let outside: Vec<String> = req
                .iter()
                .filter(|g| !creator_groups.contains(&g.to_lowercase()))
                .cloned()
                .collect();
            if outside.is_empty() { SpawnGroups::Requested } else { SpawnGroups::Refused(outside) }
        }
    }
}

pub async fn create_session_legacy(
    State(_state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<serde_json::Value>>,
) -> Response {
    let body = body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null);
    let s = |k: &str| {
        body.get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let raw_name = s("name");
    if raw_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "name is required"})),
        )
            .into_response();
    }
    let name = sanitize_session_name(&raw_name);
    if name.is_empty() || name.starts_with('.') {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("'{raw_name}' is not a usable worker name")})),
        )
            .into_response();
    }
    // WORKTREE AT CREATE TIME (AMUX-4911). This returned 501 on the stated
    // grounds that "a worktree create needs `git worktree add` + branch
    // bookkeeping that does not exist here yet". That premise was wrong:
    // `session_verbs::start` computes
    //     worktree_enabled = fanout || CC_WORKTREE == "1"
    // and its NON-fanout arm already does the `git worktree add` into
    // ~/.amux/worktrees/<name>, the stale-worktree cleanup and the
    // unlock-before-remove handling AMUX-4767 added. The capability was fully
    // present; only this endpoint refused to write the variable reaching it.
    //
    // The refusal's instinct was right and is kept in kind: a silently-ignored
    // option is the failure that sweep was about. The fix is to stop ignoring
    // the option, not to keep refusing something the server can already do.
    //
    // WHY IT MUST BE AT CREATE, exactly as CC_ISOLATED below: editing the env
    // file afterwards is too late, because the lane has already started in the
    // shared checkout by then.
    let worktree = body.get("worktree").and_then(serde_json::Value::as_bool) == Some(true);
    let worktree_profile = body
        .get("worktree_profile")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if !worktree_profile.is_empty()
        && !crate::api::session_verbs::valid_worktree_profile(&worktree_profile)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!(
                "worktree_profile {worktree_profile:?} is not a profile name: use letters, \
                 digits, '-', '_', and ',' to combine profiles"
            )})),
        )
            .into_response();
    }
    let path = amux_home().join("sessions").join(format!("{name}.env"));
    if path.exists() {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": format!("session '{name}' already exists")})),
        )
            .into_response();
    }
    // A WORKER'S NEW WORKER STARTS IN ITS GROUPS (amux-spawn-group, 2026-12-04).
    // Decided before anything is written; see `spawn_groups`.
    let requested_tags = requested_tags(&body);
    let spawner = spawning_worker(&headers);
    let spawn = match spawner.as_deref() {
        None => SpawnGroups::Requested,
        Some(c) => spawn_groups(
            &crate::api::session_verbs::lane_groups(c),
            requested_tags.as_deref(),
            crate::api::session_verbs::speaks_for_owner(c),
            spawn_inherit_on(c),
        ),
    };
    if let SpawnGroups::Refused(outside) = &spawn {
        let creator = spawner.as_deref().unwrap_or("");
        tracing::warn!(creator, worker = %name, groups = %outside.join(","), measured = true, n_considered = 1,
            verdict = "spawn_groups_refused",
            "a worker asked to create a worker in groups it is not in");
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "code": "worker_group_membership_refused",
                "groups": outside,
                "error": format!(
                    "a worker can create a worker only in its own groups; {creator} is not in {}. \
                     Omit tags to inherit {creator}'s groups, or ask the owner to add the groups.",
                    outside.join(", "))})),
        )
            .into_response();
    }
    // WORKER TYPE (ACW-2): selects the execution adapter + renderer. Absent
    // means coding, the only behaviour that existed before the field, so old
    // clients create exactly what they always did. Type requirements are
    // checked HERE, before anything is written, so an impossible combination
    // (a chat worker in a worktree, a provider its adapter cannot drive) is a
    // 400 naming the reason, not a worker that fails at its first turn.
    use amux_core::worker_type::WorkerTypeId;
    let mut kind = s("worker_type");
    if kind.is_empty() && s("provider").eq_ignore_ascii_case(WorkerTypeId::SHELL) {
        kind = WorkerTypeId::SHELL.into();
    }
    let worker_type = match WorkerTypeId::parse(&kind) {
        Ok(t) => t,
        Err(e) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
        }
    };
    let descriptor = worker_type.descriptor();
    let shell = worker_type.as_str() == WorkerTypeId::SHELL;
    if shell {
        if let Some(r) = super::worker_exec::plain_shell_refusal(&headers, "session_create_shell") {
            return r;
        }
        if ["prompt", "model", "flags", "iterm2_session_id"].iter().any(|k| !s(k).is_empty()) {
            return (StatusCode::BAD_REQUEST, Json(json!({"error":"A plain shell starts without an agent, model, flags or prompt"}))).into_response();
        }
    }
    let requested_provider = match s("provider") {
        p if shell && (p.is_empty() || p.eq_ignore_ascii_case(WorkerTypeId::SHELL)) => WorkerTypeId::SHELL.into(),
        p if p.is_empty() => "claude".to_string(),
        p => p,
    };
    if let Err(e) = descriptor.validate(&requested_provider, worktree) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": e, "worker_type": worker_type})),
        )
            .into_response();
    }
    // The pane id was once dropped here, so the worker had no link to the pane
    // and its first message launched a fresh agent in tmux instead.
    let iterm2_pane = s("iterm2_session_id");
    let mut iterm2_dir = String::new();
    if requested_provider == "iterm2" {
        let refused = if iterm2_pane.is_empty() {
            Some((StatusCode::BAD_REQUEST, "iterm2_session_id is required: pick an open iTerm2 pane"))
        } else {
            match super::iterm2::open_panes().await {
                None => Some((StatusCode::SERVICE_UNAVAILABLE, "iTerm2 did not answer; check that it is running and amux has Automation access to it")),
                Some(mut open) => match open.remove(&iterm2_pane) {
                    Some(dir) => { iterm2_dir = dir; None }
                    None => Some((StatusCode::CONFLICT, "that iTerm2 pane is closed; reopen the dialog and pick an open one")),
                },
            }
        };
        if let Some((status, why)) = refused {
            tracing::warn!(worker = %name, why, measured = true, n_considered = 1,
                verdict = "iterm2_connect_refused", "an iTerm2 pane was not connected");
            return (status, Json(json!({"error": why}))).into_response();
        }
    }
    let mut dir = requested_work_dir(&s("dir"));
    if dir.is_empty() {
        dir = iterm2_dir;  // the pane's own folder; empty for every other provider
    }
    if dir.is_empty()
        && descriptor.project_dir != amux_core::worker_type::Requirement::Required
    {
        // No project needed: a private scratch dir keeps every cwd reader
        // (transcripts, scope, peek) working without a repo.
        dir = crate::api::chat_worker::default_chat_dir(&name);
    }
    match ensure_work_dir(&dir) {
        WorkDirOutcome::Ok => {}
        WorkDirOutcome::Created => {
            tracing::info!(dir = %dir, "created working directory for new worker");
        }
        WorkDirOutcome::Refused(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response();
        }
    }
    let provider = requested_provider;
    // Provider-shaped model -> env wiring, factored into worker_model_env so the
    // rule is unit-tested (ethos rule 7) instead of re-derived here, and cannot
    // silently drift from the ollama start path that reads it. In short: agent
    // CLIs pin `--model` in CC_FLAGS; ollama's model is CC_MODEL (the start arm
    // reads CC_MODEL and never appends CC_FLAGS); the Claude default model never
    // touches a local-model worker. Before this, an ollama worker created here
    // got CC_FLAGS="--model <claude-default>" and no CC_MODEL, so it silently ran
    // qwen3.8:27b while its row displayed a Claude model and any non-default
    // local model the caller picked was dropped (AMUX-3182).
    let explicit_flags = s("flags");
    let default_model = crate::api::settings::get_default_model(&amux_home());
    let (cc_flags, cc_model, resolved_model) = worker_model_env(
        &provider,
        s("model").trim(),
        explicit_flags.trim(),
        &default_model,
    );
    let mut pairs: Vec<(&str, String)> = vec![("CC_DIR", dir.clone())];
    // Written only when not the default, same convention as CC_PROVIDER.
    if worker_type.as_str() != amux_core::worker_type::WorkerTypeId::CODING {
        pairs.push(("CC_WORKER_TYPE", worker_type.as_str().to_string()));
    }
    // An invited human's author comes from the verified member cookie. The
    // request body and ordinary worker/session headers are caller-controlled,
    // so neither may decide who appears as the worker's creator.
    let creator = super::org::local_member_actor(&headers)
        .map(str::to_string)
        .unwrap_or_else(|| s("creator"));
    if !creator.is_empty() {
        pairs.push(("CC_CREATOR", creator.clone()));
    }
    if provider != "claude" {
        pairs.push(("CC_PROVIDER", provider.clone()));
    }
    if provider == "iterm2" {
        pairs.push((super::iterm2::ENV_KEY, iterm2_pane));
    }
    if !cc_model.is_empty() {
        pairs.push(("CC_MODEL", cc_model.clone()));
    }
    // YOLO AT CREATE TIME. The dashboard previously configured YOLO by
    // PATCHing the env AFTER create and BEFORE start. With autostart the two
    // are one call, so the flag must go into the env file that create writes.
    let yolo = !shell && body
        .get("yolo")
        .map(crate::api::py_truthy)
        .unwrap_or(false);
    let cc_flags = if yolo {
        let yolo_flag = crate::api::session_verbs::provider_yolo_flag_pub(&provider);
        if cc_flags.is_empty() {
            yolo_flag.to_string()
        } else {
            format!("{cc_flags} {yolo_flag}")
        }
    } else {
        cc_flags
    };
    if !cc_flags.is_empty() {
        pairs.push(("CC_FLAGS", cc_flags.clone()));
    }
    // NEW WORKERS START WITH THE BOARD AUTOMATION OFF (owner, 2026-10-08:
    // "for all new workers make sure all of these are disabled by default").
    // Explicit worker-scope zeros, so a group or global default cannot switch
    // them on for a worker that never asked; each toggle can be turned on, or
    // its override removed, from the worker's Board tab. This replaces the old
    // "yolo turns on auto-continue" coupling.
    for (k, v) in NEW_WORKER_AUTOMATION_OFF {
        pairs.push((k, v.to_string()));
    }
    // ISOLATED AT CREATE TIME (owner, 2026-08-27). `CC_ISOLATED` was settable
    // only by hand-editing the env file after the fact, so the one decision
    // that has to be true from the FIRST launch — spawn injects no
    // AMUX_SESSION/AMUX_URL and no --mcp-config for an isolated lane
    // (AMUX-3232) — could not be made at the moment the lane is created. A
    // worker created normally and isolated afterwards has already started with
    // the harness attached.
    //
    // Written only when true: absent means "not isolated", which is what every
    // reader already assumes (`env_flag_on(cfg.get("CC_ISOLATED"))`), so an
    // explicit CC_ISOLATED=0 would add a second spelling of the default.
    if shell || body
        .get("isolated")
        .map(crate::api::py_truthy)
        .unwrap_or(false)
    {
        pairs.push(("CC_ISOLATED", "1".to_string()));
    }
    // Chat is on unless asked otherwise (`chat_on`); `chat: false` creates a
    // worker with it off.
    if shell || body.get("chat").is_some_and(|v| !crate::api::py_truthy(v)) {
        pairs.push(("AMUX_CHAT_COMPANION", "0".to_string()));
    }
    // WORKTREE AT CREATE TIME (AMUX-4911). `worktree: false` is the dialog's
    // unchecked box, and it opts this worker out of group-level workspace
    // isolation (CC_WORKTREE=0). A request that does not mention a worktree
    // (the CLI, the API) writes nothing, so AMUX_WORKSPACE_ISOLATION still
    // applies to it.
    if worktree {
        pairs.push(("CC_WORKTREE", "1".to_string()));
        if !worktree_profile.is_empty() {
            pairs.push(("CC_WORKTREE_PROFILE", worktree_profile.clone()));
        }
    } else if shell || body.get("worktree").and_then(serde_json::Value::as_bool) == Some(false) {
        pairs.push(("CC_WORKTREE", "0".to_string()));
    }
    // ACCEPT tags AS AN ARRAY, which is what the dashboard and API send
    // (AMUX-3114). `s("tags")` only matched a STRING, so `{"tags":["gtm"]}` read
    // "" and the worker was created with NO groups, the same silent drop the
    // PATCH handler was already fixed for.
    let tags = match &spawn {
        SpawnGroups::Inherited(groups) => {
            tracing::info!(creator = spawner.as_deref().unwrap_or(""), worker = %name,
                groups = %groups.join(","), n_considered = groups.len(), measured = true,
                verdict = "spawn_groups_inherited", "a worker's new worker joined its groups");
            groups.join(",")
        }
        SpawnGroups::InheritOff => {
            tracing::info!(creator = spawner.as_deref().unwrap_or(""), worker = %name, measured = true,
                n_considered = 1, verdict = "spawn_groups_inherit_off",
                "AMUX_SPAWN_INHERIT_GROUPS=0 for the creator: its new worker starts in no group");
            String::new()
        }
        _ => requested_tags.clone().unwrap_or_default().join(","),
    };
    if !tags.is_empty() {
        pairs.push(("CC_TAGS", tags.clone()));
    }
    // Who created it, so the lineage is readable in its env file.
    // Not CC_PARENT: that key means a fan-out child to the orchestration,
    // retirement and board-drive code.
    if let Some(c) = spawner.as_deref() {
        pairs.push(("CC_SPAWNED_BY", c.to_string()));
    }
    let desc = s("desc");
    if !desc.is_empty() {
        pairs.push(("CC_DESC", desc));
    }
    // A worker Intent created for one request (owner, 2026-12-16: "Intent ...
    // spins up bespoke workers and then the workers stay alive, creating
    // bloat"): board-drive archives it once its work is done and it has sat
    // idle (board_drive::retire_intent_workers).
    if body.get("retire_when_done").and_then(serde_json::Value::as_bool) == Some(true) {
        pairs.push((crate::runtime_jobs::board_drive::RETIRE_WHEN_DONE_KEY, "1".to_string()));
    }
    let work_title = s("work_title");
    if !work_title.is_empty() {
        pairs.push((crate::api::work::WORK_KEY, "1".to_string()));
        pairs.push((crate::api::work::TITLE_KEY, work_title));
        let work_for = s("work_for");
        if !work_for.is_empty() {
            pairs.push((crate::api::work::FOR_KEY, work_for));
        }
        if let Some(m) = body.get("work_idle_minutes").and_then(serde_json::Value::as_f64) {
            pairs.push((crate::api::work::IDLE_MINUTES_KEY, m.to_string()));
        }
    }
    if let Err(e) = write_env_file(&path, &pairs) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("could not write session env: {e}")})),
        )
            .into_response();
    }
    // The person it is for, proven by this request (attribution.rs). `creator`
    // above is a device name the page typed; it never said who.
    let made = crate::api::attribution::origin();
    crate::api::session_verbs::update_meta(&name, &[("created_by", made.clone())]);
    crate::api::attribution::note(&_state.store, "worker", &name, "created", made["by"].as_str().unwrap_or(""), None).await;
    // The worker now exists on disk; the cached list must not outlive that
    // fact (AMUX-2960). Without this the creator's own next fetch — the
    // dashboard reloading after its Create dialog, the worker-card-counts
    // e2e reloading after seeding — served the PRE-create fleet for up to
    // TTL, and SSE never corrected it (this handler emits no revision
    // event, a residual noted on the card).
    invalidate_sessions_cache();
    // CREATING A WORKER STARTS IT (The owner 2026-09-24: "creating a worker should
    // start it automatically"). Only the dashboard's Create modal followed its
    // create with a /start; the CLI, the API and any other client left a
    // stopped worker behind. Default on for every caller. A client that must
    // configure before launch (the modal sets branch and YOLO first, and
    // starts with the prompt itself) passes "start": false. An iTerm2 pane is
    // attached, never launched.
    // A throwaway AMUX_HOME (a test) would be refused deep inside start after
    // git and tmux work has begun (AMUX-4724), so ask the same guard first and
    // leave the worker stopped, saying why.
    let requested = body.get("start").and_then(serde_json::Value::as_bool).unwrap_or(true)
        && provider != "iterm2";
    // The spawn guard protects the tmux server; a type that runs no terminal
    // has nothing for it to protect.
    let needs_terminal =
        descriptor.terminal != amux_core::worker_type::Requirement::Unsupported;
    let autostart = requested
        && (!needs_terminal || match crate::backend::tmux_health::spawn_allowed_here() {
            Ok(()) => true,
            Err(why) => {
                tracing::info!(session = %name, %why, measured = true, n_considered = 1,
                    verdict = "created_worker_autostart_skipped", "not starting the created worker");
                false
            }
        });
    let prompt = s("prompt");
    // The prompt is the owner's message, so it is RECORDED as well as queued
    // (queue_owner_start_prompt). Queued alone, it left no Messages row and
    // `last_human_ts` 0, so "Last message from me" sank the worker just started.
    let author = crate::api::session_verbs::owner_message_author(&headers);
    if autostart {
        let st = _state.clone();
        let n = name.clone();
        let p = prompt.clone();
        let a = author.clone();
        let open_with_prompt = !p.is_empty() && provider == "claude" && !s("work_title").is_empty();
        tokio::spawn(async move {
            if open_with_prompt {
                let (ok, detail) = crate::api::session_verbs::start_shown("api-create", &st, &n,
                    crate::api::session_verbs::start_with_prompt(&st, &n, &p, &a)).await;
                tracing::info!(session = %n, ok, %detail, measured = true, n_considered = 1, verdict = "work_opened_with_prompt",
                    "a Work terminal was started on its task");
                return;
            }
            if !p.is_empty() {
                // The owner's first instruction. Queued durably before the
                // start, so a failed start keeps it; a failed QUEUE was
                // discarded silently until AMUX-5371 and now says so.
                let (queued, why) = crate::api::session_verbs::queue_owner_start_prompt(
                    &st, &n, &p, &a, "create",
                ).await;
                if !queued {
                    tracing::warn!(session = %n, error = %why, measured = true, n_considered = 1,
                        verdict = "create_prompt_not_queued",
                        "the create-time prompt was not accepted into durable delivery");
                }
            }
            // Retried while tmux is stalled; an ordinary failure still answers at once.
            let (ok, detail) = crate::api::session_verbs::start_shown("api-create", &st, &n,
                crate::api::session_verbs::start_until_tmux_answers("api-create", &st, &n, "")).await;
            if ok {
                tracing::info!(session = %n, measured = true, n_considered = 1,
                    verdict = "created_worker_autostarted", "worker started on create");
            } else {
                tracing::warn!(session = %n, detail = %detail, measured = true, n_considered = 1,
                    verdict = "created_worker_autostart_failed",
                    "worker was created but could not start; it stays stopped with this reason");
            }
        });
    } else if !prompt.is_empty() {
        // NOT STARTING IS NOT A REASON TO DROP THE OWNER'S FIRST INSTRUCTION
        // (AMUX-5371). With start:false, or where spawning is refused, the
        // create-time prompt used to be discarded without a trace; it is held
        // in the same durable queue and delivered at the worker's first start.
        let st = _state.clone();
        let n = name.clone();
        let p = prompt.clone();
        tokio::spawn(async move {
            let (queued, why) = crate::api::session_verbs::queue_owner_start_prompt(
                &st, &n, &p, &author, "create-held",
            ).await;
            if queued {
                tracing::info!(session = %n, measured = true, n_considered = 1,
                    verdict = "create_prompt_held_for_start",
                    "the create-time prompt is queued for the worker's first start");
            } else {
                tracing::warn!(session = %n, error = %why, measured = true, n_considered = 1,
                    verdict = "create_prompt_not_queued",
                    "the create-time prompt was not accepted into durable delivery");
            }
        });
    }
    (
        StatusCode::CREATED,
        Json(json!({
            "ok": true,
            "name": name,
            "dir": dir,
            "provider": provider,
            "worker_type": worker_type,
            "renderer": descriptor.renderer,
            "creator": creator,
            "created_by": crate::api::attribution::made_by(&made, "", ""),
            "running": false,
            "starting": autostart,
            "archived": false,
            // Echo what was actually stored so a dropped or defaulted field is
            // visible in the create response, not only via a later GET
            // (AMUX-3114): flags is the effective CC_FLAGS, model the resolved
            // model ("" = unpinned / ambient default), tags the stored groups.
            "flags": cc_flags,
            "model": resolved_model,
            "tags": tags,
        })),
    )
        .into_response()
}

/// The PYTHON fleet's sessions, from the same sources the Python server
/// reads: ~/.amux/sessions/*.env registry + live tmux state. Read-only —
/// the Rust server OBSERVES the Python fleet during coexistence; managing
/// it stays Python's job until cutover. Without this the dashboard on the
/// Rust port says "no workers yet" while 60+ real sessions run (The owner's
/// first verification finding).
/// Sessions quarantined via blocked-sessions.txt — the Python "archived"
/// flag's source of truth (CC_BLOCKED_SESSIONS, amux-server.py:65).
fn blocked_names(home: &std::path::Path) -> std::collections::BTreeSet<String> {
    std::fs::read_to_string(home.join("blocked-sessions.txt"))
        .map(|t| {
            t.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Test-only fleet suppression. The handler reads `amux_home()` + live tmux at
/// CALL time, so a unit test on a temp DB still merges the machine's real
/// fleet — `legacy_sessions_route_serves_workers…` failed with 117 rows on a
/// box running 116 sessions, and broke every full-suite run (2026-08-09, two
/// lanes hit it). Named deviation: the root fix is capturing home in AppState
/// at startup instead of re-reading env per request (carded); until then this
/// is the only race-free way to keep the unit test's verdict machine-independent.
/// How many live guards are asking for suppression.
///
/// A DEPTH, NOT A BOOL, because cargo runs a binary's tests in PARALLEL and the
/// obvious RAII shape is wrong here. With a bool and a saved previous value:
/// test A stores true (saw false), test B stores true (saw true), A finishes and
/// restores FALSE while B is still running, and B silently loses its
/// suppression mid-assertion. A counter has no such ordering hazard: the flag is
/// on while anyone holds it and off when the last guard drops.
#[cfg(test)]
static SUPPRESS_FLEET_DEPTH: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Hold host-fleet suppression for as long as this value is alive.
///
/// The three call sites used to `store(true)` and never restore, so the flag was
/// a one-way switch: once any of them ran, EVERY later test in that binary
/// inherited suppression without asking for it. The failure that hides is a
/// false green, a test meaning to exercise the fleet path and silently getting a
/// suppressed one (AMUX-4703).
#[cfg(test)]
pub(crate) struct FleetSuppression;

#[cfg(test)]
impl Drop for FleetSuppression {
    fn drop(&mut self) {
        SUPPRESS_FLEET_DEPTH.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Suppress host-fleet reads until the returned guard drops. Bind it
/// (`let _fleet = suppress_fleet_for_test();`), because `let _ =` drops it
/// immediately and suppresses nothing.
#[cfg(test)]
pub(crate) fn suppress_fleet_for_test() -> FleetSuppression {
    SUPPRESS_FLEET_DEPTH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    FleetSuppression
}

#[cfg(test)]
pub(crate) fn fleet_suppressed() -> bool {
    SUPPRESS_FLEET_DEPTH.load(std::sync::atomic::Ordering::SeqCst) > 0
}

/// The owner's messages, oldest first: the source of `last_human_ts` (and of
/// `task_markers`). A const so a test runs the same predicate the list does.
pub(crate) const USER_MESSAGES_SQL: &str = "SELECT session, text, card_id, ts FROM cmd_history \
     WHERE type='user' AND COALESCE(submit_verdict,'') <> 'stuck' \
     ORDER BY ts ASC, id ASC";

/// AMUX-2820 / last_human_ts. The rows are already ordered `ts ASC` by the
/// caller's own query (they double as the source for `task_markers`), so an
/// unconditional overwrite per session is the max: the LAST row seen for a
/// session is its most recent human message. Pure and DB-free specifically so
/// this property is unit-testable without standing up a connection.
pub(crate) fn last_human_ts_from_user_messages(
    rows: &[(String, String, Option<String>, i64)],
) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    for (session, _text, _card_id, ts_ms) in rows {
        out.insert(session.clone(), *ts_ms);
    }
    out
}

/// AMUX-4879 / last_board_change_ts. The age of a lane's most recent board
/// transition, so `status` is never read bare.
///
/// `status` is an INSTANTANEOUS between-turn sample. A lane that closes a card
/// every half hour reads `idle` on most samples and is indistinguishable from
/// one that has not moved a card in thirty hours. That ambiguity has produced
/// the same wrong conclusion twice: The owner reported three fan-out workers as
/// stalled (AMUX-4777) and the lane triaging it repeated the error, before
/// board_change_log showed 43 transitions in the preceding 24h with the most
/// recent 19 minutes earlier.
///
/// `board_change_log` is the authoritative record and already exists; it was
/// simply never joined to the thing a reader looks at.
///
/// Pure and DB-free for the same reason `last_human_ts_from_user_messages`
/// above is: the property is then testable without standing up a connection.
/// Takes the MAX per session rather than the last row seen, because the
/// caller's query is grouped rather than ordered and must not depend on
/// SQLite's row order to be correct.
fn last_board_change_from_rows(rows: &[(String, f64)]) -> BTreeMap<String, f64> {
    let mut out: BTreeMap<String, f64> = BTreeMap::new();
    for (session, at) in rows {
        if session.trim().is_empty() || !at.is_finite() || *at <= 0.0 {
            continue;
        }
        let slot = out.entry(session.clone()).or_insert(*at);
        if *at > *slot {
            *slot = *at;
        }
    }
    out
}

pub(super) fn python_fleet_sessions(signals: &FleetSignals) -> Vec<serde_json::Value> {
    #[cfg(test)]
    if fleet_suppressed() {
        return vec![];
    }
    let home = amux_home();
    let sessions_dir = home.join("sessions");
    let blocked = blocked_names(&home);
    let Ok(entries) = std::fs::read_dir(&sessions_dir) else {
        return vec![];
    };
    let mut out = vec![];
    let landings = crate::api::work::landing_counts(&home);
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("env") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|s| s.to_str()).map(String::from) else {
            continue;
        };
        let env = crate::config::parse_env_file(&path);
        let tmux = format!("amux-{name}");
        // ACW-6: liveness comes from the worker type's execution adapter;
        // the terminal pipeline's answer is the tmux scan.
        let worker_type = crate::api::worker_exec::worker_type_of_env(
            env.get("CC_WORKER_TYPE").map(String::as_str),
        );
        let adapter_running =
            match crate::api::worker_exec::adapter_for(&worker_type).running(&name) {
                crate::api::worker_exec::Dispatch::Handled(r) => r,
                crate::api::worker_exec::Dispatch::Terminal => signals.agent_running(&tmux),
            };
        let is_running = adapter_running;
        // CC_ARCHIVED=1 is Python's session-archive marker (amux-server.py
        // :20346) — blocked-sessions.txt is QUARANTINE, a different thing;
        // conflating them reported 0 archived against a fleet with dozens.
        let archived =
            env.get("CC_ARCHIVED").map(|v| v == "1").unwrap_or(false) || blocked.contains(&name);
        let paused = env.get("CC_PAUSED").map(|v| v == "1").unwrap_or(false);
        // One label rule with the peer-interaction gate (AMUX-4566).
        let lifecycle =
            crate::api::session_verbs::lifecycle_label(archived, paused);
        let flags = env.get("CC_FLAGS").cloned().unwrap_or_default();
        let backend = env
            .get("CC_BACKEND")
            .map(|b| b.trim().to_lowercase())
            .filter(|b| b == "herdr")
            .unwrap_or_else(|| "tmux".into());
        // Python's session_created is the TMUX session's creation time
        // (tinfo["created"], 0 when not running) — not the env file's mtime.
        let session_created = signals.created.get(&tmux).copied().unwrap_or(0);
        // Python's last_activity is meta.last_send falling back to
        // meta.last_started (py:20207-20211) — DELIBERATELY not tmux
        // activity, which updates every snapshot tick and made every lane
        // look equally busy.
        let meta = load_meta(&name);
        let configured_provider = env
            .get("CC_PROVIDER")
            .cloned()
            .unwrap_or_else(|| "claude".into());
        // Written only after a restart/hot switch has positively applied. A
        // provider tag prevents a manual/provider edit from reusing another
        // runtime's model, and the start boundary rejects facts from a prior
        // process life.
        let confirmed_model = confirmed_active_model(&meta, &configured_provider);
        let last_activity = {
            let send = meta["last_send"].as_i64().unwrap_or(0);
            if send != 0 {
                send
            } else {
                meta["last_started"].as_i64().unwrap_or(0)
            }
        };
        let (mut status, status_evidence) = signals.derive_status_explain(&name, is_running);
        // A lane parked on a real picker is WAITING, never idle (AMUX-2834). The
        // derivation above cannot see a picker — it reads self-reports and tmux
        // activity, and a lane at a prompt is producing neither. The sweep in
        // session_verbs stamps this after a pane capture; read it here rather
        // than capturing again, which would be ~113 tmux calls per request.
        // Only overrides a NON-active status: if the lane is genuinely
        // generating, that is the more urgent truth and the picker reading is
        // stale by definition.
        if is_running
            && matches!(status.as_str(), "idle" | "waiting")
            && meta["input_required_since"].as_i64().unwrap_or(0) > 0
        {
            status = "waiting".to_string();
        }
        // A TURN THAT ENDED ON AN API ERROR is `api_error`, not idle (owner,
        // 2026-09-24: "The response stopped arriving" read idle). The sweep
        // stamps it from the conversation's own error record.
        if is_running
            && matches!(status.as_str(), "idle" | "waiting")
            && meta["api_error_since"].as_i64().unwrap_or(0) > 0
        {
            status = "api_error".to_string();
        }
        // STUCK COMPOSER (AMUX-2904): genuinely TYPED text sits under `❯`
        // with no live turn and no live agents — an Enter that never landed,
        // or a human's committed-but-unsubmitted command. Same shape as the
        // picker above: blocked on a human, the opposite of idle. The sweep
        // stamps it (through composer_state's dim-vs-typed discrimination —
        // NOT a stripped read of the ❯ line, which is the 2026-08-09
        // 13-lane false positive); here it becomes the state the fleet list
        // shows. Ghost-rescue auto-submits the amux-prefixed subset; this
        // surfaces the rest instead of deciding for a human.
        if is_running
            && matches!(status.as_str(), "idle" | "waiting")
            && meta["composer_stuck_since"].as_i64().unwrap_or(0) > 0
        {
            status = "waiting".to_string();
        }
        let cross_group = crate::api::session_verbs::cross_group_allow_resolution_in(
            &crate::config::amux_home(),
            &name,
        );
        let worktree_path = crate::fanout_workspace::load(&home, &name)
            .map(|workspace| std::path::PathBuf::from(workspace.path))
            .unwrap_or_else(|| {
                let dir = env.get("CC_DIR").map(|s| s.as_str()).unwrap_or("");
                let new_loc = std::path::Path::new(dir).join(".worktrees").join(&name);
                if new_loc.exists() {
                    new_loc
                } else {
                    home.join("worktrees").join(&name)
                }
            });
        let projection = status_evidence["projection"].clone();
        note_telemetry_transition(&name, projection["telemetry"]["health"].as_str().unwrap_or(""),
            projection["telemetry"]["reason"].as_str().unwrap_or(""));
        out.push(json!({
            "status_evidence": {
                "source": status_evidence["decided_by"],
                "report": status_evidence["report"],
                "observed_at": signals.now,
                "running": is_running
            },
            "archived": archived,
            "lifecycle": lifecycle,
            // Why a `waiting` lane is waiting, and proof a lane is genuinely
            // busy: the dashboard renders both — a status with no visible
            // reason is a status nobody can act on (ethos rule 4).
            // Only while the lane runs: a stopped lane has no composer, and its
            // last stamp read as stuck text for 43 and 89 days (mxp-gs12
            // "/exit", lifecycle-haiku-r3-0915 a shell job line; 12-13).
            "composer_stuck_since": if is_running { meta["composer_stuck_since"].as_i64().unwrap_or(0) } else { 0 },
            "composer_preview": if is_running { meta["composer_preview"].as_str().unwrap_or("") } else { "" },
            "agents_working": signals.subagents_working(&name),
            // Published so the toggle can render its CURRENT state instead of
            // guessing, and so a value supplied by a group or global layer shows
            // as on rather than as an unset worker key (AMUX-4055).
            "auto_drain_backlog": crate::runtime_jobs::board_drive::dispatch_backlog_when_idle(&name),
            "board_decompose": crate::api::board_lifecycle::enabled(&name),
            "board_force_adherence": crate::api::board_lifecycle::force_adherence(&name),
            // Whether amux uses the board for this worker at all: the same
            // predicate every board gate enforces. The worker page's switch
            // reads this, so Off on screen always means unused (2026-10-31).
            "board_used": !crate::api::board_lifecycle::no_board(&name),
            "auto_drain_backlog_own": env.contains_key(crate::runtime_jobs::board_drive::DISPATCH_BACKLOG_KEY),
            // AMUX-3048: the raw event-driven count behind agents_working, so a
            // LEAKED count (a lost SubagentStop pinning a lane "working") is
            // diagnosable rather than hidden — null on a hookless/mtime-only lane.
            "subagents_live": signals.reported_subagent_count(&name),
            "subagent_live_ids": signals.reported_subagent_ids(&name),
            // The lightning button's state derives from THIS field in the
            // SPA (isYolo checks flags for the provider's skip-permissions
            // flag) — a card without flags renders the wrong YOLO badge
            // (owner: "the lightning button isn't correct").
            "flags": flags,
            // The YOLO badge's source of truth, computed by the SAME function the
            // toggle acts on (`session_verbs::yolo_enabled`). The SPA previously
            // derived this itself as `flags.includes(...) || !!s.auto_continue`,
            // but `auto_continue` below is `standing_orders_on`, which is
            // DEFAULT-ON — so lanes with no skip-permissions flag rendered a YOLO
            // badge and users trusted a worker not to stop for approval when it
            // would. Ship the verdict, not the ingredients.
            "yolo": crate::api::session_verbs::yolo_enabled(
                &flags,
                env.get("CC_AUTO_CONTINUE").map(|v| v.as_str()),
            ),
            "creator": env.get("CC_CREATOR").cloned().unwrap_or_default(),
            "backend": backend,
            // Same predicate as board_drive's nudge gate — the view must not
            // disagree with the mechanism it describes. That means the SCOPED
            // one (AMUX-2930): reading the worker env alone reported
            // auto_continue=true for a lane whose group or global env had
            // turned standing orders off, so the card said "on" while the
            // nudger said "off". `standing_orders` is the master switch's own
            // state, exposed so the SPA can show WHY a lane is quiet without
            // re-deriving the layering.
            "auto_continue": crate::api::session_verbs::board_continue_on(&name),
            "auto_continue_own": env.contains_key(crate::api::session_verbs::BOARD_CONTINUE_KEY) || env.contains_key("CC_AUTO_CONTINUE"),
            "auto_pickup": crate::api::session_verbs::standing_orders_on(&name, "CC_AUTO_PICKUP"),
            "auto_pickup_own": env.contains_key("CC_AUTO_PICKUP"),
            "standing_orders": crate::api::session_verbs::standing_orders_on(&name, "CC_STANDING_ORDERS"),
            "standing_orders_own": env.contains_key("CC_STANDING_ORDERS"),
            // Standing authorization for worker-originated external email.
            // This uses the SAME scoped predicate the send/reply gate reads, so
            // the Configurations control cannot disagree with the next send.
            "external_email_allowed": crate::api::email_approval::external_email_allowed(
                &crate::config::amux_home(), &name,
            ),
            "external_email_allowed_own": env.contains_key("AMUX_EMAIL_EXTERNAL_ALLOW"),
            "worktree": env.get("CC_WORKTREE").cloned().unwrap_or_default(),
            "worktree_repo": env.get("CC_WORKTREE_REPO").cloned().unwrap_or_default(),
            "worktree_active": worktree_path.join(".git").exists(),
            "worktree_path": worktree_path.to_string_lossy(),
            "worktree_integration": crate::fanout_workspace::integration_status(&home, &name),
            "ephemeral": env.get("CC_EPHEMERAL").map(|v| v == "1").unwrap_or(false),
            "ephemeral_parent": env.get("CC_PARENT").cloned().unwrap_or_default(),
            "orchestrator": env.get("CC_ORCHESTRATOR").is_some_and(|v| v == "1"),
            "mcp": env.get("CC_MCP").cloned().unwrap_or_default(),
            "session_created": session_created,
            "last_activity": last_activity,
            // Scanner-internal state the Python server holds in memory with
            // no durable trace (rate/credit limits, the model detector) stays a
            // correct-TYPED honest empty (Invariant 20: never invent). `status`
            // is no longer in that set — it derives above from stores the Python
            // scanner itself persists.
            "active_model": confirmed_model,
            "model_source": if confirmed_model.is_empty() { "" } else { "confirmed-switch" },
            // api_error IS computed now (The owner 2026-08-18) — it is exactly the
            // `api_error` status derived above, exposed as a side boolean so a
            // log sweep / autofix can find a 5xx-stuck lane without re-deriving
            // the status string (the ethos-rule-4 lesson from `credit_limited`:
            // a condition whose own field says `false` is invisible to every
            // consumer). code/count stay honest empties — the tail scrape
            // proves a 5xx is PRESENT, not which one or how many times.
            "api_error": status == "api_error",
            "api_error_code": meta["api_error_code"].as_str().unwrap_or(""),
            "api_error_count": 0,
            // COMPUTED, NOT HARDCODED (AMUX-2820). These were literal `false`
            // and `0`, with a comment calling them "a correct-TYPED honest
            // empty (Invariant 20: never invent)". That was right at cutover
            // and became a lie by omission the moment nothing filled them:
            // `false` and "not computed" are byte-identical over JSON, so every
            // consumer read a lane parked on Claude Code's rate-limit menu as
            // HEALTHY. mvs-infra sat there with two of the owner's messages queued
            // behind it and /api/sessions reported status=idle,
            // credit_limited=false the whole time. Nothing downstream — not the
            // log sweep, not autofix, not the invariants monitor — could see a
            // condition its own field says is absent (ethos rule 4).
            //
            // The writer is the rate-limit detector in session_verbs, which
            // stamps meta when it sees the menu and clears it when it answers.
            // Read from meta because THIS LOOP ALREADY LOADS IT — computing it
            // here from a pane capture would cost ~113 tmux calls per request.
            "credit_limited": is_running && meta["rate_limited_since"].as_i64().unwrap_or(0) > 0
                && meta["rate_limited_by"].as_str() != Some("auto-resume"),
            "credit_limit_model": meta["rate_limited_model"].as_str().unwrap_or(""),
            "credit_limited_since": meta["rate_limited_since"].as_i64().unwrap_or(0),
            "rate_limit_banner": meta["rate_limited_since"].as_i64().unwrap_or(0) > 0,
            "rate_limit_weekly": meta["rate_limited_weekly"].as_bool().unwrap_or(false),
            "rate_limited_until": meta["rate_limited_until"].as_i64().unwrap_or(0),
            "last_human_ts": 0,
            // Set when the lane is blocked on a permission prompt (prompt_block);
            // the first sighting dates it.
            "waiting_since": status_evidence["permission_prompt"]["since"].as_f64().map(|s| s as i64).unwrap_or(0),
            "self_report": serde_json::Value::Null,
            // Filled from the shared steering_queue table in build_array —
            // Python's card shape (py:20373), entries {id,text,queued_at,guard}.
            "steering": [],
            "tokens": {"input": 0, "output": 0, "total": 0},
            "preview_lines": [],
            "task_source": "",
            "task_override": "",
            "task_override_updated": 0,
            "task_time": 0,
            "task_updated": 0,
            "task_board_id": "",
            // The client treats an unmeasured verdict as synchronizing, never
            // as a licence to display WORKING beside a generic description.
            // The reconciliation below replaces this on every successful list
            // build; its presence also makes an old/incomplete snapshot honest.
            "runtime_board": {
                "measured": false,
                "status": "unmeasured",
                "verdict": "unmeasured",
                "card_id": serde_json::Value::Null,
                "card_count": 0,
                "n_considered": 0,
                "card_live": false,
                "violation": false,
            },
            "task_board_age": 0,
            "sched_on": 0,
            "sched_off": 0,
            "name": name,
            // Rate-limit IS a status (owner, 2026-08-16: "capture workers rate
            // limit as a status"). A lane blocked on a provider usage limit must be
            // distinguishable in the fleet view, not hidden behind idle/waiting with
            // only the side boolean `credit_limited` two lines down. Derives from the
            // same meta stamp the rate_limit_sweep now keeps set for the whole
            // blocked window (menu OR post-menu banner).
            "status": if is_running && meta["rate_limited_since"].as_i64().unwrap_or(0) > 0 {
                json!("rate_limited")
            } else {
                json!(status.clone())
            },
            "running": is_running,
            "provider": configured_provider,
            "model": env.get("CC_MODEL").cloned().unwrap_or_default(),
            "dir": env.get("CC_DIR").cloned().unwrap_or_default(),
            "preview": "",
            "task_name": "",
            "desc": env.get("CC_DESC").cloned().unwrap_or_default(),
            // Who last wrote the description, what it replaced and whether
            // the automatic refresh may change it (runtime_jobs::desc_refresh).
            "desc_meta": {
                "by": env.get("CC_DESC_BY").cloned().unwrap_or_default(),
                "prev": env.get("CC_DESC_PREV").cloned().unwrap_or_default(),
                "at": env.get("CC_DESC_AT").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0),
                "locked": env.get("CC_DESC_LOCK").map(|v| v == "1").unwrap_or(false),
            },
            // TRIMMED, matching Python's t.strip(): CC_TAGS="mvs, gtm"
            // otherwise yields " gtm" beside "gtm" — TWO gtm groups in the
            // UI (The owner's finding).
            "tags": env.get("CC_TAGS").map(|t| t.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect::<Vec<_>>()).unwrap_or_default(),
            "pinned": env.get("CC_PINNED").map(|v| v == "1").unwrap_or(false),
            // ISOLATED (AMUX-3232): a raw agent (tmux + the CLI, no amux
            // harness). The OWNER dashboard reads this to show the toggle state /
            // badge; the peer-facing list strips these entries entirely in
            // list_sessions_legacy (a peer must not even see it exists).
            "isolated": env.get("CC_ISOLATED").map(|v| v == "1").unwrap_or(false),
            // SPANS GROUPS (AMUX-4015 / AMUX-4016): may this worker send across
            // group boundaries with no per-message approval.
            //
            // Nonempty global/group/worker allow-lists compose; an explicit
            // empty lower layer is the visible deny/reset. The gate and both
            // worker config routes use this exact resolution object too.
            //
            // `_own` says whether the WORKER's own file sets it, so the UI can
            // tell "this worker" from "inherited" and can refuse to offer a
            // local switch-off for something it did not set locally.
            "spans_groups": false,
            "spans_groups_value": "",
            "spans_groups_source": "shared-group-only",
            "spans_groups_reason": "Worker messages must stay within a shared group. Owner input remains permitted.",
            "spans_groups_explicit_deny": cross_group.explicit_deny,
            "spans_groups_own": cross_group.worker_defined,
            "steering_queue": [],
            // WAS THE LITERAL `"python"` FOR EVERY SESSION (AMUX-4943). It
            // reported python for 164 of 164 lanes and would have reported the
            // same if every one were herdr-backed, so a count taken from it
            // measured the field rather than the fleet — and it named a server
            // that was deleted at 792ce1f. Now the resolved backend, through
            // the SAME function the four herdr branch points act on, so the
            // field cannot drift from the behaviour it describes.
            "managed_by": crate::api::session_verbs::backend_from(
                env.get("CC_BACKEND").map(String::as_str),
            ),
        }));
        // Set here: the literal above is at the macro's recursion limit.
        if let Some(row) = out.last_mut() {
            row["lifecycle_pending"] = json!(crate::api::lifecycle_turns::pending(&name));
        }
        // Set apart from the literal above: that macro is at its recursion limit.
        if let Some(row) = out.last_mut() {
            row["model_confirmed_at"] = if confirmed_model.is_empty() { serde_json::Value::Null } else { meta["active_model_confirmed_at"].clone() };
            row["model_change"] = meta[crate::api::session_verbs::MODEL_CHANGE_KEY].clone();
            // Whether the board may type into this worker (start, nudge,
            // remind). Off by default since 2026-11-03, which leaves pickup,
            // continue and drain inert; the Board tab warns when they are on.
            row["board_steers"] = serde_json::Value::Bool(crate::api::board_lifecycle::board_steers(&name));
        }
        // The worker's Claude Code /goal, measured or why not (the same
        // goal_status record the goal keeper reads). Set after the literal:
        // the json! above is at the macro recursion limit.
        if let Some(row) = out.last_mut() {
            row["goal"] = if configured_provider == "claude" { crate::runtime_jobs::goal_keeper::goal_payload(&name) } else { serde_json::Value::Null };
        }
        // The worker page's Chat tab (AMUX-5350): on unless switched off; the
        // companion chat worker names the worker it talks about. Set here, not
        // in the literal above, which is at json!'s recursion limit.
        if let Some(v) = out.last_mut() {
            v["peers"] = json!(env.get("CC_PEERS").map(|t| t.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect::<Vec<_>>()).unwrap_or_default());
            v["chat_companion"] = json!(chat_on(env.get("AMUX_CHAT_COMPANION").map(String::as_str), env.get("CC_COMPANION_OF").map(String::as_str)));
            v["companion_of"] = json!(env.get("CC_COMPANION_OF").cloned().unwrap_or_default());
            // Sparse worktree profile (AMUX-5341); empty = the repo's default.
            v["worktree_profile"] = json!(env.get("CC_WORKTREE_PROFILE").cloned().unwrap_or_default());
        }
        // The projection is set outside the literal above, which is at the
        // json! macro's recursion limit.
        if let Some(last) = out.last_mut() {
            last["agent_state"] = projection["agent_state"].clone();
            last["turn_state"] = projection["turn_state"].clone();
            last["activity"] = projection["activity"].clone();
            last["background_jobs"] = projection["background_jobs"].clone();
            last["background_jobs_total"] = projection["background_jobs_total"].clone();
            last["background_jobs_running"] = projection["background_jobs_running"].clone();
            last["idle_reason"] = projection["idle_reason"].clone();
            last["status_authority"] = projection["authority"].clone();
            last["telemetry"] = projection["telemetry"].clone();
            last["last_progress_at"] = projection["last_progress_at"].clone();
            last["status_evidence"]["projection"] = projection;
        }
        // Outside the literal above, which sits at json!'s recursion limit.
        if let Some(row) = out.last_mut() {
            row["created_by"] = crate::api::attribution::made_by(&meta["created_by"],
                env.get("CC_CREATOR").map(|v| v.as_str()).unwrap_or(""), env.get("CC_SPAWNED_BY").map(|v| v.as_str()).unwrap_or(""));
            row["work"] = json!(env.get(crate::api::work::WORK_KEY).is_some_and(|v| v == "1"));
            row["work_title"] = json!(env.get(crate::api::work::TITLE_KEY).cloned().unwrap_or_default());
            // Its detached lands in flight, and the step they are on. Every worker has this
            // (owner, 2026-12-26), so an idle one whose change is merging says so.
            let landing = landings.get(name.as_str()).copied().unwrap_or(0);
            row["landing"] = json!(landing);
            if landing > 0 {
                row["landing_step"] = crate::api::work::landing_step(&crate::config::amux_home(), &name);
            }
            // Where its work is, from the one record of it (api/pipeline_runs.rs).
            row["pipeline"] = crate::api::pipeline_runs::summary_of(&name);
            if row["work"] == json!(true) {
                // Minutes idle before it closes, where a limit is set; 0 never does.
                row["work_idle_minutes"] = json!(crate::api::work::idle_minutes(&name));
            }
            if row["work"] == json!(true) && row["running"] != json!(true) {
                // Why its last start failed; empty once one works.
                row["start_error"] = crate::api::session_verbs::load_meta(&name).get("start_error").cloned().unwrap_or(json!(""));
            }
            row["work_for"] = json!(env.get(crate::api::work::FOR_KEY).cloned().unwrap_or_default());
            row["worker_type"] = json!(worker_type);
            row["renderer"] = json!(worker_type.descriptor().renderer);
            // Why a stopped worker is stopped: amux's idle stop (it wakes on a
            // message), or a start that failed and said why.
            row["idle_stopped_at"] = if is_running { json!(0) } else { json!(meta["idle_stopped_at"].as_i64().unwrap_or(0)) };
            row["idle_stop_reason"] = if is_running { serde_json::Value::Null } else { meta["idle_stop_reason"].clone() };
            row["start_failure"] = if is_running { serde_json::Value::Null } else { meta["start_failure"].clone() };
            row["auto_continue_raw"] = json!(crate::api::session_verbs::auto_continue_on(
                crate::api::session_verbs::scoped_setting_in(&home, &name, crate::api::session_verbs::BOARD_CONTINUE_KEY)
                    .or_else(|| crate::api::session_verbs::scoped_setting_in(&home, &name, "CC_AUTO_CONTINUE")).as_deref()));
            row["auto_pickup_raw"] = json!(crate::api::session_verbs::auto_continue_on(
                crate::api::session_verbs::scoped_setting_in(&home, &name, "CC_AUTO_PICKUP").as_deref()));
            row["standing_orders_raw"] = json!(crate::api::session_verbs::auto_continue_on(
                crate::api::session_verbs::scoped_setting_in(&home, &name, "CC_STANDING_ORDERS").as_deref()));
        }
    }
    out
}

/// pub(crate): session_verbs' bare GET /api/sessions/{name} serves ONE
/// record from the SAME array (py:74892 — the natural URL answers the
/// natural shape).
fn steering_with_transport(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<BTreeMap<String, Vec<Value>>> {
    let mut steering: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut stmt = conn.prepare(
        "SELECT id, session, text, queued_at, COALESCE(guard,''),
        (SELECT substr(msg_id,7) FROM send_dedup d WHERE d.session=steering_queue.session
          AND d.receipt_id=steering_queue.id AND d.msg_id LIKE 'steer:%' LIMIT 1),
        COALESCE(deliver_at,0)
        FROM steering_queue ORDER BY queued_at ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, f64>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, f64>(6)?,
        ))
    })?;
    for row in rows {
        let (id, session, text, queued_at, guard, transport_id, deliver_at) = row?;
        let system = crate::api::session_verbs::steer_guard_is_system(&guard);
        steering
            .entry(session)
            .or_default()
            .push(json!({"id":id,"text":text,"queued_at":queued_at,
            "guard":guard,"system":system,"transport_id":transport_id,
            "deliver_at":(deliver_at > 0.0).then_some(deliver_at)}));
    }
    Ok(steering)
}

/// The current branch, read from `.git/HEAD` instead of asking git.
///
/// AMUX-4778: the sessions build spent ~2.4s of every cold rebuild running
/// `git rev-parse --abbrev-ref HEAD` once per distinct checkout, 12 at a time,
/// across ~107 directories. `rev-parse` in the common case reads exactly this
/// file, so the subprocess is the entire cost.
///
/// Measured against `git rev-parse --abbrev-ref HEAD` on all 100 real session
/// directories on this box: AGREED 100 of 100, at 0.031 ms per directory
/// against 37.4 ms for the subprocess (3.1 ms total against 3.74 s).
///
/// Handles the three shapes that made a naive `<dir>/.git/HEAD` read wrong when
/// I first tried it (it agreed on only 21 of 100):
///   - a SUBDIRECTORY of a checkout has no `.git`; git walks up, so this does;
///   - a worktree or submodule has `.git` as a FILE holding `gitdir: <path>`,
///     which may be relative;
///   - a DETACHED head holds a raw sha, and `rev-parse --abbrev-ref` answers
///     the literal "HEAD" for it, so that is what this returns.
///
/// Returns None when it cannot answer, and the caller then pays for git. A
/// wrong branch is worse than a slow one.
fn branch_from_head_file(dir: &str) -> Option<String> {
    let mut cur = std::path::Path::new(dir).to_path_buf();
    loop {
        let dot = cur.join(".git");
        if dot.exists() {
            let gitdir = if dot.is_file() {
                let txt = std::fs::read_to_string(&dot).ok()?;
                let rest = txt.trim().strip_prefix("gitdir:")?.trim().to_string();
                let p = std::path::PathBuf::from(&rest);
                if p.is_absolute() {
                    p
                } else {
                    cur.join(p)
                }
            } else {
                dot
            };
            let head = std::fs::read_to_string(gitdir.join("HEAD")).ok()?;
            let head = head.trim();
            return Some(match head.strip_prefix("ref: refs/heads/") {
                Some(b) => b.to_string(),
                // Detached: `--abbrev-ref` prints HEAD, not the sha.
                None => "HEAD".to_string(),
            });
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn build_array(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<serde_json::Value>> {
    let mut signals = FleetSignals::load(conn);
    // Before any status is derived: the pane is the only signal that can
    // contradict a self-report, and a report that nothing can contradict is
    // what shipped a working lane as `idle` for 1076s (AMUX-2646).
    signals.capture_panes();
    let signals = signals;
    let mut stmt = conn.prepare(
        "SELECT w.display_name, w.state, w.provider, w.model, w.cwd,
                (SELECT COUNT(*) FROM _amux_sessions s
                 WHERE s.worker_id = w.id AND s.ended_at IS NULL) AS live,
                w.lifecycle, w.worker_type
         FROM _amux_workers w
         WHERE w.lifecycle != 'deleted'
         ORDER BY w.display_name",
    )?;
    let rows = stmt.query_map([], |r| {
        let name: String = r.get(0)?;
        let state_json: String = r.get(1)?;
        let provider: String = r.get(2)?;
        let model: Option<String> = r.get(3)?;
        let cwd: String = r.get(4)?;
        let live: i64 = r.get(5)?;
        let lifecycle: String = r
            .get::<_, Option<String>>(6)?
            .unwrap_or_else(|| "active".into());
        let archived = lifecycle == "archived";
        let worker_type = amux_core::worker_type::WorkerTypeId::new(r.get::<_, String>(7)?);
        Ok(json!({
            // The Python list's load-bearing fields; ones the Rust side
            // cannot honestly fill yet are present-and-empty, NOT omitted —
            // the SPA indexes into them.
            "name": name,
            "status": python_status(&state_json),
            "running": live > 0,
            "archived": archived,
            "lifecycle": lifecycle,
            // A pause or resume still running, for every device, not only the one
            // that pressed it.
            "lifecycle_pending": crate::api::lifecycle_turns::pending(&name),
            "provider": provider,
            "goal": if provider == "claude" { crate::runtime_jobs::goal_keeper::goal_payload(&name) } else { serde_json::Value::Null },
            "worker_type": worker_type,
            "renderer": worker_type.descriptor().renderer,
            "model": model.unwrap_or_default(),
            "dir": cwd,
            "preview": "",
            "preview_lines": [],
            "task_name": "",
            "task_source": "",
            "task_override": "",
            "task_override_updated": 0,
            "task_board_id": "",
            "runtime_board": {
                "measured": false,
                "status": "unmeasured",
                "verdict": "unmeasured",
                "card_id": serde_json::Value::Null,
                "card_count": 0,
                "n_considered": 0,
                "card_live": false,
                "violation": false,
            },
            "task_updated": 0,
            "task_board_age": 0,
            "last_activity": 0,
            "pinned": false,
            "desc": "",
            "tags": [],
            "steering_queue": [],
        }))
    })?;
    let mut out: Vec<serde_json::Value> = rows.collect::<Result<_, _>>()?;
    // The Python fleet rides alongside Rust-managed workers, deduped by
    // name (a name registered in BOTH belongs to the Rust row — it carries
    // real state).
    let rust_names: std::collections::BTreeSet<String> = out
        .iter()
        .filter_map(|v| v["name"].as_str().map(|s| s.to_lowercase()))
        .collect();
    for mut s in python_fleet_sessions(&signals) {
        if let Some(n) = s["name"].as_str().map(str::to_string) {
            if !rust_names.contains(&n.to_lowercase()) {
                // Home says when a terminal finished; last_activity is only when it was last sent something.
                if s["work"] == json!(true) {
                    s["work_ended_at"] = json!(crate::api::work::turn_ended_at(&crate::api::native_status::history(conn, &n)));
                }
                out.push(s);
            }
        }
    }
    // Board linkage per card, Python's exact query + precedence
    // (py:20187-20197, 20348-20365): ORDER BY updated ASC with dict
    // overwrite so the NEWEST-touched doing card wins (the 2026-07-22
    // wrong-task bug), then board-if-fresh(24h) -> meta task_summary ->
    // stale board title -> CC_DESC.
    {
        let mut stmt = conn.prepare(
            "SELECT session, id, title, COALESCE(updated, 0) FROM issues
             WHERE status = 'doing' AND deleted IS NULL AND session IS NOT NULL
               AND COALESCE(archived, 0) = 0
             ORDER BY updated ASC",
        )?;
        let mut doing: BTreeMap<String, (String, String, i64)> = BTreeMap::new();
        let mut doing_by_id: BTreeMap<String, (String, String, i64)> = BTreeMap::new();
        let mut doing_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut blocked_doing_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut epic_doing_counts: BTreeMap<String, usize> = BTreeMap::new();
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })? {
            let (sess, id, title, updated) = row?;
            let issue = crate::db::board_store::get_issue(conn, &id)?;
            // Decomposition keeps the parent epic Doing while its children run.
            // Like board-drive's WIP/resume selection, runtime attribution must
            // treat that container as context, not a competing execution claim.
            // Standing watches and tripwires are the same: a lane parks one in
            // Doing for days (amux-helper's harness check, 2026-10-04), and as a
            // claim it made every later card "conflicting" for as long as it
            // lived. Same dormant set as board::frontier_exclusion.
            if issue
                .as_ref()
                .is_some_and(|row| matches!(row.item_type.as_str(), "epic" | "watch" | "tripwire"))
            {
                *epic_doing_counts.entry(sess).or_default() += 1;
                continue;
            }
            let blocked = issue.is_some_and(|issue| {
                !crate::runtime_jobs::board_drive::doing_is_unblocked(conn, &issue)
            });
            if blocked {
                *blocked_doing_counts.entry(sess).or_default() += 1;
                continue;
            }
            *doing_counts.entry(sess.clone()).or_default() += 1;
            doing_by_id.insert(id.clone(), (sess.clone(), title.clone(), updated));
            doing.insert(sess, (id, title, updated));
        }

        // Exact runtime attribution is a causal fact, not "whichever doing
        // card was edited last". A directly delivered human prompt is linked
        // atomically through cmd_history.card_id; manual/automatic pickup emits
        // task.claimed. Keep the whole causal timeline: a newer cardless
        // control prompt is not a release of a still-live claimed card.
        let mut task_markers: BTreeMap<String, Vec<TaskMarker>> = BTreeMap::new();

        // Collected once rather than consumed as a cursor, so the SAME rows
        // feed both `task_markers` below and `last_human_ts` (AMUX-2820's own
        // lesson, missed by this field: `last_human_ts` was a literal `0` for
        // every session, a correct-typed empty that became a lie the moment
        // nothing filled it). app.js's "messages from a person" sort
        // (_humanSortSessions) reads it to tell a lane you last messaged an
        // hour ago from one you have never messaged; a hardcoded 0 made every
        // session read as the latter.
        let user_msgs: Vec<(String, String, Option<String>, i64)> = if let Ok(mut messages) = conn
            .prepare(USER_MESSAGES_SQL) {
            let rows = messages.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            vec![]
        };
        let last_human_ts = last_human_ts_from_user_messages(&user_msgs);
        // AMUX-4879. One grouped query for the whole fleet, not one per lane:
        // this runs on every /api/sessions poll. `changed_at` is FLOAT SECONDS
        // here, unlike `cmd_history.ts` which is milliseconds, so it is passed
        // through unscaled.
        let last_board_change = {
            let rows: Vec<(String, f64)> = conn
                .prepare(
                    "SELECT changed_by, MAX(changed_at) FROM board_change_log \
                     WHERE changed_by IS NOT NULL AND changed_by != '' GROUP BY changed_by",
                )
                .and_then(|mut stmt| {
                    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))
                        .map(|rows| rows.flatten().collect())
                })
                .unwrap_or_default();
            last_board_change_from_rows(&rows)
        };
        // session -> (card, ts) of the lane's latest successful write to its OWN
        // card that is now done or verified (see apply_verifying). Read from the
        // request log because it records the real WRITER: board_change_log's
        // changed_by is the card's owner (NEW.session), and its trigger fires
        // only on status/title changes, so a lane shepherding a done card by
        // desc_append and evidence never showed up (gs12-planes on GP-197,
        // 2026-10-05). The family filter keeps this on idx_reqlog_family_ts:
        // 17 ms over two hours, against 2 s scanning by ts alone.
        let verifying_writes: BTreeMap<String, (String, f64)> = conn
            .prepare(
                "WITH w AS ( \
                   SELECT r.amux_session AS lane, \
                          CASE WHEN instr(substr(r.path, 12), '/') > 0 \
                               THEN substr(r.path, 12, instr(substr(r.path, 12), '/') - 1) \
                               ELSE substr(r.path, 12) END AS card, \
                          r.ts AS ts \
                   FROM _amux_request_log r \
                   WHERE r.family = '/api/board' AND r.ts >= ?1 \
                     AND r.method IN ('PATCH','POST') AND r.status BETWEEN 200 AND 299 \
                     AND r.path LIKE '/api/board/%' \
                     AND r.amux_session IS NOT NULL AND r.amux_session != '') \
                 SELECT w.lane, w.card, MAX(w.ts) FROM w \
                 JOIN issues i ON i.id = w.card AND i.session = w.lane \
                 WHERE i.status IN ('done','verified') \
                 GROUP BY w.lane",
            )
            .and_then(|mut stmt| {
                stmt.query_map([signals.now - VERIFYING_WINDOW_S], |r| {
                    Ok((r.get::<_, String>(0)?, (r.get::<_, String>(1)?, r.get::<_, f64>(2)?)))
                })
                .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_else(|error| {
                tracing::warn!(target: "amux::sessions", %error, measured = false, n_considered = 0,
                    verdict = "verifying_writes_unmeasured",
                    "verification attribution query failed; lanes verifying their own cards read unattributed");
                BTreeMap::new()
            });
        {
            for (session, text, card_id, ts_ms) in user_msgs {
                let card_id = card_id.filter(|id| !id.trim().is_empty());
                let cardless = card_id.is_none()
                    && (amux_core::board::title_from_prompt(&text).is_none()
                        || amux_core::board::is_informational_query(&text));
                if card_id.is_some() || cardless {
                    task_markers.entry(session).or_default().push((
                        ts_ms as f64 / 1000.0,
                        card_id,
                        cardless,
                        if cardless {
                            "cardless-prompt"
                        } else {
                            "message-card"
                        }
                        .into(),
                    ));
                }
            }
        }
        if let Ok(mut events) = conn.prepare(
            "SELECT session, type, data, ts FROM session_events \
             WHERE type IN ('task.claimed','task.cardless') ORDER BY ts ASC, id ASC",
        ) {
            let rows = events.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, f64>(3)?,
                ))
            })?;
            for row in rows {
                let (session, kind, data, ts) = row?;
                let parsed = data
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                    .unwrap_or(serde_json::Value::Null);
                let card_id = parsed["issue"]
                    .as_str()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
                let cardless = kind == "task.cardless" && cardless_event_allowed(&parsed);
                if kind == "task.cardless" && !cardless {
                    continue;
                }
                if card_id.is_some() || cardless {
                    task_markers
                        .entry(session)
                        .or_default()
                        .push((ts, card_id, cardless, kind));
                }
            }
        }
        let now = signals.now as i64;
        for v in out.iter_mut() {
            let Some(name) = v["name"].as_str().map(String::from) else {
                continue;
            };
            if v["isolated"].as_bool() == Some(true) {
                // Raw CLI status must not be rewritten by historical board claims.
                // The task label is Claude Code's own ai-title, then a generated
                // summary, then the role description — never the owner's last
                // message (owner, 2026-10-17: "task name is Claude Code/LLM
                // generated tasks NOT messages").
                let meta = load_meta(&name);
                let generated = meta["task_summary"].as_str().unwrap_or("").to_string();
                let generated_ts = meta["task_summary_ts"].as_i64().unwrap_or(0);
                let generated_fresh = !generated.is_empty()
                    && generated_ts > 0
                    && now - generated_ts <= 86400
                    && task_title_is_generated(meta.get("task_summary_source").and_then(|v| v.as_str()));
                if let Some(t) = claude_ai_title(&name, signals.reports.get(&name)) {
                    v["task_name"] = json!(t);
                    v["task_source"] = json!("claude_title");
                } else if generated_fresh {
                    // A display label from the worker's own conversation
                    // (runtime_jobs::task_titles); never sent to the worker.
                    v["task_name"] = json!(generated);
                    v["task_source"] = json!("generated_title");
                    v["task_updated"] = json!(generated_ts);
                } else {
                    v["task_name"] = v["desc"].clone();
                    v["task_source"] = json!("desc");
                }
                v["task_board_id"] = json!("");
                v["last_human_ts"] = json!(last_human_ts.get(&name).copied().unwrap_or(0));
                v["runtime_board"] = json!({"measured":true,"n_considered":0,
                    "status":"isolated","verdict":"isolated","violation":false,
                    "card_id":null,"card_count":0,"card_live":false});
                continue;
            }
            let runtime_status = v["status"].as_str().unwrap_or("").to_string();
            let running = v["running"].as_bool().unwrap_or(false);
            let selection = task_markers
                .get(&name)
                .map(|markers| {
                    select_runtime_marker(
                        markers,
                        signals.started.get(&name).copied().unwrap_or(0.0),
                        &name,
                        &doing_by_id,
                    )
                })
                .unwrap_or(RuntimeMarkerSelection {
                    marker: None,
                    conflicting_live_claims: false,
                    newer_cardless_suppressed: false,
                });
            let marker = selection.marker;
            let observed_card = marker
                .and_then(|(_, card, _, _)| card.as_deref())
                .unwrap_or("");
            let exact_board = if observed_card.is_empty() {
                None
            } else {
                doing_by_id.get(observed_card)
            }
            .filter(|(owner, _, _)| owner == &name);
            // At a boundary, preserve the existing WIP label fallback. During
            // active runtime only the causal marker may name the live card.
            // The causal marker is the NEWEST live claim, so it names the card
            // even when older claims are still Doing (see reconcile_runtime_board).
            let board = exact_board
                .or_else(|| {
                    if runtime_status == "active" {
                        None
                    } else {
                        doing.get(&name)
                    }
                });
            let causal_card = marker.and_then(|(_, card, _, _)| card.as_deref());
            // `doing_by_id` intentionally stores (owner, title, updated), so
            // its first tuple field is the lane name—not the card id. Keep the
            // causal marker's ID when it still matches that row, including at
            // an idle boundary; only a markerless WIP fallback reads `doing`.
            let (claimed_card, claimed_card_valid) =
                if causal_card.is_some() && exact_board.is_some() {
                    (causal_card, true)
                } else if runtime_status == "active" {
                    (causal_card, exact_board.is_some())
                } else {
                    (board.map(|(id, _, _)| id.as_str()), board.is_some())
                };
            let doing_count = doing_counts.get(&name).copied().unwrap_or(0);
            let blocked_doing_count = blocked_doing_counts.get(&name).copied().unwrap_or(0);
            let epic_doing_count = epic_doing_counts.get(&name).copied().unwrap_or(0);
            // A "blocked" self-report with NO doing cards is a stale claim:
            // the worker finished its work, so there is nothing to be blocked
            // on. Override to idle so the dashboard does not show a misleading
            // badge for up to the trust window.
            let runtime_status = if runtime_status == "blocked"
                && doing_count == 0
                && blocked_doing_count == 0
                && epic_doing_count == 0
            {
                "idle".to_string()
            } else {
                runtime_status
            };
            let truth = reconcile_runtime_board(
                running,
                &runtime_status,
                claimed_card,
                claimed_card_valid,
                selection.conflicting_live_claims,
                // A worker with no board (its board switched off, or isolated)
                // cannot hold a card, so its work is cardless by definition.
                // Without this it read "unattributed" all day while working
                // (amux-frustrations, 2026-12-15, board off).
                marker.is_some_and(|(_, _, cardless, _)| *cardless)
                    || !crate::api::board_lifecycle::lane_has_board(&name),
                doing_count,
            );
            let truth = apply_verifying(
                truth,
                verifying_writes.get(&name),
                marker.filter(|(_, card, _, _)| card.is_some()).map(|(ts, _, _, _)| *ts),
                signals.now,
            );
            announce_runtime_board_truth(&name, &runtime_status, observed_card, &truth);
            announce_sticky_runtime_claim(
                &name,
                observed_card,
                selection.newer_cardless_suppressed,
            );
            let board_updated = board.map(|(_, _, u)| *u).unwrap_or(0);
            let board_fresh = board.is_some() && now - board_updated <= 86400;
            let meta = load_meta(&name);
            let summary = meta["task_summary"].as_str().unwrap_or("").to_string();
            let summary_ts = meta["task_summary_ts"].as_i64().unwrap_or(0);
            // GATE THE SUMMARY BY FRESHNESS, exactly as `board_fresh` above gates
            // the board card (owner, 2026-08-13: "these task names are out of
            // date"). A summary is a POINT-IN-TIME label that nothing refreshes,
            // so an ungated `!summary.is_empty()` meant a frozen relic
            // ("Luke's Wilderness Tales" on the Obsidian lane) outranked the live
            // board card AND the honest desc, forever. Two things made these
            // relics: they are unstamped (`task_summary_ts == 0`, written before
            // AMUX-2676 added the stamp) and there is no automated writer that
            // re-stamps them. `ts > 0 && age <= 24h` is the SAME rule the board
            // uses, so a summary now ages out the way a doing card does; an
            // unstamped one is treated as unknown-age and skipped. A stale
            // summary falls through to the stale board title, then to desc — the
            // worker's role, which is honest rather than a wrong task claim.
            let summary_fresh = !summary.is_empty() && summary_ts > 0 && now - summary_ts <= 86400;
            let desc = v["desc"].as_str().unwrap_or("").to_string();
            let (tname, tsrc) = resolve_task_name(
                board.map(|(_, t, _)| t.as_str()),
                board_fresh,
                &summary,
                summary_fresh,
                &desc,
            );
            v["task_name"] = json!(tname);
            v["task_source"] = json!(tsrc);
            // The card a board-sourced name came from, so the task history can
            // link it even when the worker is stopped and task_board_id is empty.
            if tsrc == "board" {
                if let Some((id, _, _)) = board { v["task_name_card"] = json!(id); }
            }
            // A GENERATED title stands in for Claude Code's own ai-title on a
            // named worker (session_verbs::spawn_task_title), so it ranks the
            // same: above the board card. The board card a prompt creates is
            // titled from the prompt, so ranking it first put the owner's last
            // message back on the card (long-form-videos, 2026-10-14). A
            // hand-set summary keeps its old place below the board.
            if summary_fresh && task_title_is_generated(meta.get("task_summary_source").and_then(|v| v.as_str())) {
                v["task_name"] = json!(summary);
                v["task_source"] = json!("generated_title");
            }
            if let Some(t) = claude_ai_title(&name, signals.reports.get(&name)) {
                v["task_name"] = json!(t);
                v["task_source"] = json!("claude_title");
            }
            // The dashboard shows a non-empty override as the task headline, so
            // a stale one must not be sent at all: this is how a 40-day-old
            // "AMUX-2676 — worker card evidence" sat above amux's real card.
            v["task_override"] = json!(if summary_fresh { summary.as_str() } else { "" });
            v["task_override_updated"] = json!(summary_ts);
            v["status"] = json!(truth.status);
            v["task_board_id"] = json!(truth.card_id);
            v["last_human_ts"] = json!(last_human_ts.get(&name).copied().unwrap_or(0));
            // AMUX-4879. Beside `status`, so `idle` is never read bare. 0 means
            // "this lane has never moved a card", which is a real answer and is
            // NOT the same as "just now" — the same distinction task_updated
            // makes a few lines below. The client must not render an age it
            // does not have.
            v["last_board_change_ts"] = json!(last_board_change.get(&name).copied().unwrap_or(0.0));
            v["runtime_board"] = json!({
                "measured": truth.measured,
                // `status` is the compact client contract; retain the
                // descriptive `verdict` spelling for logs and older clients.
                "status": truth.verdict,
                "n_considered": truth.n_considered,
                "card_count": truth.n_considered,
                "blocked_doing_count": blocked_doing_count,
                "epic_container_count": epic_doing_count,
                "verdict": truth.verdict,
                "violation": truth.violation,
                "runtime_status": runtime_status,
                "card_live": truth.card_live,
                "card_id": if truth.card_id.is_empty() { serde_json::Value::Null } else { json!(truth.card_id) },
                "observed_card_id": if observed_card.is_empty() { serde_json::Value::Null } else { json!(observed_card) },
                "source": marker.map(|(_, _, _, source)| source.as_str()).unwrap_or("none"),
                "cardless_allowed": marker.is_some_and(|(_, _, cardless, _)| *cardless),
                "cardless_suppressed_by_live_claim": selection.newer_cardless_suppressed,
            });
            // A summary-sourced task now carries its own stamp (AMUX-2676);
            // it is 0 only for tasks written before that existed, and 0 still
            // means "unknown" rather than "just now" — the client must not
            // render an age it does not have.
            v["task_updated"] = json!(match tsrc {
                "board" => board_updated,
                "summary" => meta["task_summary_ts"].as_i64().unwrap_or(0),
                _ => 0,
            });
            // Day-quantized (AMUX-3504): the one consumer (app.js:3373)
            // renders floor(age/86400) days, so second-precision here only
            // churned the payload every poll and defeated the response ETag.
            // Quantizing to whole days preserves every rendered value while
            // the byte churn drops from per-request to once a day per row.
            v["task_board_age"] = json!(if board.is_some() && board_updated != 0 && !board_fresh {
                ((now - board_updated).max(0) / 86400) * 86400
            } else {
                0
            });
        }
    }

    if let Some(report) = crate::runtime_jobs::board_drive::last_report() {
        let traces: BTreeMap<&str, &crate::runtime_jobs::board_drive::LaneTrace> = report
            .lanes
            .iter()
            .map(|trace| (trace.session.as_str(), trace))
            .collect();
        for worker in out.iter_mut() {
            let Some(name) = worker["name"].as_str() else {
                continue;
            };
            if let Some(trace) = traces.get(name) {
                worker["board_drive"] = json!({
                    "outcome": trace.outcome,
                    "reason": trace.reason,
                    "detail": trace.detail,
                    "eligible_todos": trace.eligible_todos,
                    "open_cards": trace.open_cards,
                    "card": trace.card,
                    "checked_at": report.finished_at,
                });
            }
        }
    }

    // Self-announcing regression guard (owner, 2026-10-17: "task name is Claude
    // Code/LLM generated tasks NOT messages"). "message" is no longer a value
    // `resolve_task_name` or the isolated path can emit; if one ever reappears
    // here a later edit reintroduced the owner's message as a task label, so a
    // log sweep catches it without anyone re-reading this code.
    {
        let msg_sourced = out.iter().filter(|v| v["task_source"] == "message").count();
        if msg_sourced > 0 {
            tracing::warn!(
                target: "amux::task_name",
                count = msg_sourced,
                "task_source=message reappeared on {} worker(s); task names must be Claude/LLM-generated, not owner messages",
                msg_sourced
            );
        }
    }

    // Schedule counts per session — Python's exact aggregation
    // (amux-server.py:20179).
    {
        let mut stmt = conn.prepare(
            "SELECT session, SUM(CASE WHEN enabled=1 THEN 1 ELSE 0 END) o,
                    SUM(CASE WHEN enabled=1 THEN 0 ELSE 1 END) f
             FROM schedules
             WHERE deleted IS NULL AND session IS NOT NULL AND session != ''
             GROUP BY session",
        )?;
        let sched: std::collections::BTreeMap<String, (i64, i64)> = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?))))?
            .flatten()
            .collect();
        for v in out.iter_mut() {
            if let Some(name) = v["name"].as_str() {
                if let Some((on, off)) = sched.get(name) {
                    v["sched_on"] = json!(on);
                    v["sched_off"] = json!(off);
                }
            }
        }
    }

    // steering: Python's card carries the session's queued steering entries
    // (py:20373, `_steering_queue.get(name, [])`) — and that queue is
    // persisted in the shared steering_queue TABLE (INSERT on enqueue,
    // DELETE on delivery, py:8632/8796), so the durable store IS the
    // in-memory queue's mirror. Entry shape matches Python's hydrate
    // (py:11873): {id, text, queued_at, guard} with guard "" for NULL.
    {
        let steering=steering_with_transport(conn).map_err(|error| {
            tracing::warn!(target:"amux::message_acceptance",verdict="steering_identity_read_failed",measured=false,n_considered=0,%error,
                "Steering snapshot unavailable; refusing to report an empty queue");
            error
        })?;
        for v in out.iter_mut() {
            if let Some(name) = v["name"].as_str() {
                if let Some(q) = steering.get(name) {
                    v["steering"] = json!(q);
                }
            }
        }
    }

    // self_report from the SHARED persisted store (prefs key
    // 'session_reports', amux-server.py:3943) — the same bytes Python
    // hydrates at boot, not its memory. state/ts/source -> Python's
    // {state, age_s, source} card shape (py:20429).
    if signals.reports.is_object() {
        for v in out.iter_mut() {
            if let Some(name) = v["name"].as_str().map(str::to_string) {
                if let Some(rep) = signals.reports.get(&name) {
                    // ts is time.time() — a FLOAT; as_i64() read it as 0 and
                    // age_s came out as the whole epoch (found 2026-08-09).
                    let ts = rep["ts"].as_f64().unwrap_or(0.0);
                    // `ts`, not the old `age_s` (AMUX-3504). age_s was
                    // (now - ts) stamped at REQUEST time, so 52 of 119 rows
                    // churned every poll while nothing had actually changed —
                    // singlehandedly defeating the response ETag (a 304 that
                    // can never fire is rule-7 theatre). Nothing in this repo
                    // ever read age_s (Python-dashboard parity shape; that
                    // client is gone); a reader that wants an age derives it
                    // from ts, which is the stable fact.
                    v["self_report"] = json!({
                        "state": rep["state"].as_str().unwrap_or(""),
                        "ts": ts as i64,
                        "source": rep["source"].as_str().unwrap_or(""),
                    });
                    let state = rep["state"].as_str().unwrap_or("");
                    let started = signals.started.get(&name).copied().unwrap_or(0.0);
                    let report_current = report_applies(state, ts, started, signals.now);
                    // AMUX-2676: a REPORTED model/token count replaces the
                    // honest-empty above. Still never invented — the empty
                    // stays empty unless the harness itself said otherwise,
                    // which is the whole point of preferring the report
                    // endpoint over a scraper.
                    // A switch confirmed AFTER this report is newer than it:
                    // the report still names the model the worker was on.
                    let older_than_switch = v["model_source"] == "confirmed-switch"
                        && (ts as i64) < v["model_confirmed_at"].as_i64().unwrap_or(0);
                    if report_current && !older_than_switch {
                        // A report keeps its last model until a new one is sent, so a
                        // worker back on Claude read "gpt-6.1-sol" (2026-12-17).
                        let provider = v["provider"].as_str().unwrap_or("").to_string();
                        if let Some(m) = rep["model"].as_str().filter(|m| !m.is_empty() && model_may_run_on(m, &provider)) {
                            v["active_model"] = json!(m);
                            v["model_source"] = json!("self-report");
                        }
                    }
                    // Same over-window rejection the compaction path applies
                    // (a5b272e). Without it the two disagree about one fact:
                    // /api/sessions rendered this session at 3,156,510 tokens
                    // while the trigger rejected the identical number as not a
                    // context size. A dashboard showing an impossible value is
                    // how the number stops being questioned — and it is the
                    // only lane on the fleet where the two paths could differ,
                    // so the disagreement would have stayed invisible.
                    let plausible = rep["tokens"]["total"]
                        .as_u64()
                        .map(|t| t <= crate::api::session_verbs::context_window())
                        .unwrap_or(false);
                    if report_current && rep["tokens"].is_object() && plausible {
                        v["tokens"] = rep["tokens"].clone();
                    }
                }
            }
        }
    }

    // FALLBACK TO THE TRANSCRIPT when the report carried neither field.
    //
    // The report path above is correct and stays PREFERRED — this only fills a
    // gap it cannot currently reach. Measured 2026-08-11: 42 lanes reporting, 2
    // with a model, 1 with tokens, because Claude Code loads hook config at
    // SESSION START and every running lane predates the settings change that
    // repointed the hook at the extracting script. All 292 sampled report POSTs
    // carried the predecessor's byte-exact 37/39/41-byte body. No edit on disk
    // reaches a command string already baked into a running process.
    //
    // Without tokens, orchestrator/compaction.rs is never called, so no lane
    // ever auto-compacts — which is the thing the owner asked for in as many words.
    // A capability that exists and reaches nobody is the failure ethos rule 1
    // names, and waiting for ~47 lanes to restart is not a fix.
    //
    // Never invents: absent transcript, unreadable file, or records carrying
    // neither field all leave the honest empty in place.
    for v in out.iter_mut() {
        let Some(name) = v["name"].as_str().map(str::to_string) else {
            continue;
        };
        let need_model = v["active_model"].as_str().unwrap_or("").is_empty();
        let need_tokens = v["tokens"]["total"].as_u64().unwrap_or(0) == 0;
        if !need_model && !need_tokens {
            continue;
        }
        let (m, t) = crate::api::session_verbs::transcript_evidence(&name);
        if need_model {
            if let Some(m) = m {
                v["active_model"] = json!(m);
                v["model_source"] = json!("transcript");
            }
        }
        if need_tokens {
            if let Some(t) = t {
                v["tokens"] = json!({"input": t, "output": 0, "total": t});
                v["tokens_source"] = json!("transcript");
            }
        }
    }

    // WHERE A REQUESTED MODEL/PROVIDER CHANGE STANDS (owner, 12-11). The
    // PATCH recorded `model_change`; here it meets what the worker is seen
    // running. Seen on it: applied. Still waiting past the turn-end hold, or
    // started since without it: failed (idle_reaper goes on trying), logged once as
    // verdict=model_change_not_applied so a sweep catches it.
    for v in out.iter_mut() {
        let Some(name) = v["name"].as_str().map(str::to_string) else { continue };
        let Some(ch) = v["model_change"].as_object().cloned() else { continue };
        let st = ch.get("state").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let want = ch.get("model").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let at = ch.get("at").and_then(|x| x.as_i64()).unwrap_or(0);
        let age = signals.now as i64 - at;
        if st == "applied" || st == "refused" || st == "failed" {
            // Settled. Kept on the row for a while so the UI can confirm it.
            if age > 600 && st == "applied" {
                v["model_change"] = serde_json::Value::Null;
            }
            continue;
        }
        let active = v["active_model"].as_str().unwrap_or("").to_string();
        let started = signals.started.get(&name).copied().unwrap_or(0.0) as i64;
        let (new_state, why) = if !active.is_empty() && model_matches(&active, &want) {
            ("applied", format!("seen running {active}"))
        } else if st == "turn_end" && age > 86_400 {
            ("failed", format!("still not on {want} {} minutes after the request", age / 60))
        } else if st == "next_start" && started > at && !active.is_empty() && age > 120 {
            ("failed", format!("started since the request but runs {active}, not {want}"))
        } else {
            continue;
        };
        if let Some(o) = v["model_change"].as_object_mut() {
            o.insert("state".into(), json!(new_state));
            o.insert("why".into(), json!(why));
        }
        if new_state == "failed" && model_change_first_sight(&name, at) {
            tracing::warn!(session = %name, model = %want, why = %why, measured = true, n_considered = 1,
                verdict = "model_change_not_applied",
                "a requested model/provider change did not take effect");
        }
    }

    // branch: bounded parallel git lookups, deduped by directory (many
    // sessions share a checkout — one git call per DISTINCT dir).
    // Cached with a 30s TTL: branches change on the scale of minutes.
    {
        let git_ttl = env_secs("AMUX_GIT_BRANCH_CACHE_TTL_S", 30.0);
        let mut branches: std::collections::BTreeMap<String, String> =
            if let Ok(c) = git_branch_cache().lock() {
                if signals.now - c.0 < git_ttl {
                    c.1.clone()
                } else {
                    Default::default()
                }
            } else {
                Default::default()
            };
        if branches.is_empty() {
            let dirs: std::collections::BTreeSet<String> = out
                .iter()
                .filter_map(|v| v["dir"].as_str())
                .filter(|d| !d.is_empty())
                .map(String::from)
                .collect();
            // FAST PATH FIRST (AMUX-4778): resolve what we can by reading
            // `.git/HEAD`, and only spawn git for the directories that cannot
            // be answered that way. On this box that is all of them, taking the
            // projection from ~2.4s to ~3ms; the subprocess below stays for any
            // shape the file read does not cover.
            let mut dir_list: Vec<String> = Vec::new();
            for d in dirs {
                match branch_from_head_file(&d) {
                    Some(b) => {
                        branches.insert(d, b);
                    }
                    // A folder in no repository has no branch, and git started
                    // every time only to fail.
                    None if matches!(super::sessions_git::checkout_of(&d), super::sessions_git::Checkout::Outside) => {}
                    None => dir_list.push(d),
                }
            }
            for chunk in dir_list.chunks(12) {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|d| {
                        let d = d.clone();
                        std::thread::spawn(move || {
                            // BOUNDED (AF-301). `git rev-parse` on a repo whose
                            // index is locked, or on a network filesystem, blocks
                            // as long as git does — and this runs per checkout on
                            // a spawned thread, so the join below waits for the
                            // slowest one.
                            let mut gc = std::process::Command::new("git");
                            gc.args(["-C", &d, "rev-parse", "--abbrev-ref", "HEAD"])
                                .stdout(std::process::Stdio::piped())
                                .stderr(std::process::Stdio::null());
                            let out = run_bounded_output(gc, probe_budget(), "git-branch")?;
                            out.status.success().then(|| {
                                (d, String::from_utf8_lossy(&out.stdout).trim().to_string())
                            })
                        })
                    })
                    .collect();
                for h in handles {
                    if let Ok(Some((d, b))) = h.join() {
                        branches.insert(d, b);
                    }
                }
            }
            if let Ok(mut c) = git_branch_cache().lock() {
                *c = (signals.now, branches.clone());
            }
        }
        for v in out.iter_mut() {
            let b = v["dir"]
                .as_str()
                .and_then(|d| branches.get(d))
                .cloned()
                .unwrap_or_default();
            v["branch"] = if v["worktree_active"] == true {
                json!(v["worktree_path"]
                    .as_str()
                    .and_then(branch_from_head_file)
                    .unwrap_or_default())
            } else {
                json!(b)
            };
        }
    }

    // Previews: RUNNING sessions get a bounded parallel tmux capture (30
    // lines like Python's batch, py:20137); STOPPED sessions get the saved
    // log tail (py:20218-20223). Both feed Python's preview pair: scalar +
    // the preview_lines ARRAY the SPA maps over (AMUX-2588).
    //
    // Cached with a TTL matching the status-pane cache: previews are the
    // dominant cost (~100 tmux capture-pane subprocesses per uncached call).
    {
        let preview_ttl = env_secs("AMUX_PREVIEW_CACHE_TTL_S", 3.0);
        let cached_previews: Option<BTreeMap<String, String>> =
            if let Ok(c) = preview_cache().lock() {
                if signals.now - c.0 < preview_ttl && !c.1.is_empty() {
                    Some(c.1.clone())
                } else {
                    None
                }
            } else {
                None
            };

        let raws = if let Some(cached) = cached_previews {
            cached
        } else {
            let names: Vec<(String, bool)> = out
                .iter()
                .filter_map(|v| {
                    let n = v["name"].as_str()?.to_string();
                    let running = v["running"].as_bool().unwrap_or(false);
                    // A chat worker has no tmux pane at all (chat_worker.rs:
                    // "No tmux pane, no worktree"), so it never belongs in the
                    // tmux-capture pool below — every name that reaches it is
                    // spent on `pane_target`/`stopped_session_raw` for a pane
                    // that cannot exist, and always comes back empty. It gets
                    // its own raw-text source, synchronously, further down.
                    if v["worker_type"].as_str() == Some(amux_core::worker_type::WorkerTypeId::CHAT)
                    {
                        return None;
                    }
                    Some((n, running))
                })
                .collect();
            // Seed from the status probe's captures — same command, same 30 lines.
            let mut raws: std::collections::BTreeMap<String, String> = signals
                .panes
                .iter()
                .filter(|(_, raw)| !raw.trim().is_empty())
                .map(|(n, raw)| (n.clone(), raw.clone()))
                .collect();
            // Chat workers: the tail of their own transcript stands in for a
            // pane capture (ACW-9). Synchronous — one small indexed SELECT
            // per worker on the connection this function already holds, not
            // a subprocess, so it needs no thread of its own.
            for v in out.iter() {
                if v["worker_type"].as_str() != Some(amux_core::worker_type::WorkerTypeId::CHAT) {
                    continue;
                }
                let Some(n) = v["name"].as_str() else { continue };
                let raw = crate::api::chat_worker::preview_raw(conn, n);
                if !raw.trim().is_empty() {
                    raws.insert(n.to_string(), raw);
                }
            }
            let names: Vec<(String, bool)> = names
                .into_iter()
                .filter(|(n, _)| !raws.contains_key(n))
                .collect();
            for chunk in names.chunks(12) {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|(name, running)| {
                        let n = name.clone();
                        let running = *running;
                        std::thread::spawn(move || {
                            if running {
                                let pt = pane_target(&format!("amux-{n}"));
                                // BOUNDED (AF-301). This was a bare `.output()`
                                // capture-pane — the exact operation
                                // `capture_pane_bounded` exists to bound, done
                                // unbounded, in the same file. It runs on a
                                // spawned thread rather than the async runtime,
                                // so a wedge here blocks the `h.join()` below
                                // instead of a worker; still unbounded, still
                                // holds the request open.
                                Some((n.clone(), capture_pane_bounded(&pt, &n)?))
                            } else {
                                let raw = stopped_session_raw(&n);
                                (!raw.is_empty()).then_some((n, raw))
                            }
                        })
                    })
                    .collect();
                for h in handles {
                    if let Ok(Some((n, p))) = h.join() {
                        raws.insert(n, p);
                    }
                }
            }
            if let Ok(mut c) = preview_cache().lock() {
                *c = (signals.now, raws.clone());
            }
            raws
        };
        let mut sticky = sticky_preview_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for v in out.iter_mut() {
            if let Some(owned) = v["name"].as_str().map(str::to_string) {
                let name = owned.as_str();
                if let Some(raw) = raws.get(name) {
                    let (preview, lines, total) = preview_of(raw);
                    // A tail must say it is one: a reader of the last five
                    // lines took a four-option menu for a two-option one
                    // (owner via Muse, 2026-12-09). The whole menu is in
                    // `pending_question`.
                    if let Some(q) = super::pending_question::pending_question(name, &strip_ansi(raw), signals.now) {
                        v["pending_question"] = q;
                    }
                    if !lines.is_empty() {
                        sticky.insert(name.to_string(), (preview.clone(), lines.clone()));
                        v["preview"] = json!(preview);
                        v["preview_lines"] = json!(lines);
                        v["preview_lines_total"] = json!(total.max(lines.len()));
                        v["preview_truncated"] = json!(total > lines.len());
                    } else if let Some((sp, sl)) = sticky.get(name) {
                        v["preview"] = json!(sp);
                        v["preview_lines"] = json!(sl);
                    }
                    // Banner/picker text detection is a TERMINAL-UI reading of
                    // `raw` (rate-limit banners, permission prompts, dingbat
                    // pickers) — a chat worker's `raw` here is its own
                    // transcript prose, which can *quote* or *discuss* that
                    // same language without being in that state, and its real
                    // status already comes from `native_status`/`derive_status`
                    // (the same self-report harness a coding worker uses, per
                    // `FleetSignals::worker_running`). Applying a terminal-only
                    // overlay to prose would be a NEW status-inaccuracy source,
                    // not a fix for one.
                    if v["worker_type"].as_str() != Some(amux_core::worker_type::WorkerTypeId::CHAT)
                    {
                        apply_preview_waiting_status(v, raw);
                    }
                }
            }
        }
    }

    // NEEDS INPUT (AMUX-5277). The owner, 2026-09-27: "amux should've understood
    // this and intervened or indicated via status" and "there should've been a
    // status indicator so i can see clearly". tailspin-parity read `active`
    // for 27 minutes while every turn ended on "The only thing left is TP-37:
    // sign in once at ...". A lane blocked on its own needsyou card reads
    // `waiting` / `owner`, with the card and the one-line ask.
    {
        let mut needsyou: BTreeMap<String, (String, String, i64)> = BTreeMap::new();
        let mut stmt = conn.prepare(
            "SELECT id, COALESCE(session,''), COALESCE(NULLIF(ask_question,''), title), COALESCE(updated,0),
                    COALESCE(ask_type,''), title FROM issues
             WHERE status = 'needsyou' AND deleted IS NULL AND COALESCE(archived,0) = 0",
        )?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?)))? {
            let (id, sess, ask, updated, ask_type, title) = row?;
            // The same bar the pill and the triage queue use (needs_input).
            if !crate::api::needs_input::clears_owner_bar(&ask_type, &format!("{ask} {title}")) {
                continue;
            }
            needsyou.insert(id, (sess, ask, updated));
        }
        let previews: BTreeMap<String, String> =
            preview_cache().lock().map(|c| c.1.clone()).unwrap_or_default();
        for v in out.iter_mut() {
            let Some(name) = v["name"].as_str().map(str::to_string) else { continue };
            let meta = load_meta(&name);
            let named: Vec<String> = meta["last_turn_cards"]
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            let block = owner_block_projection(
                v["status"].as_str().unwrap_or(""),
                v["running"].as_bool().unwrap_or(false),
                &OwnerStamp {
                    since: meta[crate::api::goal_loop::M_SINCE].as_i64().unwrap_or(0),
                    card: meta[crate::api::goal_loop::M_CARD].as_str().unwrap_or(""),
                    ask: meta[crate::api::goal_loop::M_ASK].as_str().unwrap_or(""),
                },
                &name,
                &named,
                &needsyou,
                // `signals.panes` holds only lanes that painted recently, so an
                // idle lane is never in it; the preview capture covers every
                // running lane (same 30 lines, same TTL).
                signals.panes.get(&name).or(previews.get(&name)).is_some_and(|raw| footer_background_watch(raw)),
            );
            if let Some(b) = block {
                v["status"] = json!("waiting");
                v["waiting_reason"] = json!("owner");
                v["waiting_label"] = json!(if b.card.is_empty() { "Needs input".to_string() } else { format!("Needs input · {}", b.card) });
                v["owner_block"] = json!({"card": b.card, "ask": b.ask, "since": b.since, "source": b.source});
            }
            if v["work"] == true {
                let events = crate::api::native_status::history(conn, &name);
                if let Some(meta) = meta.as_object() {
                    crate::api::work_turn::lay(v, &events, meta, crate::config::now_f64());
                }
            }
        }
    }

    // Python's exact sort (py:20456-20457): pinned first, running next,
    // active/waiting before idle/blank, then most-recent human activity.
    let status_rank = |s: &str| -> i64 {
        match s {
            "active" | "waiting" | "blocked" => 0,
            _ => 1,
        }
    };
    out.sort_by(|a, b| {
        let key = |v: &serde_json::Value| {
            (
                !v["pinned"].as_bool().unwrap_or(false),
                !v["running"].as_bool().unwrap_or(false),
                status_rank(v["status"].as_str().unwrap_or("")),
                -v["last_activity"].as_i64().unwrap_or(0),
            )
        };
        key(a).cmp(&key(b))
    });
    Ok(out)
}

/// Log when a worker's status channel changes health, once per change, so a
/// fleet losing its hooks shows up in the log sweep instead of as slightly
/// wrong labels (2026-09-26: 22 of 32 workers were screen-only for a day).
fn note_telemetry_transition(name: &str, health: &str, reason: &str) {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static LAST: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
    if health.is_empty() {
        return;
    }
    let Ok(mut g) = LAST.lock() else { return };
    let map = g.get_or_insert_with(HashMap::new);
    let prev = map.insert(name.to_string(), health.to_string());
    if prev.as_deref() == Some(health) {
        return;
    }
    let from = prev.unwrap_or_else(|| "unseen".into());
    if matches!(health, "degraded" | "missing") {
        tracing::warn!(target: "status_truth", session = name, from = %from, to = health, %reason,
            verdict = "telemetry_degraded", measured = true, n_considered = 1,
            "worker status channel is {health}: {reason}");
    } else if matches!(from.as_str(), "degraded" | "missing") {
        tracing::info!(target: "status_truth", session = name, from = %from, to = health,
            verdict = "telemetry_recovered", measured = true, n_considered = 1,
            "worker status channel recovered");
    }
}

/// AUTHORITY OF EACH STATUS RULE (MSG-69352: "treating observations of
/// radically different epistemic quality as candidates for the same truth").
/// Every `decided_by` value `derive_status_explain` can stamp is classed here,
/// and `every_status_rule_has_an_authority` fails when a new rule is added
/// without one.
///
/// - `authoritative`: the provider or amux said so (a hook report, a Codex
///   rollout record, the transcript, the process being gone).
/// - `corroborated`: a structured probe or an unambiguous provider screen (a
///   live child process, reported subagents, a permission dialog, an API error
///   or quota banner, a recognised empty composer).
/// - `inferred`: a guess from generic screen shape or pane activity.
pub(crate) fn authority_of(decided: &str) -> Option<&'static str> {
    Some(match decided {
        "report" | "native_hook" | "codex_rollout" | "codex_rollout_with_picker"
        | "claude_transcript_interrupt" | "not_running" | "codex_stale_active_refused" => "authoritative",
        "structured_live_children" | "contradiction_subagents_working"
        | "contradiction_subagents_reported_live" | "transition" | "provider_picker"
        | "contradiction_picker_waiting" | "api_error_banner" | "provider_auto_resume_quota"
        | "pane_boundary" | "pane_interruptible" | "pane_permission_prompt" => "corroborated",
        "pane" | "activity_fallback" | "contradiction_pane_generating"
        | "contradiction_pane_redrew_since_claim" | "contradiction_provider_background_working"
        | "codex_child_probe_unmeasured" => "inferred",
        _ => return None,
    })
}

/// Health of a worker's status channel, independent of what the worker is
/// doing. `healthy`: a report from this run applies (or the last one is so
/// old that nothing has happened since). `degraded`: this run's last report
/// is not being applied, e.g. an `active` claim that went silent. `missing`:
/// no report from this run at all after the start window. `starting`: under
/// 10 minutes since start. `unsupported`: a provider with no hook channel.
pub(crate) fn telemetry_health(
    provider: &str,
    report: Option<(&str, bool, bool, f64)>, // (state, from_this_life, applied, age_s)
    codex_live: bool,
    started_age_s: Option<f64>,
) -> (&'static str, &'static str) {
    if !matches!(provider, "claude" | "codex") {
        return ("unsupported", "this provider has no status hooks; status comes from the screen");
    }
    if codex_live {
        return ("healthy", "Codex rollout record from this run");
    }
    match report {
        Some((_, true, true, _)) => ("healthy", "a report from this run applies"),
        Some(("active", true, false, _)) => (
            "degraded",
            "the last report claimed an active turn and then went silent (lost Stop hook or crashed turn)",
        ),
        Some((_, true, false, age)) if age > 3600.0 => ("healthy", "quiet: no event for a long time"),
        Some((_, true, false, _)) => ("degraded", "this run's last report is not being applied"),
        _ if started_age_s.is_some_and(|a| a < 600.0) => ("starting", "no report yet from this run"),
        _ => ("missing", "no status report from this run; hooks are not reaching amux"),
    }
}


/// "will retry in 2m 32s" from Claude Code's footer, when a request failed
/// and it is waiting to retry ("Waiting for API response · will retry in
/// 2m 32s · check your network"). Current frame only: the last few lines.
pub(crate) fn api_retry_in(raw: &str) -> Option<String> {
    let clean = crate::backend::adapter::strip_ansi(raw);
    let lines: Vec<&str> = clean.lines().filter(|l| !l.trim().is_empty()).collect();
    let re = regex::Regex::new(r"will retry in ((?:\d+h ?)?(?:\d+m ?)?(?:\d+s)?)").ok()?;
    lines[lines.len().saturating_sub(10)..]
        .iter()
        .filter(|l| l.contains("Waiting for API response") || l.contains("will retry in"))
        .find_map(|l| re.captures(l).map(|c| c[1].trim().to_string()))
        .filter(|d| !d.is_empty())
}

#[cfg(test)]
mod status_authority_tests {
    /// The picker's alias and the worker's reported id are the same model
    /// (owner, 12-11: a change shows only once it took effect).
    #[test]
    fn a_requested_alias_matches_the_full_id_the_worker_reports() {
        assert!(super::model_matches("claude-opus-5-5", "opus"));
        assert!(super::model_matches("claude-opus-5-5", "claude-opus-5-5[1m]"));
        assert!(super::model_matches("gpt-6-luna", "gpt-6-luna"));
        assert!(!super::model_matches("claude-sonnet-5-5", "opus"));
        assert!(!super::model_matches("", "opus"), "an unknown running model is not a match");
        assert!(!super::model_matches("gpt-4o-mini", "gpt-4o"), "a longer id is another model (land review F1)");
        assert!(super::model_matches("claude-haiku-4-5-20251001", "claude-haiku-4-5"), "a date suffix is the same model");
        assert!(!super::model_matches("claude-opus-4-8", "claude-opus-5-5"));
        assert!(super::model_change_first_sight("w-mc", 1) && !super::model_change_first_sight("w-mc", 1), "logged once per request");
    }

    use super::*;

    /// Every rule `derive_status_explain` can stamp must have an authority
    /// class, read from the source so a new rule cannot be added unclassed.
    #[test]
    fn every_status_rule_has_an_authority() {
        // The derivation moved to worker_projection.rs (audit P2 step 9).
        let src = include_str!("worker_projection.rs");
        // Every string literal inside a `decided = ...;` statement, so rules
        // assigned through `if .. { "a" } else { "b" }` are caught too.
        let stmt = regex::Regex::new(r#"(?s)\bdecided = ([^;]*);"#).unwrap();
        let lit = regex::Regex::new(r#""([a-z_]+)""#).unwrap();
        let mut rules: Vec<String> = stmt
            .captures_iter(src)
            .flat_map(|c| lit.captures_iter(&c[1]).map(|l| l[1].to_string()).collect::<Vec<_>>())
            .collect();
        rules.push("not_running".into());
        rules.push("pane_boundary".into());
        rules.push("pane_interruptible".into());
        rules.sort();
        rules.dedup();
        assert!(rules.len() >= 20, "rule scan found too few rules: {rules:?}");
        for r in &rules {
            assert!(authority_of(r).is_some(), "status rule `{r}` has no authority class");
        }
    }

    #[test]
    fn reads_claudes_api_retry_countdown_from_the_current_frame() {
        let pane = "Running 1 shell command…\n* Waiting for API response · will retry in 2m 32s · check your network\n\n❯ \n  bypass permissions on";
        assert_eq!(api_retry_in(pane).as_deref(), Some("2m 32s"));
        assert_eq!(api_retry_in("* Waiting for API response · will retry in 45s").as_deref(), Some("45s"));
        assert_eq!(api_retry_in("❯ \n  bypass permissions on"), None);
        // Scrolled far out of the current frame: not current.
        let old = format!("will retry in 9s\n{}", "line\n".repeat(30));
        assert_eq!(api_retry_in(&old), None);
    }

    #[test]
    fn telemetry_health_names_the_failure() {
        assert_eq!(telemetry_health("claude", Some(("idle", true, true, 5.0)), false, Some(900.0)).0, "healthy");
        assert_eq!(telemetry_health("claude", Some(("active", true, false, 400.0)), false, Some(900.0)).0, "degraded");
        assert_eq!(telemetry_health("claude", Some(("idle", false, false, 93_000.0)), false, Some(9_000.0)).0, "missing");
        assert_eq!(telemetry_health("claude", None, false, Some(100.0)).0, "starting");
        assert_eq!(telemetry_health("claude", Some(("idle", true, false, 90_000.0)), false, Some(99_000.0)).0, "healthy");
        assert_eq!(telemetry_health("codex", None, true, Some(9_000.0)).0, "healthy");
        assert_eq!(telemetry_health("gemini", None, false, Some(9_000.0)).0, "unsupported");
    }

    #[test]
    fn an_open_tool_call_keeps_an_active_report_trusted() {
        let now = 10_000.0;
        // Ten minutes into a tool call: PreToolUse was the last event.
        assert!(report_applies_event("active", "PreToolUse", now - 600.0, 0.0, now));
        // The same silence after any other event is a stale claim.
        assert!(!report_applies_event("active", "PostToolUse", now - 600.0, 0.0, now));
        assert!(!report_applies("active", now - 600.0, 0.0, now));
        // Past the open-tool window it goes stale too.
        assert!(!report_applies_event("active", "PreToolUse", now - 4000.0, 0.0, now));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A probe that times out keeps the last listing for two minutes, so a
    /// load spike does not show every worker stopped (2026-11-11 15:42).
    #[test]
    fn a_failed_fleet_probe_reuses_the_last_listing_briefly() {
        use std::os::unix::process::ExitStatusExt;
        let ok = |t: &str| Ok(std::process::Output { status: std::process::ExitStatus::from_raw(0), stdout: t.as_bytes().to_vec(), stderr: vec![] });
        let t0 = std::time::Instant::now();
        assert_eq!(fleet_listing(false, &ok("amux-a:1:1:1\n"), t0).as_deref(), Some("amux-a:1:1:1\n"));
        let failed: Result<std::process::Output, ()> = Err(());
        assert_eq!(fleet_listing(false, &failed, t0 + std::time::Duration::from_secs(30)).as_deref(), Some("amux-a:1:1:1\n"),
            "a missed probe reads the last listing, not an empty fleet");
        assert_eq!(fleet_listing(true, &failed, t0 + std::time::Duration::from_secs(30)), None, "one lane is asked about directly");
        assert_eq!(fleet_listing(false, &failed, t0 + FLEET_LISTING_REUSE + std::time::Duration::from_secs(1)), None,
            "an old listing is not reused");
        let bad_exit = Ok(std::process::Output { status: std::process::ExitStatus::from_raw(256), stdout: vec![], stderr: vec![] });
        assert_eq!(fleet_listing(false, &ok("amux-b:1:1:1\n"), t0), Some("amux-b:1:1:1\n".into()));
        assert_eq!(fleet_listing(false, &bad_exit, t0).as_deref(), Some(""),
            "tmux answering non-zero (no server, no sessions) is a real empty fleet, not a missed probe");
        // Global: leave nothing for a parallel test that expects an empty fleet.
        *LAST_FLEET_LISTING.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    static PROBE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The 2026-10-21 stall: a builder takes the flight lock and never
    /// publishes. Readers are refused while it is young, exactly one is shed
    /// once it is past the stall line (naming the phase it is stuck in), the
    /// rest are refused with the stall named, and the lock is usable the
    /// moment the stuck builder returns.
    #[test]
    fn a_stalled_builder_is_shed_once_then_refused_with_its_phase() {
        static FLIGHT: std::sync::Mutex<()> = std::sync::Mutex::new(());
        static WATCH: BuildWatch = BuildWatch::new();
        let ms = std::time::Duration::from_millis;
        let (release, wait_release) = std::sync::mpsc::channel::<()>();
        let (held, wait_held) = std::sync::mpsc::channel::<()>();
        let stuck = std::thread::spawn(move || {
            let _g = FLIGHT.lock().unwrap();
            WATCH.begin(chrono::Utc::now().timestamp_millis());
            WATCH.phase(2);
            held.send(()).unwrap();
            wait_release.recv().ok();
            WATCH.end();
        });
        wait_held.recv().unwrap();

        assert!(matches!(wait_for_flight(&FLIGHT, &WATCH, ms(60), ms(60_000), || None),
            FlightWait::Busy { stalled: None }), "a young build is waited on, never shed");
        std::thread::sleep(ms(80));
        match wait_for_flight(&FLIGHT, &WATCH, ms(60), ms(50), || None) {
            FlightWait::Shed { phase, held_ms } => {
                assert_eq!(phase, "build_array");
                assert!(held_ms >= 50);
            }
            _ => panic!("a build past the stall line must be shed"),
        }
        match wait_for_flight(&FLIGHT, &WATCH, ms(60), ms(50), || None) {
            FlightWait::Busy { stalled: Some((_, phase)) } => assert_eq!(phase, "build_array"),
            _ => panic!("one shed per stuck build; the next reader is refused with the stall named"),
        }
        assert!(matches!(wait_for_flight(&FLIGHT, &WATCH, ms(60), ms(50), || Some("[]".into())),
            FlightWait::Served(_)), "a published snapshot is still served while stalled");

        release.send(()).unwrap();
        stuck.join().unwrap();
        assert!(matches!(wait_for_flight(&FLIGHT, &WATCH, ms(60), ms(50), || None), FlightWait::Held(_)));
    }

    /// AMUX-5277: "Needs input · TP-37" on the lane that is blocked on it.
    #[test]
    fn an_armed_monitor_keeps_an_old_card_from_flipping_the_lane() {
        let mut needsyou: BTreeMap<String, (String, String, i64)> = BTreeMap::new();
        needsyou.insert("G5OC-10".into(), ("gs-5-one-click".into(), "Run gcloud auth login?".into(), 100));
        let none = OwnerStamp { since: 0, card: "", ask: "" };
        // Live footer, gs-5-one-click 2026-09-27 19:40.
        let pane = "\u{273b} Crunched for 2m 57s \u{b7} done 7:40 PM \u{b7} 1 monitor still running\n\u{276f}\u{a0}\n  \u{23f5}\u{23f5} bypass permissions on \u{b7} 1 monitor \u{b7} \u{2190} 5 agents \u{b7} 1 feedback draft";
        assert!(footer_background_watch(pane));
        assert!(footer_background_watch("\u{276f}\n\u{23f5}\u{23f5} bypass permissions on \u{b7} 2 shells"));
        assert!(!footer_background_watch("\u{276f}\n\u{23f5}\u{23f5} bypass permissions on \u{b7} \u{2190} 5 agents"));
        // Scrollback above the prompt does not count.
        assert!(!footer_background_watch("\u{23f5}\u{23f5} x \u{b7} 1 monitor\n\u{276f}\n\u{23f5}\u{23f5} bypass permissions on"));
        assert_eq!(owner_block_projection("idle", true, &none, "gs-5-one-click", &["G5OC-10".into()], &needsyou, true), None);
        assert!(owner_block_projection("idle", true, &none, "gs-5-one-click", &["G5OC-10".into()], &needsyou, false).is_some());
    }

    #[test]
    fn owner_block_projection_flips_blocked_lanes_and_leaves_working_ones() {
        let mut needsyou: BTreeMap<String, (String, String, i64)> = BTreeMap::new();
        needsyou.insert("TP-37".into(), ("tailspin-parity".into(), "Sign in once at the semantic-search URL?".into(), 100));
        needsyou.insert("TP-12".into(), ("tailspin-parity".into(), "older ask".into(), 50));
        needsyou.insert("GS-9".into(), ("gs-4".into(), "gs ask".into(), 10));
        let none = OwnerStamp { since: 0, card: "", ask: "" };
        let loop_stamp = OwnerStamp { since: 1_790_000_000, card: "TP-37", ask: "The only thing left is TP-37: sign in once" };
        // The incident: a goal-looping lane reads `active`; the stamp flips it.
        let b = owner_block_projection("active", true, &loop_stamp, "tailspin-parity", &[], &needsyou, false).unwrap();
        assert_eq!((b.card.as_str(), b.source), ("TP-37", "goal_loop"));
        assert!(b.ask.contains("sign in once"));
        // A working lane with its own needsyou card, no stamp: stays working.
        assert_eq!(owner_block_projection("active", true, &none, "tailspin-parity", &["TP-37".into()], &needsyou, false), None);
        // Idle and the latest turn MENTIONS another lane's card: does not flip
        // (2026-09-27: amux-meta-helper read "Needs input · SP-1067", studio-plg's card).
        assert_eq!(owner_block_projection("idle", true, &none, "helper", &["GS-9".into()], &needsyou, false), None);
        // Idle and the latest turn names its OWN card: flips as named.
        let b = owner_block_projection("idle", true, &none, "tailspin-parity", &["TP-12".into()], &needsyou, false).unwrap();
        assert_eq!((b.card.as_str(), b.source), ("TP-12", "named"));
        // Idle with its own card: the most recently updated one.
        let b = owner_block_projection("idle", true, &none, "tailspin-parity", &[], &needsyou, false).unwrap();
        assert_eq!((b.card.as_str(), b.source, b.ask.as_str()), ("TP-37", "linked", "Sign in once at the semantic-search URL?"));
        // An idle lane with no needsyou card of its own, a stopped lane, and the
        // more specific states never flip.
        assert_eq!(owner_block_projection("idle", true, &none, "backend", &[], &needsyou, false), None);
        assert_eq!(owner_block_projection("idle", false, &loop_stamp, "tailspin-parity", &[], &needsyou, false), None);
        for st in ["rate_limited", "api_error", "error", "blocked", "starting"] {
            assert_eq!(owner_block_projection(st, true, &loop_stamp, "tailspin-parity", &[], &needsyou, false), None, "{st}");
        }
        // A picker (waiting/user_input) keeps its own reason unless the loop fired.
        assert_eq!(owner_block_projection("waiting", true, &none, "tailspin-parity", &[], &needsyou, false), None);
    }

    /// AMUX-4703. The flag was a one-way switch and the pane read ignored it.
    ///
    /// Serialised against other suppression users: this cell asserts on the
    /// GLOBAL depth returning to zero, which a concurrent holder would
    /// legitimately keep above zero. The lock is what makes the assertion about
    /// this test's own guards rather than about scheduling.
    #[test]
    fn fleet_suppression_is_scoped_and_reaches_the_pane_read() {
        let _serial = PROBE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            !fleet_suppressed(),
            "precondition: nothing is suppressing yet"
        );

        {
            let _outer = suppress_fleet_for_test();
            assert!(fleet_suppressed(), "a held guard suppresses");

            // THE ROOT FIX: the pane read consults the same flag. Before this,
            // suppression covered only the env-file enumeration, so a unit test
            // still scraped the machine's real tmux and inherited whatever a
            // live lane of the same name was doing.
            assert_eq!(
                capture_pane_bounded(&pane_target("amux-tailspin"), "tailspin"),
                None,
                "a suppressed pane read must not reach the host's tmux"
            );

            // NESTING, and this is why the depth is a counter rather than a
            // bool with a saved previous value. Cargo runs a binary's tests in
            // parallel; with the bool shape the inner guard would observe
            // `true`, restore `true` on drop, and the outer would then restore
            // `false` while a third holder was still mid-assertion.
            {
                let _inner = suppress_fleet_for_test();
                assert!(fleet_suppressed(), "two guards still suppress");
            }
            assert!(
                fleet_suppressed(),
                "dropping the INNER guard must not release the outer one's suppression"
            );
        }

        // The leak this card is about: three call sites stored `true` and never
        // restored, so every later test in the binary inherited suppression and
        // a test meaning to exercise the fleet path got a suppressed one.
        assert!(
            !fleet_suppressed(),
            "suppression must end when the last guard drops, not persist for the binary"
        );
    }

    #[test]
    fn steering_transport_identity_joins_receipt_and_session_without_text_deduplication() {
        let conn = crate::db::migrate::test_memdb_pub();
        // A sessions snapshot uses a read-only pool, including before any send.
        conn.pragma_update(None, "query_only", "ON").unwrap();
        assert!(steering_with_transport(&conn).unwrap().is_empty());
        conn.pragma_update(None, "query_only", "OFF").unwrap();
        conn.execute_batch("INSERT INTO steering_queue(id,session,text,queued_at,guard) VALUES('row-1','lane','same',1,''),('row-2','lane','same',2,''),('system','lane','system',3,'board-drive');
            INSERT INTO send_dedup(session,msg_id,ts,receipt_id) VALUES('lane','steer:transport-1',1,'row-1'),('other','steer:wrong-lane',1,'row-2');").unwrap();
        conn.pragma_update(None, "query_only", "ON").unwrap();
        let rows = steering_with_transport(&conn).unwrap();
        assert_eq!(rows["lane"].len(), 3);
        assert_eq!(rows["lane"][0]["transport_id"], "transport-1");
        assert!(rows["lane"][1]["transport_id"].is_null());
        assert_eq!(rows["lane"][2]["system"], true);
        conn.pragma_update(None, "query_only", "OFF").unwrap();
        conn.execute(
            "ALTER TABLE steering_queue RENAME COLUMN text TO missing_text",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "query_only", "ON").unwrap();
        assert!(
            steering_with_transport(&conn).is_err(),
            "unmeasured must not be an empty queue"
        );
    }

    #[test]
    fn single_lane_fleet_probe_targets_the_active_window() {
        assert_eq!(
            FleetSignals::lane_probe_target("mixpeek-homepage-claude"),
            "=amux-mixpeek-homepage-claude:",
            "a session-only target exits successfully while returning empty pane/window fields"
        );
    }

    #[test]
    fn bounded_probe_drains_large_stdout_and_stderr_before_waiting() {
        let _guard = PROBE_TEST_LOCK.lock().unwrap();
        use std::process::{Command, Stdio};
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "head -c 262144 /dev/zero; head -c 262144 /dev/zero >&2",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let out = run_bounded_output(cmd, std::time::Duration::from_secs(3), "large-probe")
            .expect("a productive child must not be killed because amux left its output pipe full");
        assert!(out.status.success());
        assert_eq!(out.stdout, vec![0; 262144]);
        assert_eq!(out.stderr, vec![0; 262144]);
    }

    #[test]
    fn bounded_probe_pane_capture_preserves_large_output() {
        let _guard = PROBE_TEST_LOCK.lock().unwrap();
        use std::process::{Command, Stdio};
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "head -c 262144 /dev/zero"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let out = run_bounded(cmd, std::time::Duration::from_secs(3), "large-pane")
            .expect("pane length in lines does not bound bytes in its output pipe");
        assert_eq!(out.as_bytes(), vec![0; 262144]);
    }

    #[test]
    fn bounded_probe_deadline_survives_continuous_output_and_inherited_pipes() {
        let _guard = PROBE_TEST_LOCK.lock().unwrap();
        use std::os::fd::AsRawFd;
        use std::process::{Command, Stdio};
        for (script, phase) in [
            ("sleep 0.3; exec yes x", "child_exit"),
            ("sleep 2 & printf finished", "pipe_eof"),
        ] {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script])
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut child = cmd.spawn().expect("start the real pipe producer");
            // Establish the intended boundary before timing it. A successful
            // spawn does not prove the child ran: under CI load the original
            // 150ms expired with zero bytes, so it never tested a productive
            // writer. Deliberate startup delay makes that distinction explicit.
            let mut ready = libc::pollfd {
                fd: child.stdout.as_ref().unwrap().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: child owns the live descriptor and ready is one pollfd.
            assert_eq!(unsafe { libc::poll(&mut ready, 1, 5000) }, 1);
            assert_ne!(ready.revents & libc::POLLIN, 0, "producer wrote before the deadline boundary");
            if phase == "pipe_eof" {
                let setup = std::time::Instant::now();
                while child.try_wait().unwrap().is_none() {
                    assert!(setup.elapsed() < std::time::Duration::from_secs(1), "fixture parent did not exit");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            let started = std::time::Instant::now();
            assert!(drain_bounded_child_output(
                child,
                std::time::Duration::from_millis(150),
                "deadline-probe"
            )
            .is_none());
            assert!(
                started.elapsed() < std::time::Duration::from_secs(1),
                "pipe reads escaped the deadline"
            );
            let detail = PANE_CAPTURE_LAST_TIMEOUT_DETAIL
                .lock()
                .unwrap()
                .clone()
                .unwrap();
            assert_eq!(detail["phase"], phase);
            assert_eq!(detail["measured"], true);
            assert!(detail["stdout_bytes"].as_u64().unwrap() > 0);
        }
    }

    #[test]
    fn confirmed_model_must_match_provider_and_current_process_life() {
        let current = json!({
            "active_model_confirmed": "gpt-5.6-sol",
            "active_model_provider": "codex",
            "active_model_confirmed_at": 200,
            "last_started": 190,
        });
        assert_eq!(confirmed_active_model(&current, "codex"), "gpt-5.6-sol");
        assert_eq!(confirmed_active_model(&current, "claude"), "");

        let stale = json!({
            "active_model_confirmed": "claude-sonnet-5",
            "active_model_provider": "claude",
            "active_model_confirmed_at": 100,
            "last_started": 101,
        });
        assert_eq!(confirmed_active_model(&stale, "claude"), "");
    }

    /// AMUX-3700: a pane capture that will not return is KILLED, and one that
    /// returns is not.
    ///
    /// THE DEFECT: `capture_panes` spawned twelve `tmux capture-pane` children
    /// with `Command::output()` — no deadline anywhere — and then `join()`ed
    /// them, inside `build_array`, inside a request. One tmux that does not
    /// answer blocked the whole chunk and every chunk behind it. That is
    /// `GET /api/sessions` at 12,080ms (this card) and 93,344ms (the 7-day
    /// worst), with 4,174 of 38,377 requests over a second.
    ///
    /// It also explains why the outlier read as unattributable: the card's own
    /// evidence said "1-minute load 9.3 on 28 cores (0.33x)", which is true and
    /// is not the cause — a blocked server is not a busy one.
    ///
    /// `sh -c "sleep 30"` HANGS FOR REAL rather than standing in for hanging. A
    /// fixture that merely returns slowly would pass against a version that
    /// waits patiently, which is the bug.
    #[test]
    fn a_pane_capture_that_never_returns_is_killed_on_its_budget() {
        let _guard = PROBE_TEST_LOCK.lock().unwrap();
        use std::process::{Command, Stdio};
        let budget = std::time::Duration::from_millis(300);

        // 1. THE HANG. Must come back on the budget, not in 30s.
        let mut hang = Command::new("sh");
        hang.args(["-c", "sleep 30"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let before = PANE_CAPTURE_TIMEOUTS.load(std::sync::atomic::Ordering::Relaxed);
        let t0 = std::time::Instant::now();
        let got = run_bounded(hang, budget, "hung-lane");
        let waited = t0.elapsed();
        assert!(
            got.is_none(),
            "a killed capture yields no pane, not a partial one: {got:?}"
        );
        assert!(
            waited < std::time::Duration::from_secs(5),
            "the whole point is the bound: waited {waited:?} for a 300ms budget"
        );
        assert!(
            waited >= budget,
            "and it must actually WAIT the budget, not return instantly — an\
             always-None implementation would pass the cell above: {waited:?}"
        );

        // 2. THE COUNTER. A bounded capture is invisible otherwise: the request
        //    succeeds and the preview is merely absent, so a hanging tmux reads
        //    as a quiet fleet.
        let after = PANE_CAPTURE_TIMEOUTS.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(after, before + 1, "the kill must be counted");
        let last = PANE_CAPTURE_LAST_TIMEOUT.lock().unwrap().clone();
        assert_eq!(
            last.map(|(l, _)| l).as_deref(),
            Some("hung-lane"),
            "and must name the lane"
        );

        // 3. THE HAPPY PATH, which is what stops this becoming a capture that
        //    always fails. Output must survive intact.
        let mut ok = Command::new("sh");
        ok.args(["-c", "printf 'pane line one'"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        assert_eq!(
            run_bounded(ok, std::time::Duration::from_secs(5), "ok-lane").as_deref(),
            Some("pane line one"),
            "a capture that returns must still return its bytes"
        );
        assert_eq!(
            PANE_CAPTURE_TIMEOUTS.load(std::sync::atomic::Ordering::Relaxed),
            after,
            "a successful capture must NOT increment the timeout counter"
        );
    }

    /// Worker creation CREATES a missing working directory instead of refusing
    /// (owner, 2026-08-22). The four cells are separated because the single
    /// message this replaces was false about two of them.
    #[test]
    fn a_tilde_dir_expands_to_home_before_it_is_checked() {
        // Own HOME under the shared env lock. Under `cargo test` (one process,
        // many threads; rust-nightly-deep) two session_verbs tests repoint HOME
        // while holding that lock, and this test read it without the lock, so
        // the last assert failed every night since 10-17. Run beside them,
        // the unguarded form failed 1 of 15 locally and this form 0 of 15.
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(dir.path());
        std::env::set_var("HOME", dir.path());
        let home = std::env::var("HOME").unwrap();
        assert_eq!(requested_work_dir("~/Dev/x"), format!("{home}/Dev/x"));
        assert_eq!(requested_work_dir("~"), home);
        assert_eq!(requested_work_dir(" /abs/path "), "/abs/path");
        assert_eq!(requested_work_dir(""), "");
        // ~user is not ours to resolve: it stays relative and is refused.
        assert_eq!(requested_work_dir("~bob/x"), "~bob/x");
        assert!(matches!(ensure_work_dir(&requested_work_dir("~bob/x")), WorkDirOutcome::Refused(_)));
        // The expanded form passes the absolute-path gate for an existing dir.
        assert!(matches!(ensure_work_dir(&requested_work_dir("~")), WorkDirOutcome::Ok));
    }

    #[test]
    fn a_missing_working_directory_is_created_not_refused() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();

        // Empty = inherit. Not a path question at all.
        assert!(matches!(ensure_work_dir(""), WorkDirOutcome::Ok));

        // Already a directory: untouched.
        let existing = tmp.path().join("already");
        std::fs::create_dir_all(&existing).unwrap();
        assert!(matches!(
            ensure_work_dir(existing.to_str().unwrap()),
            WorkDirOutcome::Ok
        ));

        // THE REPORTED CASE: absent, absolute, nested. Created, and it is
        // really on disk afterwards — asserting the enum alone would pass on a
        // function that only ever returned Created.
        let fresh = tmp.path().join("Vault").join("Datacenter");
        assert!(!fresh.exists(), "fixture must start absent");
        assert!(matches!(
            ensure_work_dir(fresh.to_str().unwrap()),
            WorkDirOutcome::Created
        ));
        assert!(
            fresh.is_dir(),
            "the directory must actually exist afterwards"
        );

        // Exists as a FILE: creation is impossible, and "does not exist" was a
        // false statement about this path.
        let file = tmp.path().join("a-file");
        write!(std::fs::File::create(&file).unwrap(), "x").unwrap();
        match ensure_work_dir(file.to_str().unwrap()) {
            WorkDirOutcome::Refused(m) => {
                assert!(m.contains("is not a directory"), "{m}");
                assert!(!m.contains("does not exist"), "must not claim absence: {m}");
            }
            _ => panic!("a file must be refused, not created over"),
        }

        // RELATIVE and absent: refused. create_dir_all would resolve this
        // against the SERVER's cwd and silently make a directory nobody asked
        // for, so a typo must not succeed.
        //
        // HERMETICITY (amux, 2026-08-22): this fixture is a literal relative
        // path, so it resolves against the TEST's cwd — the shared checkout.
        // One run of a pre-refusal build created it via create_dir_all, and
        // the residue then failed every later run on this machine (is_dir()
        // short-circuits to Ok) while CI's fresh checkout stayed green: a red
        // test on green code, discovered blocking an unrelated commit's gate.
        // Clean the residue rather than asserting on it.
        if std::path::Path::new("some").exists() {
            std::fs::remove_dir_all("some").expect("clearing fixture residue");
        }
        match ensure_work_dir("some/relative/path-that-does-not-exist") {
            WorkDirOutcome::Refused(m) => assert!(m.contains("absolute"), "{m}"),
            _ => panic!("a relative path must be refused"),
        }
        assert!(
            !std::path::Path::new("some/relative/path-that-does-not-exist").exists(),
            "the refusal must not have created it anyway"
        );
    }

    /// ISOLATED (AMUX-3232): the peer-facing fleet list strips isolated
    /// (raw-agent) workers so peers cannot discover them, while the OWNER
    /// dashboard (no worker header) sees the full fleet. The normal worker is the
    /// negative control that lets this test actually fail.
    #[test]
    fn peer_list_hides_isolated_workers_owner_sees_all() {
        let arr = serde_json::to_string(&serde_json::json!([
            {"name": "normal", "isolated": false},
            {"name": "secret", "isolated": true},
        ]))
        .unwrap();

        // A PEER carries a server-stamped worker header, so the isolated worker
        // is gone and the normal one remains.
        let mut peer = axum::http::HeaderMap::new();
        peer.insert("x-amux-worker", "some-peer".parse().unwrap());
        let peer_view: Vec<serde_json::Value> =
            serde_json::from_str(&filter_isolated_for_peer(&arr, &peer)).unwrap();
        let peer_names: Vec<&str> = peer_view
            .iter()
            .filter_map(|s| s["name"].as_str())
            .collect();
        assert_eq!(
            peer_names,
            vec!["normal"],
            "peer must not see the isolated worker"
        );

        // The OWNER dashboard sends no worker/session header, so it sees BOTH.
        let owner = axum::http::HeaderMap::new();
        let owner_view: Vec<serde_json::Value> =
            serde_json::from_str(&filter_isolated_for_peer(&arr, &owner)).unwrap();
        let owner_names: Vec<&str> = owner_view
            .iter()
            .filter_map(|s| s["name"].as_str())
            .collect();
        assert_eq!(
            owner_names,
            vec!["normal", "secret"],
            "owner sees the full fleet"
        );

        // An EMPTY worker header is the owner, not a peer (the send guard's same
        // rule), so it must not trigger the strip.
        let mut empty = axum::http::HeaderMap::new();
        empty.insert("x-amux-worker", "".parse().unwrap());
        assert!(
            !caller_is_peer(&empty),
            "an empty header is the owner, not a peer"
        );
    }

    /// AMUX-3182: the create modal could not honestly make an ollama worker.
    /// An ollama worker's model must land in CC_MODEL (the start arm reads it),
    /// never as `--model` in CC_FLAGS, and the CLAUDE default model must never
    /// be applied to a local-model worker. Each assertion carries a positive
    /// control on the SAME inputs so a vacuous pass is impossible (ethos rule 7).
    /// The owner, 2026-08-27: a gemini worker was launched with `--model sonnet` and
    /// every request died with `models/sonnet is not found for API version
    /// v1beta`. AMUX-3182 fixed this for ollama BY NAME and left it for every
    /// other non-Claude provider.
    ///
    /// The last two cells are the controls and they are what stop the obvious
    /// wrong fix: "never default a model" would break Claude, and an explicit
    /// model must still win for any provider. Without them a version that just
    /// deleted the default would look correct.
    #[test]
    fn the_claude_default_model_never_reaches_another_providers_worker() {
        for p in ["gemini", "codex", "grok", "whatever-ships-next"] {
            let (flags, ccm, resolved) = worker_model_env(p, "", "", "sonnet");
            assert_eq!(
                flags, "",
                "{p} with no model must get NO --model flag, not the Claude default: {flags:?}"
            );
            assert_eq!(ccm, "", "{p} must not get CC_MODEL either: {ccm:?}");
            assert_eq!(
                resolved, "",
                "and nothing to display as its model: {resolved:?}"
            );
        }

        // CONTROL 1: an EXPLICIT model still wins, for any provider. The fix
        // must not make non-Claude workers unconfigurable.
        let (flags, _, resolved) = worker_model_env("gemini", "gemini-2.5-flash", "", "sonnet");
        assert_eq!(flags, "--model gemini-2.5-flash");
        assert_eq!(resolved, "gemini-2.5-flash");

        // CONTROL 2: claude with no model STILL inherits the default. This is
        // the cell that fails if someone "fixes" this by deleting the default.
        let (flags, _, resolved) = worker_model_env("claude", "", "", "sonnet");
        assert_eq!(flags, "--model sonnet", "claude must still get its default");
        assert_eq!(resolved, "sonnet");
    }

    #[test]
    fn worker_model_env_wires_ollama_to_cc_model_not_flags() {
        // Ollama + a chosen model -> CC_MODEL, and NO --model in CC_FLAGS.
        let (flags, model, resolved) = worker_model_env("ollama", "qwen3.8:27b", "", "opus");
        assert_eq!(model, "qwen3.8:27b", "ollama model must be CC_MODEL");
        assert!(
            flags.is_empty(),
            "ollama must not put --model in CC_FLAGS, got {flags:?}"
        );
        assert!(
            !flags.contains("--model"),
            "ollama CC_FLAGS must never carry --model"
        );
        assert_eq!(
            resolved, "qwen3.8:27b",
            "resolved model echoed to the response"
        );
        // POSITIVE CONTROL: identical inputs, codex provider -> the model DOES
        // ride in CC_FLAGS as --model and CC_MODEL is empty. Proves the ollama
        // branch actually diverges rather than the assertions being vacuous.
        let (cflags, cmodel, cresolved) = worker_model_env("codex", "qwen3.8:27b", "", "opus");
        assert_eq!(cflags, "--model qwen3.8:27b");
        assert!(cmodel.is_empty(), "agent CLIs have no CC_MODEL");
        assert_eq!(cresolved, "qwen3.8:27b");
        // Grok is an agent CLI too: model rides in CC_FLAGS, never CC_MODEL.
        let (gflags, gmodel, gresolved) = worker_model_env("grok", "grok-4.6", "", "opus");
        assert_eq!(gflags, "--model grok-4.6");
        assert!(gmodel.is_empty(), "grok must not use the ollama CC_MODEL path");
        assert_eq!(gresolved, "grok-4.6");
        // Empty model at create (the SPA path): CC_FLAGS stays empty so grok's own
        // CLI decides, exactly like every other non-claude, non-ollama provider
        // (worker_model_env only special-cases claude and ollama by name); the
        // Claude default ("opus") must not leak in either.
        // `default_model_for_provider("grok")` supplies grok-4.6 at launch instead.
        let (gflags2, gmodel2, gresolved2) = worker_model_env("grok", "", "", "opus");
        assert!(gflags2.is_empty(), "empty grok model must not become --model opus: {gflags2}");
        assert!(!gflags2.contains("opus"));
        assert!(gmodel2.is_empty());
        assert!(gresolved2.is_empty());
        // Muse: an agent CLI, so the model rides in CC_FLAGS and CC_MODEL stays
        // empty (the ollama CC_MODEL path is ollama-only).
        let (mflags, mmodel, mresolved) = worker_model_env("muse", "muse-spark-1.2", "", "opus");
        assert_eq!(mflags, "--model muse-spark-1.2");
        assert!(
            mmodel.is_empty(),
            "muse must not use the ollama CC_MODEL path"
        );
        assert_eq!(mresolved, "muse-spark-1.2");
        // THE CLAUDE DEFAULT MUST NOT LEAK (the gtm-researcher-gemini defect one
        // provider over). An unspecified model leaves CC_FLAGS EMPTY so muse's
        // own CLI decides; `default_model_for_provider("muse")` supplies
        // muse-spark-1.3-contributor at launch. "opus" is not a model Meta can
        // be asked for, and a worker created with it would be dead on arrival.
        let (mflags2, mmodel2, mresolved2) = worker_model_env("muse", "", "", "opus");
        assert!(
            mflags2.is_empty(),
            "empty muse model must not become --model opus: {mflags2}"
        );
        assert!(!mflags2.contains("opus"));
        assert!(mmodel2.is_empty());
        assert!(mresolved2.is_empty());

        // Ollama + NO model -> CC_MODEL empty (start uses the ollama default),
        // and the CLAUDE default ("opus") must appear NOWHERE. This is the exact
        // incident: pre-fix this produced CC_FLAGS="--model opus".
        let (flags2, model2, resolved2) = worker_model_env("ollama", "", "", "opus");
        assert!(
            model2.is_empty(),
            "no claude default in CC_MODEL for ollama"
        );
        assert!(
            flags2.is_empty(),
            "no claude default in CC_FLAGS for ollama"
        );
        assert!(
            !flags2.contains("opus") && resolved2 != "opus",
            "claude default leaked to an ollama worker"
        );
        // POSITIVE CONTROL: claude + no model DOES apply the default.
        let (dflags, dmodel, _) = worker_model_env("claude", "", "", "opus");
        assert_eq!(
            dflags, "--model opus",
            "claude default must apply to a claude worker"
        );
        assert!(dmodel.is_empty());

        // Ollama + a NON-default local model is honoured, not dropped.
        let (_, model3, _) = worker_model_env("ollama", "qwen2.5vl:7b", "", "opus");
        assert_eq!(
            model3, "qwen2.5vl:7b",
            "a non-default ollama model pick must be kept"
        );

        // Explicit flags win for both, and ollama keeps its model in CC_MODEL.
        let (eflags, emodel, _) =
            worker_model_env("ollama", "qwen3.8:27b", "--sandbox danger", "opus");
        assert_eq!(
            eflags, "--sandbox danger",
            "explicit flags honoured verbatim (AMUX-3114)"
        );
        assert_eq!(
            emodel, "qwen3.8:27b",
            "ollama model stays in CC_MODEL alongside explicit flags"
        );
    }

    /// The 2026-08-13 "task names are out of date" bug: a stale, UNSTAMPED
    /// `task_summary` ("Luke's Wilderness Tales" on the Obsidian lane) outranked
    /// the honest desc because summary had no freshness gate. The gate must make
    /// an unstamped/stale summary lose to desc, while a fresh summary still wins.
    #[test]
    fn task_name_precedence_gates_a_stale_summary() {
        // Unstamped/stale summary (summary_fresh=false), no board -> desc, NOT
        // the frozen relic. This is the exact incident.
        let (name, src) = resolve_task_name(
            None,
            false,
            "Luke's Wilderness Tales",
            false,
            "The owner's personal notes",
        );
        assert_eq!(src, "desc", "a stale summary must not be the task name");
        assert_eq!(name, "The owner's personal notes");

        // A FRESH summary still wins over desc — the gate does not kill the
        // feature, only stale values.
        let (name, src) =
            resolve_task_name(None, false, "Draft the county reply", true, "role desc");
        assert_eq!(src, "summary");
        assert_eq!(name, "Draft the county reply");

        // A fresh board card outranks even a fresh summary (the ledger is truth).
        let (name, src) =
            resolve_task_name(Some("AMUX-9 do the thing"), true, "a summary", true, "desc");
        assert_eq!(src, "board");
        assert_eq!(name, "AMUX-9 do the thing");

        // Stale board beats desc but loses to a fresh summary; a stale summary
        // with a stale board falls to the stale board (last resort before desc).
        let (name, src) = resolve_task_name(
            Some("old board title"),
            false,
            "stale summary",
            false,
            "desc",
        );
        assert_eq!(src, "board");
        assert_eq!(name, "old board title");

        // Nothing anywhere -> desc, never an empty task claim from a blank summary.
        let (name, src) = resolve_task_name(None, false, "", false, "just the role");
        assert_eq!(src, "desc");
        assert_eq!(name, "just the role");
    }

    /// The owner's last message is NOT a task source (owner, 2026-10-17: "task
    /// name is Claude Code/LLM generated tasks NOT messages"). A worker with no
    /// card and no ai-title shows its role description, never the last thing it
    /// was asked. The guarantee is structural: `resolve_task_name` has no
    /// message parameter, so "message" is not a value `task_source` can take.
    #[test]
    fn a_worker_with_no_card_falls_back_to_its_role_never_a_message() {
        // No board, no summary -> desc (the role), not any message text.
        let (name, src) = resolve_task_name(None, false, "", false, "The owner's direct-request session");
        assert_eq!((name.as_str(), src), ("The owner's direct-request session", "desc"));
        // "message" is no longer in the source vocabulary at all.
        for case in [
            resolve_task_name(None, false, "", false, "role"),
            resolve_task_name(Some("old card"), false, "", false, "role"),
            resolve_task_name(Some("AMUX-9 card"), true, "s", true, "role"),
        ] {
            assert_ne!(case.1, "message", "message must never be a task source");
        }
        // A stale card title still beats the bare role (unchanged).
        assert_eq!(resolve_task_name(Some("old card"), false, "", false, "role").1, "board");
    }

    /// ATE-92: a control/checkpoint turn does not release still-live causal
    /// board work. Only terminal/released board state can let cardless win.
    #[test]
    fn a_live_claim_is_sticky_across_newer_cardless_markers() {
        let mut doing = BTreeMap::new();
        doing.insert("ATE-92".into(), ("lane".into(), "title".into(), 1));
        let markers = vec![
            (10.0, Some("ATE-92".into()), false, "task.claimed".into()),
            (20.0, None, true, "task.cardless".into()),
        ];
        // The claim belongs to the prior runtime life; it is still current
        // because its owned board row remains Doing. The newer control turn
        // belongs to this life and cannot implicitly release it.
        let selected = select_runtime_marker(&markers, 15.0, "lane", &doing);
        assert_eq!(
            selected.marker.and_then(|marker| marker.1.as_deref()),
            Some("ATE-92")
        );
        assert!(!selected.conflicting_live_claims);
        assert!(selected.newer_cardless_suppressed);

        // A terminal/released card no longer appears in Doing, so the later
        // explicit cardless turn correctly becomes the runtime's truth.
        let released = select_runtime_marker(&markers, 15.0, "lane", &BTreeMap::new());
        assert!(released.marker.is_some_and(|marker| marker.2));
        assert!(!released.conflicting_live_claims);
        assert!(!released.newer_cardless_suppressed);

        doing.insert("ATE-93".into(), ("lane".into(), "other".into(), 2));
        let conflicting = vec![
            (10.0, Some("ATE-92".into()), false, "task.claimed".into()),
            (20.0, Some("ATE-93".into()), false, "task.claimed".into()),
        ];
        assert!(select_runtime_marker(&conflicting, 0.0, "lane", &doing).conflicting_live_claims);
    }

    #[test]
    fn transport_intent_cannot_classify_substantive_work_as_cardless() {
        assert!(cardless_event_allowed(
            &json!({"reason": "informational-query"})
        ));
        assert!(cardless_event_allowed(&json!({"reason": "control-prompt"})));
        assert!(cardless_event_allowed(
            &json!({"reason": "peer-coordination"})
        ));
        for invalid in [
            json!({}),
            json!({"reason": "explicit-no-board"}),
            json!({"reason": "substantive-work"}),
        ] {
            assert!(
                !cardless_event_allowed(&invalid),
                "Wingtip's substantive CARDLESS TURN shape must be rejected: {invalid}"
            );
        }
    }

    /// A lane verifying its own done card is attributed to it; a stale write,
    /// a newer claim, or a non-violation verdict leaves the truth alone.
    #[test]
    fn verifying_its_own_done_card_attributes_the_lane() {
        let now = 1_000_000.0;
        let invalid = || reconcile_runtime_board(true, "active", Some("GO-62"), false, false, false, 0);
        assert_eq!(invalid().verdict, "active-card-invalid");
        let write = ("GO-58".to_string(), now - 600.0);

        let linked = apply_verifying(invalid(), Some(&write), Some(now - 3600.0), now);
        assert_eq!(linked.verdict, "linked-verifying");
        assert_eq!(linked.card_id, "GO-58");
        assert_eq!(linked.status, "active");
        assert!(!linked.violation);

        // No verification write: a lane that parked its card stays a violation.
        assert!(apply_verifying(invalid(), None, Some(now - 3600.0), now).violation);
        // A write older than the window explains nothing now.
        let stale = ("GO-58".to_string(), now - VERIFYING_WINDOW_S - 1.0);
        assert!(apply_verifying(invalid(), Some(&stale), None, now).violation);
        // A claim newer than the write is the truth.
        assert!(apply_verifying(invalid(), Some(&write), Some(now - 60.0), now).violation);
        // A healthy linked lane is never rewritten.
        let ok = reconcile_runtime_board(true, "active", Some("X-1"), true, false, false, 1);
        assert_eq!(apply_verifying(ok, Some(&write), None, now).verdict, "linked");
    }

    /// ATE-92: one decision owns the runtime/board join. These cells are the
    /// whole contract: exact live attribution, explicit non-task exemption,
    /// missing/invalid attribution, idle suppression, and a vanished worker.
    #[test]
    fn runtime_board_reconciliation_requires_exact_attribution_except_cardless_turns() {
        let linked = reconcile_runtime_board(true, "active", Some("ATE-92"), true, false, false, 3);
        assert_eq!(linked.status, "active");
        assert_eq!(linked.card_id, "ATE-92");
        assert!(linked.card_live);
        assert_eq!(linked.verdict, "linked");
        assert!(linked.measured);
        assert_eq!(
            linked.n_considered, 3,
            "an exact claim beats unrelated Doing rows"
        );
        assert!(!linked.violation);

        // Several surviving claims: the newest (the one passed in) is live.
        let several =
            reconcile_runtime_board(true, "active", Some("ATE-92"), true, true, false, 2);
        assert_eq!(several.status, "active");
        assert_eq!(several.verdict, "linked-newest-of-several");
        assert_eq!(several.card_id, "ATE-92");
        assert!(several.card_live);
        assert!(!several.violation);

        // With no valid claimed card the conflict is still a violation.
        let conflicting =
            reconcile_runtime_board(true, "active", None, false, true, false, 2);
        assert_eq!(conflicting.status, "unattributed");
        assert_eq!(conflicting.verdict, "active-conflicting-claims");
        assert!(conflicting.violation);

        let informational = reconcile_runtime_board(true, "active", None, false, false, true, 0);
        assert_eq!(informational.status, "active");
        assert_eq!(informational.verdict, "cardless-allowed");
        assert!(!informational.card_live);
        assert!(!informational.violation);

        let missing = reconcile_runtime_board(true, "active", None, false, false, false, 2);
        assert_eq!(missing.status, "unattributed");
        assert_eq!(missing.verdict, "active-without-card");
        assert!(missing.violation);
        assert_eq!(missing.n_considered, 2);

        let invalid =
            reconcile_runtime_board(true, "active", Some("ATE-OLD"), false, false, false, 1);
        assert_eq!(invalid.status, "unattributed");
        assert_eq!(invalid.verdict, "active-card-invalid");
        assert!(
            invalid.card_id.is_empty(),
            "a stale/wrong card must not be exposed as live"
        );
        assert!(invalid.violation);

        let idle = reconcile_runtime_board(true, "idle", Some("ATE-92"), true, false, false, 1);
        assert_eq!(idle.status, "idle");
        assert_eq!(
            idle.card_id, "ATE-92",
            "idle WIP remains visible but is not live"
        );
        assert!(
            !idle.card_live,
            "an idle runtime must never highlight its doing card"
        );
        assert_eq!(idle.verdict, "runtime-not-active");

        let vanished =
            reconcile_runtime_board(false, "active", Some("ATE-92"), true, false, false, 1);
        assert!(vanished.status.is_empty());
        assert!(vanished.card_id.is_empty());
        assert!(!vanished.card_live);
        assert_eq!(vanished.verdict, "not-running");
    }

    /// AMUX-2904. A lane's Stop hook fires when the MAIN turn ends, so a lane
    /// whose background agents are still working self-reports `idle` —
    /// correctly about the turn, misleadingly about the lane. Measured
    /// 2026-08-11: wingtip read `idle` with a subagent write 20s old.
    ///
    /// One-way, like the pane contradiction beside it: idle -> active only, so
    /// a missed signal is a late correction and never a false "busy".
    #[test]
    fn a_lane_with_live_subagents_is_not_idle() {
        let mut sig = signals();
        sig.now = 1_000_000.0;
        // CONTROL FIRST: with no subagent activity the lane stays idle, or the
        // assertion below proves nothing.
        assert!(!sig.subagents_working("wingtip"));

        // A recent write contradicts `idle`.
        sig.subagent_activity
            .insert("wingtip".into(), sig.now - 20.0);
        assert!(
            sig.subagents_working("wingtip"),
            "a 20s-old subagent write must contradict idle"
        );

        // THE INCIDENT (2026-08-13): a subagent "still thinking with xhigh
        // effort" writes nothing for a stretch, so its newest transcript write is
        // minutes old while it is very much working. A 90s-old write is PAST the
        // 60s contradiction_window that used to gate this — the lane read IDLE
        // while crunching. It must now read as working (subagent cadence window).
        sig.subagent_activity
            .insert("wingtip".into(), sig.now - 90.0);
        assert!(
            sig.subagents_working("wingtip"),
            "a 90s-old subagent write (a thinking agent between writes) must still contradict idle"
        );

        // Stale activity does NOT. An agent that finished an hour ago is not
        // evidence the lane is busy now — the window is generous, not unbounded.
        sig.subagent_activity
            .insert("wingtip".into(), sig.now - 86_400.0);
        assert!(
            !sig.subagents_working("wingtip"),
            "stale subagent activity must not pin a lane active"
        );

        // Scoped per lane.
        sig.subagent_activity.insert("other".into(), sig.now - 5.0);
        assert!(!sig.subagents_working("wingtip"));
        assert!(sig.subagents_working("other"));
    }

    /// AMUX-3048: the EVENT-DRIVEN count, when a lane reports one, flips the lane
    /// working even with NO recent transcript write — the xhigh-thinking case the
    /// mtime window could not catch (AMUX-3030). Additive: a lane that reports no
    /// subagent event (gemini/codex, or one that spawned none) is pure mtime.
    #[test]
    fn reported_subagent_count_drives_working_over_a_silent_mtime() {
        let mut sig = signals();
        sig.now = 1_000_000.0;
        // CONTROL: no report, no mtime -> not working, or nothing below proves out.
        assert!(!sig.subagents_working("wingtip"));

        // A live count with NO transcript activity at all still reads working —
        // exactly what the mtime window missed.
        sig.reports = serde_json::json!({
            "wingtip": {"state": "idle", "subagents": {
                "count": 2, "live_ids": ["explore-1", "explore-2"], "ts": sig.now - 5.0
            }}
        });
        assert!(
            sig.subagents_working("wingtip"),
            "a reported live count must contradict idle even with a silent transcript"
        );
        assert_eq!(
            sig.reported_subagent_ids("wingtip"),
            Some(vec!["explore-1".into(), "explore-2".into()]),
            "the identities behind the count must survive into status diagnostics"
        );

        // Count back to 0 with no mtime -> not working (the count invents nothing).
        sig.reports = serde_json::json!({
            "wingtip": {"subagents": {"count": 0, "ts": sig.now - 5.0}}
        });
        assert!(
            !sig.subagents_working("wingtip"),
            "count 0 with no mtime must read idle"
        );

        // A hookless lane (no `subagents` key) is unaffected: pure mtime fallback.
        sig.reports = serde_json::json!({"gemini-lane": {"state": "active"}});
        sig.subagent_activity
            .insert("gemini-lane".into(), sig.now - 30.0);
        assert!(
            sig.subagents_working("gemini-lane"),
            "hookless lane still uses the mtime window"
        );
        sig.subagent_activity
            .insert("gemini-lane".into(), sig.now - 86_400.0);
        assert!(
            !sig.subagents_working("gemini-lane"),
            "stale mtime on a hookless lane reads idle"
        );
    }

    #[test]
    fn status_vocabulary_matches_python() {
        assert_eq!(python_status(r#"{"state":"active","turn":null}"#), "active");
        assert_eq!(python_status(r#"{"state":"idle","since":"x"}"#), "idle");
        assert_eq!(
            python_status(r#"{"state":"rate_limited","reset_at":null}"#),
            "rate_limited"
        );
        assert_eq!(python_status(r#"{"state":"stopped"}"#), "");
    }

    pub(crate) fn signals() -> FleetSignals {
        FleetSignals {
            hookless_workers: BTreeSet::new(),
            activity: BTreeMap::new(),
            created: BTreeMap::new(),
            running: BTreeSet::new(),
            shell_only: BTreeSet::new(),
            reports: serde_json::Value::Null,
            subagent_activity: BTreeMap::new(),
            transitions: BTreeMap::new(),
            started: BTreeMap::new(),
            codex_turns: BTreeMap::new(),
            provider_child_activity: BTreeSet::new(),
            provider_children_measured: true,
            claude_waiting_shells: BTreeSet::new(),
            background_jobs: BTreeMap::new(),
            panes: BTreeMap::new(),
            now: 1_000_000.0,
        }
    }

    /// AF-82 / D1: `running` must honour a fresh self-report, not only the pane
    /// scrape. A lane launched as a child of a wrapper shell scrapes shell_only,
    /// but an `active` report 57s old means an agent IS running (the exact
    /// ai-video-editor case). The scrape is the fallback; ignoring the report is
    /// what showed a working lane as stopped.
    #[test]
    fn a_session_whose_panes_are_all_dead_is_not_running() {
        use std::collections::BTreeSet;
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();

        // THE INCIDENT: a worker whose pane died at launch. remain-on-exit keeps
        // the session, so list-sessions still lists it and the lane read
        // running:true/idle forever.
        assert_eq!(
            sessions_with_all_panes_dead("amux-corpse:1\n"),
            set(&["amux-corpse"]),
            "a session with only a dead pane hosts nothing"
        );

        // CONTROLS — each of these must be KEPT, and they are why this is not
        // just `contains(\"1\")`.
        assert!(
            sessions_with_all_panes_dead("amux-alive:0\n").is_empty(),
            "a live pane is a live session"
        );
        assert!(
            sessions_with_all_panes_dead("amux-mixed:1\namux-mixed:0\n").is_empty(),
            "PARTIAL DEATH IS NOT DEATH — a lane with a finished side pane is still working, \
             and evicting it would take healthy lanes down with the corpses"
        );

        // FAIL OPEN. Unreadable or absent output must exclude NOTHING. This is
        // the half that matters: a liveness filter which can empty the fleet is
        // worse than the bug it fixes, and this card's own probe warning
        // records what that looks like — "48 of 48 running lanes have no tmux
        // session", absurd on its face and entirely an artifact.
        for junk in ["", "\n\n", "garbage with no colon", ":1", "\n"] {
            assert!(
                sessions_with_all_panes_dead(junk).is_empty(),
                "unreadable pane output must exclude nothing, got something for {junk:?}"
            );
        }

        // A session name containing ':' still parses — the flag cannot contain
        // one, so the LAST separator is the boundary.
        assert_eq!(
            sessions_with_all_panes_dead("weird:name:1\n"),
            set(&["weird:name"]),
            "split on the last ':', not the first"
        );

        // Realistic fleet shape: many live, one corpse.
        let mut fleet = String::new();
        for i in 0..49 {
            fleet.push_str(&format!("amux-lane{i}:0\n"));
        }
        fleet.push_str("amux-deadlane:1\n");
        assert_eq!(
            sessions_with_all_panes_dead(&fleet),
            set(&["amux-deadlane"]),
            "exactly one corpse in a 50-session fleet — not zero, and NOT all 50"
        );
    }

    #[test]
    fn agent_running_honours_a_fresh_active_self_report_over_a_shell_scrape() {
        let mut s = signals();
        let tmux = "amux-avetest";
        s.running.insert(tmux.into()); // the tmux session exists
        s.shell_only.insert(tmux.into()); // but the pane scrapes as a bare shell
        s.provider_children_measured = false; // the process probe is unavailable
        assert!(
            !s.agent_running(tmux),
            "shell scrape + no report reads not-running"
        );

        // A fresh active report from THIS life -> running, despite the shell scrape.
        s.started.insert("avetest".into(), s.now - 1000.0);
        s.reports = serde_json::json!({ "avetest": { "state": "active", "ts": s.now - 57.0 } });
        assert!(
            s.agent_running(tmux),
            "a 57s-old active self-report means an agent is running"
        );

        // A measured empty process tree beats both native and fallback reports.
        s.provider_children_measured = true;
        assert!(
            !s.agent_running(tmux),
            "a report cannot resurrect a killed provider"
        );
        s.reports["avetest"]["native_status"] = json!(true);
        assert!(!s.agent_running(tmux), "native hooks cannot report SIGKILL");
        s.provider_children_measured = false;

        // A PREVIOUS-LIFE report (before the session (re)started) must NOT count.
        s.started.insert("avetest".into(), s.now - 10.0);
        assert!(
            !s.agent_running(tmux),
            "a report from before the last start is a dead life"
        );

        // An idle report does not assert a live agent.
        s.started.insert("avetest".into(), s.now - 1000.0);
        s.reports = serde_json::json!({ "avetest": { "state": "idle", "ts": s.now - 5.0 } });
        assert!(
            !s.agent_running(tmux),
            "an idle report does not make it running"
        );

        // A STALE active report (older than the live window) must NOT count.
        s.reports = serde_json::json!({ "avetest": { "state": "active", "ts": s.now - 4000.0 } });
        assert!(
            !s.agent_running(tmux),
            "a stale active report (>30min) is not a live agent"
        );

        // The session GONE: no report resurrects it.
        s.running.clear();
        s.reports = serde_json::json!({ "avetest": { "state": "active", "ts": s.now - 5.0 } });
        assert!(
            !s.agent_running(tmux),
            "a report cannot resurrect a lane whose session is gone"
        );

        // Normal case: a non-shell foreground pane is running with no report at all.
        s.running.insert(tmux.into());
        s.shell_only.clear();
        s.reports = serde_json::Value::Null;
        assert!(
            s.agent_running(tmux),
            "a non-shell foreground pane is running"
        );
    }

    #[test]
    fn a_report_moves_a_turn_edge_and_nothing_else() {
        let row = |status: &str| json!({"running": true, "status": status, "self_report": {"state": "x", "ts": 1}, "last_progress_at": 5.0, "agents_working": 0, "background_jobs": [], "waiting_reason": "owner"});
        let mut r = row("waiting");
        assert!(lay_status_report(&mut r, "active", 100.0));
        assert_eq!((r["status"].as_str(), r["activity"].as_str(), r["waiting_reason"].is_null()), (Some("active"), Some("working"), true));
        assert_eq!((r["last_progress_at"].as_f64(), r["self_report"]["ts"].as_i64()), (Some(100.0), Some(100)));

        let mut r = row("active");
        assert!(lay_status_report(&mut r, "idle", 100.0));
        assert_eq!(r["status"], "idle");

        // A turn that ended with work still running stays active.
        let mut r = row("active");
        r["agents_working"] = json!(2);
        assert!(!lay_status_report(&mut r, "idle", 100.0));
        let mut r = row("active");
        r["background_jobs"] = json!([{"waiting": false}]);
        assert!(!lay_status_report(&mut r, "idle", 100.0));
        let mut r = row("active");
        r["background_jobs"] = json!([{"waiting": true}]);
        assert!(lay_status_report(&mut r, "idle", 100.0), "a watch loop is not work");

        for held in ["rate_limited", "api_error", "error", "starting"] {
            let mut r = row(held);
            assert!(!lay_status_report(&mut r, "active", 100.0), "{held}");
            assert_eq!(r["status"], held);
        }
        let mut r = row("idle");
        r["running"] = json!(false);
        assert!(!lay_status_report(&mut r, "active", 100.0));
    }

    /// amux-research, 2026-12-24: the served snapshot sampled tmux before the
    /// CLI was up and carried an earlier launch's start failure for three
    /// minutes after SessionStart. A SessionStart newer than the snapshot
    /// clears the failure and reads running; a SessionEnd withdraws it.
    #[test]
    fn a_session_start_after_a_start_failure_clears_it_and_reads_running() {
        let name = "sstart-overlay-probe";
        let stale = json!([{"name": name, "running": false, "status": "", "start_failure":
            {"code": "other", "message": "shell command receipt timed out: setup_running"},
            "idle_stopped_at": 0, "status_evidence": {"projection": {"process_state": "absent"}}}]).to_string();
        // Newer than any snapshot this process could have built.
        let ts = chrono::Utc::now().timestamp() as f64 + 86_400.0;
        note_provider_lifecycle(name, "SessionStart", ts);
        let rows: Vec<Value> = serde_json::from_str(&apply_status_reports(stale.clone())).unwrap();
        assert_eq!(rows[0]["running"], true, "{}", rows[0]);
        assert!(rows[0]["start_failure"].is_null(), "{}", rows[0]);
        assert_eq!(rows[0]["status"], "idle");
        assert_eq!(rows[0]["status_evidence"]["projection"]["process_state"], "running");
        note_provider_lifecycle(name, "SessionEnd", ts + 1.0);
        let rows: Vec<Value> = serde_json::from_str(&apply_status_reports(stale)).unwrap();
        assert_eq!(rows[0]["running"], false, "a SessionEnd withdraws the start");
        assert!(!rows[0]["start_failure"].is_null());
    }

    #[test]
    fn status_blank_when_not_running() {
        let s = signals();
        assert_eq!(s.derive_status("x", false), "");
    }

    #[test]
    fn status_active_on_recent_activity_idle_otherwise() {
        let mut s = signals();
        s.activity.insert("amux-x".into(), 999_970); // 30s ago
        assert_eq!(s.derive_status("x", true), "active");
        s.activity.insert("amux-x".into(), 999_000); // 1000s ago
        assert_eq!(s.derive_status("x", true), "idle");
    }

    #[test]
    fn status_prefers_persisted_transition_including_waiting() {
        let mut s = signals();
        s.activity.insert("amux-x".into(), 999_000);
        s.transitions
            .insert("x".into(), ("waiting".into(), 999_900.0));
        assert_eq!(s.derive_status("x", true), "waiting");
    }

    #[test]
    fn stale_active_transition_demotes_to_idle() {
        let mut s = signals();
        // Transition says active, but the pane has been silent 1000s (>120).
        s.activity.insert("amux-x".into(), 999_000);
        s.transitions
            .insert("x".into(), ("active".into(), 999_100.0));
        assert_eq!(s.derive_status("x", true), "idle");
    }

    #[test]
    fn pre_restart_transition_is_discarded() {
        let mut s = signals();
        s.activity.insert("amux-x".into(), 999_970);
        s.transitions.insert("x".into(), ("waiting".into(), 900.0));
        s.started.insert("x".into(), 999_000.0); // restarted AFTER the event
        assert_eq!(s.derive_status("x", true), "active"); // falls to activity
    }

    #[test]
    fn self_report_overrides_with_asymmetric_freshness() {
        let mut s = signals();
        s.activity.insert("amux-x".into(), 999_970); // scrape would say active
                                                     // A 4h-old idle report STILL wins (idle does not decay, py:20233).
        s.reports = json!({"x": {"state": "idle", "ts": 985_600.0, "source": "stop-hook"}});
        assert_eq!(s.derive_status("x", true), "idle");
        // A 4h-old ACTIVE report licenses nothing (heartbeat lapsed).
        s.reports = json!({"x": {"state": "active", "ts": 985_600.0, "source": "hb"}});
        s.activity.insert("amux-x".into(), 999_000);
        assert_eq!(s.derive_status("x", true), "idle");
        // A fresh waiting report wins over the activity fallback.
        s.reports = json!({"x": {"state": "waiting", "ts": 999_990.0, "source": "hook"}});
        assert_eq!(s.derive_status("x", true), "waiting");
    }

    /// A report from BEFORE the session's last (re)start is a PREVIOUS LIFE
    /// and licenses nothing — live specimen 2026-08-11: board-exp-1 switched
    /// claude -> codex, and its hours-old claude `idle` report (24h idle
    /// window) outranked the codex trust picker on the pane, reading a lane
    /// blocked on input as idle. The control half: the same report with no
    /// restart after it keeps its authority.
    #[test]
    fn a_report_from_before_the_last_restart_is_a_previous_life() {
        let mut s = signals();
        // Pane paints a picker; activity fresh so the pane is admissible.
        s.activity.insert("amux-x".into(), 999_970);
        s.panes.insert("x".into(), "Do you trust this directory?\n\u{203a} 1. Yes, continue\n  2. No, quit\n  Press enter to continue".into());
        // CONTROL: a FRESH idle report (inside the contradiction window) with
        // no restart recorded still wins over the picker on the pane — the
        // report is the D1 authority and this is the report/repaint race.
        //
        // This control used to use a 4h-OLD idle report and expect "idle".
        // That pinned the exact defect the owner hit live on tailspin
        // (2026-08-11): a stale idle outranking a visible AskUserQuestion
        // picker, with him pressing Enter into a lane nothing had flagged as
        // waiting. The waiting-contradiction now lets the pane show through
        // once the report is older than the window, so the control moves
        // INSIDE the window — which is what "no restart, report wins" was
        // always supposed to mean.
        //
        // SUPERSEDED by b7714d33 (2026-09-23): a picker visible on the pane is
        // now NEWER evidence than any hook report, fresh or not, because
        // CLI-owned menus (/model, approvals, trust) open without a hook
        // firing. So even the fresh report yields to the picker here, and it
        // is the picker rule that decides it, not the report's age.
        s.reports = json!({"x": {"state": "idle", "ts": 999_970.0, "source": "stop-hook"}});
        let (status, why) = s.derive_status_explain("x", true);
        assert_eq!(status, "waiting");
        assert_eq!(why["decided_by"], "provider_picker");
        // A STALE idle report (4h) over the same picker: the pane's waiting
        // shows through — no restart needed. This is tonight's fix.
        s.reports = json!({"x": {"state": "idle", "ts": 985_600.0, "source": "stop-hook"}});
        assert_eq!(s.derive_status("x", true), "waiting");
        // The lane restarted AFTER the report (provider switch): the report
        // is void and the pane's waiting shows through.
        s.started.insert("x".into(), 999_000.0);
        assert_eq!(s.derive_status("x", true), "waiting");
    }

    /// A lane parked on a 5xx banner reads `api_error`, not `idle` (The owner
    /// 2026-08-18, @backend). End-to-end through derive_status: the pane shows
    /// the 529 banner with no spinner, so every existing signal says idle and
    /// the override is what lifts it out of the parked bucket where a sweep
    /// cannot find it. The control: a lane actively RETRYING (spinner in the
    /// tail) is genuine work and stays `active` — the override never fires over
    /// active.
    #[test]
    fn a_lane_parked_on_a_5xx_banner_reads_api_error() {
        let mut s = signals();
        s.activity.insert("amux-x".into(), 999_970); // fresh: pane admissible
        s.panes.insert(
            "x".into(),
            "\u{23fa} Running the migration\n\
             \u{23fa} API Error: 529 Overloaded. This is a server-side issue, usually temporary \u{2014} try again in a moment...\n\
             \u{276f} "
                .into(),
        );
        assert_eq!(s.derive_status("x", true), "api_error");
        // CONTROL: actively retrying (spinner present) is genuine work.
        s.panes.insert(
            "x".into(),
            "\u{23fa} API Error: 529 Overloaded. retrying...\n\u{273b} Crunching\u{2026} (3s)\n\u{276f} "
                .into(),
        );
        assert_eq!(s.derive_status("x", true), "active");
    }

    /// gs12-mvs, 2026-10-07: a subagent's permission prompt fired no hook, the
    /// last edge said `active`, and the lane read active for an hour while it
    /// sat on "Do you want to proceed?". The drawn prompt outranks the edge.
    #[test]
    fn a_drawn_permission_prompt_outranks_an_active_report() {
        let mut s = signals();
        s.reports = json!({"pb-x": {"state": "active", "ts": s.now - 900.0, "event": "PostToolUse", "source": "claude-hook"}});
        s.panes.insert("pb-x".into(), "\
 Bash command \u{b7} from the general-purpose agent
 \u{2502} bash -c 'rm -f \"${ZS:?}\"'
 This shell -c script runs rm and could not be checked

 Do you want to proceed?
 \u{276f} 1. Yes
   2. No

 Esc to cancel \u{b7} Tab to amend \u{b7} ctrl+x ctrl+k twice to stop background agents".into());
        let (status, ex) = s.derive_status_explain("pb-x", true);
        assert_eq!(status, "waiting", "{ex}");
        assert_eq!(ex["decided_by"], "pane_permission_prompt", "{ex}");
        assert_eq!(ex["permission_prompt"]["line"], "This shell -c script runs rm and could not be checked");
        assert!(s.active_report_quiet("pb-x"), "a quiet active report gets its pane captured");

        // Answered: the same lane back at a live turn reads its report again.
        s.panes.insert("pb-x".into(), "\u{23fa} Running the tests\n\u{276f}\n\u{23f5}\u{23f5} bypass permissions on \u{b7} esc to interrupt".into());
        assert_ne!(s.derive_status_explain("pb-x", true).1["decided_by"], "pane_permission_prompt");
    }

    /// The same prompt under a native report seconds old (mixpeek-security,
    /// 2026-12-19): the report was applied after the prompt and hid it for 120 s.
    #[test]
    fn a_drawn_permission_prompt_outranks_a_fresh_native_report() {
        let prompt = " This shell -c script runs rm and could not be checked\n\n Do you want to proceed?\n \u{276f} 1. Yes\n   2. No\n\n Esc to cancel";
        for (lane, state) in [("pb-native-idle", "idle"), ("pb-native-active", "active")] {
            let mut s = signals();
            s.started.insert(lane.into(), s.now - 100.0);
            s.reports = json!({lane: {"native_status": true, "state": state, "ts": s.now - 5.0, "event": "Stop"}});
            // No prompt on screen: the native report decides.
            let (status, ex) = s.derive_status_explain(lane, true);
            assert_eq!((status.as_str(), &ex["decided_by"]), (state, &json!("native_hook")), "{ex}");
            s.panes.insert(lane.into(), prompt.into());
            let (status, ex) = s.derive_status_explain(lane, true);
            assert_eq!(status, "waiting", "{ex}");
            assert_eq!(ex["decided_by"], "pane_permission_prompt", "{ex}");
            assert_eq!(ex["permission_prompt"]["outranked"], json!({"status": state, "decided_by": "native_hook"}));
            assert!(s.active_report_quiet(lane), "a prompt on record keeps its pane captured");
            // An interrupt from before this prompt does not hide it either.
            s.reports[lane]["transcript_interrupt_ts"] = json!(s.now - 50.0);
            assert_eq!(s.derive_status_explain(lane, true).0, "waiting");
        }
        // A native `blocked` already says the lane needs a person.
        let lane = "pb-native-blocked";
        let mut s = signals();
        s.started.insert(lane.into(), s.now - 100.0);
        s.reports = json!({lane: {"native_status": true, "state": "blocked", "ts": s.now - 5.0, "event": "PermissionRequest"}});
        s.panes.insert(lane.into(), prompt.into());
        assert_eq!(s.derive_status_explain(lane, true).0, "blocked");
    }

    #[test]
    fn a_fresh_idle_report_outranks_the_subagent_window() {
        // gtm-engine, 2026-08-13 (owner: "says working but it appears done"):
        // the main turn ENDED — a stop-hook posted a fresh idle report and the
        // pane showed "✻ Crunched for 1m 7s" at an empty prompt — but a
        // BACKGROUND subagent had written 30s ago, inside the 240s
        // AMUX_SUBAGENT_WORKING_S window. The subagent contradiction flipped
        // idle->active with NO report-age gate (the pane and waiting
        // contradictions both have one), so the header read WORKING for up to
        // 240s after the turn was done. FAILS on the pre-fix code (active),
        // passes on the gated rule (idle).
        let mut s = signals();
        s.reports = json!({"x": {"state": "idle", "ts": s.now - 30.0, "source": "stop-hook"}});
        s.subagent_activity.insert("x".into(), s.now - 30.0);
        assert_eq!(
            s.derive_status("x", true),
            "idle",
            "a fresh stop-hook idle report (main turn stopped -> foreground \
             subagents finished) outranks the subagent-mtime window"
        );

        // AMUX-2904 PRESERVED: a main turn ACTIVE with foreground subagents has
        // not stopped, so there is NO fresh idle report (idle_report_age None ->
        // unwrap_or(true)) and live subagents still flip idle->active.
        let mut s = signals();
        s.subagent_activity.insert("x".into(), s.now - 30.0);
        assert_eq!(
            s.derive_status("x", true),
            "active",
            "with no fresh idle report, live subagents still flip idle->active"
        );

        // BOUNDED LATE CORRECTION: once the idle report ages past the
        // contradiction window (60s), a still-writing subagent flips it active —
        // the generous window's only documented cost, unchanged by the gate.
        let mut s = signals();
        s.reports = json!({"x": {"state": "idle", "ts": s.now - 120.0, "source": "stop-hook"}});
        s.subagent_activity.insert("x".into(), s.now - 30.0);
        assert_eq!(
            s.derive_status("x", true),
            "active",
            "a stale idle report (past the window) lets live subagents show through"
        );
    }

    #[test]
    fn preview_lines_is_a_filtered_array_of_strings() {
        let raw = "\u{1b}[1mDoing the work\u{1b}[0m\n\
                   ⏵⏵ bypass permissions on\n\
                   ══════════════════════\n\
                   ok\n\
                   Implemented the fix in board.rs\n\
                   x\n";
        let (preview, lines, _) = preview_of(raw);
        // Scalar preview: last intelligible line (skips ⏵⏵, short, low-alnum).
        assert_eq!(preview, "Implemented the fix in board.rs");
        // Array: bars (low alnum ratio), the ⏵⏵ line, and <=2-char lines
        // are dropped; ANSI is stripped from kept lines.
        assert_eq!(
            lines,
            vec!["Doing the work", "Implemented the fix in board.rs"]
        );
    }

    /// Real screens of 2026-12-25: half of each card's five lines were the CLI's own.
    #[test]
    fn preview_lines_are_the_work_and_not_the_clis_notes() {
        let foot = "────────────────\n\u{276f}\u{a0}whats the status\n────────────────\n  joinmixpeek · wk 8%\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n  ⏺ main\n  ◯ general-purpose  Dry-running lane tmp arm\n";
        let (preview, lines, total) = preview_of(&format!(
            "⏺ The role now asks for a shared secret.\n⏺ Bash(cargo test -p amux-server)\n  ⎿  test result: ok. 58 passed\n     … +109 lines (ctrl+o to expand)\n  ⎿  Shell cwd was reset to /Users/me/dev\n     (45s · timeout 10m)\n     (ctrl+b twice to run in background)\n✻ Imagining… (7m 38s · ↓ 7.1k tokens)\n{foot}"));
        assert_eq!(lines, ["⏺ The role now asks for a shared secret.", "⏺ Bash(cargo test -p amux-server)", "⎿  test result: ok. 58 passed"]);
        assert_eq!((preview.as_str(), total), ("test result: ok. 58 passed", 3));
        // Finished: the answer, not how long it took. A question stays whole.
        let (_, lines, _) = preview_of(&format!("⏺ Should I raise the limit?\n  1. Yes, to 2 nodes (45s cold start)\n✻ Cooked for 2m 57s · done 9:55 AM\n{foot}"));
        assert_eq!(lines, ["⏺ Should I raise the limit?", "1. Yes, to 2 nodes (45s cold start)"]);
        // Only its own notes: better than nothing.
        assert_eq!(preview_of(&format!("✻ Imagining… (3s)\n{foot}")).1.len(), 1);
        let (_, lines, _) = preview_of("• Ran the build\n• Handling picker (32m 03s • esc to interrupt) · /ps to view\n  └ Tip: Switch models with /model.\n› Ask Codex to do anything\n  GPT-6.3 Astra max · ~/dev\n  ← for agents · ? for shortcuts\n");
        assert_eq!(lines, ["• Ran the build"]);
    }

    #[test]
    fn preview_skips_status_bar_line() {
        let raw = "Some output text\n\
                   \u{276f}\u{a0}\n\
                   ──────\n\
                   \u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle)\n";
        let (preview, _, _) = preview_of(raw);
        assert_eq!(preview, "Some output text");
    }

    #[test]
    fn preview_lines_falls_back_to_raw_tail_when_nothing_intelligible() {
        // Every line >3 chars with alnum ratio < 0.3 -> nothing intelligible.
        let raw = "════\n────\n╭──╮\n";
        let (_, lines, _) = preview_of(raw);
        // Fallback keeps the stripped non-empty tail lines (py:20314-20316).
        assert_eq!(lines, vec!["════", "────", "╭──╮"]);
    }

    #[test]
    fn preview_truncates_at_python_lengths() {
        let long = "a".repeat(300);
        let (preview, lines, _) = preview_of(&long);
        assert_eq!(preview.chars().count(), 120);
        assert_eq!(lines[0].chars().count(), 200);
    }
}

// ---------------------------------------------------------------------------
// AMUX-2646 — "it is running but says idle".
//
// The frames below are VERBATIM captures of the live fleet on 2026-08-09,
// not constructed ones. That matters: the convenient fixture is convenient
// precisely because it lacks the property that made the incident. Two of
// these were built by hand first and were wrong in ways that would have made
// the suite pass against the bug —
//
//   * a "generating" frame with `esc to interrupt` on the bar. The lane that
//     was actually mislabelled (`amux-rust`) had NO such bar; its only mark
//     was a live spinner. A suite built on the first frame alone would have
//     been green against the specimen it exists for.
//   * an "idle with background agents" frame carrying `esc to interrupt` on
//     the bar — the shape of the theory `pane_bar_says_generating` records
//     itself REJECTING ("empty ❯ + esc to interrupt = idle with background
//     agents"). Whether that frame exists decides whether the override below
//     is safe at all, and it had never been measured either way. It was here:
//     across four live lanes, this Claude Code build prints `esc to interrupt`
//     only while the MAIN turn is generating — an idle lane with two agents
//     shows `⏵⏵ bypass permissions on (shift+tab to cycle) · ← 2 agents` and
//     a completed-turn marker (`✻ Churned for 2m 57s`). So the bar is a sound
//     work signal, and the rejection in that function was right for a reason
//     nobody had confirmed. IDLE_WITH_AGENTS below is the real frame; if a
//     future Claude Code starts painting `esc to interrupt` for background
//     agents, that test goes red and this override needs rethinking, which is
//     the whole point of keeping the frame rather than a paraphrase of it.
// ---------------------------------------------------------------------------

/// What [`ensure_work_dir`] decided about the `dir` field on worker creation.
pub(crate) enum WorkDirOutcome {
    /// Empty (inherit) or already a directory.
    Ok,
    /// Did not exist and was created.
    Created,
    /// Cannot be used, with the sentence the user sees.
    Refused(String),
}

/// The `dir` a create request named, with a leading `~` / `~/` expanded to
/// `$HOME` (long-form-videos, 2026-10-17: typing `~/myrepo` in the new-worker
/// dialog was refused as "not an absolute path"). Expanded HERE, before both
/// the existence check and the env write, so the worker's stored dir is the
/// absolute path rather than a `~` that every later cwd reader would have to
/// expand again. `~user` is left alone and still refused as relative.
pub(crate) fn requested_work_dir(raw: &str) -> String {
    let raw = raw.trim();
    let expanded = crate::api::fs::expanduser(raw).to_string_lossy().into_owned();
    if expanded != raw {
        tracing::info!(target: "amux::work_dir", raw = %raw, dir = %expanded,
            "expanded ~ in new worker's working directory");
    }
    expanded
}

/// Resolve the working directory a new worker asked for, CREATING it when it is
/// missing (owner, 2026-08-22: "it should create the folder/dir if it doesnt
/// exist").
///
/// Refusing was the wrong shape for what the user had just done: naming a
/// directory in the create form IS the instruction for where this worker should
/// work, and answering "it does not exist" hands back a fact they already know,
/// with no way forward except leaving the dialog, running `mkdir -p` by hand and
/// starting over.
///
/// Pure, so the four cases are testable without standing up the router — the
/// handler only maps the outcome to a status code. Three of them are separated
/// deliberately, because the single old message was FALSE about two:
///
/// - exists as a FILE: creation is impossible, and "does not exist" was simply
///   untrue about that path.
/// - creation FAILED (permissions, read-only mount): name which, with the OS
///   error, instead of the generic refusal.
/// - RELATIVE path: still refused, and this is the one restriction added rather
///   than removed. `create_dir_all` on a relative path resolves against the
///   SERVER's cwd, so accepting one would silently create a directory somewhere
///   nobody was looking — a typo would succeed and the worker would run in the
///   wrong place. A relative path does not name a location from here.
pub(crate) fn ensure_work_dir(dir: &str) -> WorkDirOutcome {
    if dir.is_empty() {
        return WorkDirOutcome::Ok;
    }
    let p = std::path::Path::new(dir);
    if p.is_dir() {
        return WorkDirOutcome::Ok;
    }
    if p.exists() {
        return WorkDirOutcome::Refused(format!(
            "'{dir}' exists but is not a directory — pick another working directory"
        ));
    }
    if !p.is_absolute() {
        return WorkDirOutcome::Refused(format!(
            "working directory '{dir}' does not exist and is not an absolute path — give a \
             full path (e.g. /Users/you/Projects/thing) and it will be created"
        ));
    }
    match std::fs::create_dir_all(p) {
        Ok(()) => WorkDirOutcome::Created,
        Err(e) => {
            WorkDirOutcome::Refused(format!("could not create working directory '{dir}': {e}"))
        }
    }
}

#[cfg(test)]
mod status_truth {
    use super::tests::signals;
    use super::*;

    /// Live `amux`, mid-turn: spinner AND `esc to interrupt` on the bar.
    const WORKING_BAR: &str = "\
2436    const _active = document.activeElement;
\u{273b} Doing\u{2026} (3m 56s \u{b7} \u{2193} 6.8k tokens)
\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}
\u{276f}
\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}
  \u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle) \u{b7} esc to interrupt \u{b7} \u{2190} 2 agents";

    /// Live `amux-rust`, mid-turn — THE SPECIMEN. Nothing on the status bar;
    /// the spinner is the only evidence. This is the lane that showed `idle`
    /// on its card for 1076s while it was demonstrably working.
    const WORKING_SPINNER_ONLY: &str = "\
\u{273b} Nesting\u{2026} (4m 24s \u{b7} \u{2193} 6.4k tokens)
\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}
\u{276f} [05:08 PM] this worker is doing work but there isnt anything in inprogress
\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}
  \u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle)";

    /// Live `amux-frustrations`: genuinely idle, two BACKGROUND agents still
    /// running. The completed-turn marker (`for 2m 57s`), an empty composer,
    /// and no `esc to interrupt`. This is the frame that must NOT be read as
    /// work, or every finished lane with agents flips to active forever.
    const IDLE_WITH_AGENTS: &str = "\
  Left at done, not verified \u{2014} live behaviour confirmed.
\u{273b} Churned for 2m 57s
\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}
\u{276f}
\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}
  \u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle) \u{b7} \u{2190} 2 agents";

    /// Live `uitest-a`: the agent exited, tmux session still up.
    const SHELL_PROMPT: &str = "\
tmp$ unset ANTHROPIC_API_KEY
tmp$ claude --model claude-opus-4-6 --dangerously-skip-permissions
Resume this session with:
claude --resume \"uitest-a\"
tmp$";

    /// A permission selector — waiting on a human, not working.
    const WAITING_SELECTOR: &str = "\
Do you want to proceed?
\u{276f} 1. Yes
  2. No, and tell Claude what to do differently (esc)
  \u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle)";

    /// The usage-limit menu (D2). Also a human decision, never work.
    const RATE_LIMIT_MENU: &str = "\
Claude usage limit reached. Your limit will reset at 3pm.
\u{276f} 1. Wait and continue
  2. Switch to a different model";

    /// A herdr lane MID-TURN. herdr refuses a history read while it is
    /// working, so the capture is empty BY DESIGN — the one frame where
    /// "no markers" must not mean "idle".
    const HERDR_MID_TURN: &str = "";

    /// One row of the truth table.
    struct Case {
        what: &'static str,
        /// (state, age_s, source)
        report: Option<(&'static str, f64, &'static str)>,
        /// (state, age_s)
        transition: Option<(&'static str, f64)>,
        pane: Option<&'static str>,
        /// How long ago the pane last painted.
        activity_age_s: f64,
        running: bool,
        expect: &'static str,
    }

    fn run(c: &Case) -> String {
        let mut s = signals();
        s.activity.insert("x".into(), 0); // never matched: keys are `amux-<n>`
        s.activity
            .insert("amux-x".into(), (s.now - c.activity_age_s) as i64);
        if c.running {
            s.running.insert("amux-x".into());
        }
        if let Some((st, age, src)) = c.report {
            s.reports = json!({"x": {"state": st, "ts": s.now - age, "source": src}});
        }
        if let Some((st, age)) = c.transition {
            s.transitions.insert("x".into(), (st.into(), s.now - age));
        }
        if let Some(p) = c.pane {
            s.panes.insert("x".into(), p.into());
        }
        s.derive_status("x", c.running)
    }

    /// AMUX-3434: the explanation must NAME the rule that decided, and its
    /// evidence must be what the verdict actually weighed. The AMUX-3426/2646
    /// specimen (stale idle report + working pane) explains as the
    /// contradiction firing; a FRESH idle report explains as report-trusted
    /// with the gate closed — the two cells a screenshot investigation had to
    /// reconstruct by hand.
    #[test]
    fn status_explain_names_the_deciding_rule_and_its_evidence() {
        let mut s = signals();
        s.activity.insert("amux-x".into(), (s.now - 1.0) as i64);
        s.running.insert("amux-x".into());
        s.reports =
            json!({"x": {"state": "idle", "ts": s.now - 1076.0, "source": "stop-hook-test"}});
        s.panes.insert("x".into(), WORKING_BAR.into());
        let (status, ex) = s.derive_status_explain("x", true);
        assert_eq!(status, "active");
        assert_eq!(
            ex["decided_by"],
            json!("contradiction_pane_generating"),
            "{ex}"
        );
        assert_eq!(ex["report"]["state"], json!("idle"));
        assert_eq!(ex["report"]["applied"], json!(true));
        assert!(ex["report"]["age_s"].as_f64().unwrap() > 1000.0, "{ex}");
        assert!(
            ex["report"]["trust_window_s"].as_f64().unwrap() > 0.0,
            "{ex}"
        );
        assert_eq!(ex["idle_contradiction_gate_open"], json!(true), "{ex}");
        assert_eq!(ex["pane"]["says_working"], json!(true), "{ex}");

        // A FRESH idle report: trusted, gate closed, no contradiction — the
        // report/repaint race grace window, now legible.
        let mut s = signals();
        s.activity.insert("amux-x".into(), (s.now - 1.0) as i64);
        s.running.insert("amux-x".into());
        s.reports = json!({"x": {"state": "idle", "ts": s.now - 3.0, "source": "stop-hook"}});
        s.panes.insert("x".into(), WORKING_BAR.into());
        let (status, ex) = s.derive_status_explain("x", true);
        assert_eq!(status, "idle");
        assert_eq!(ex["decided_by"], json!("report"), "{ex}");
        assert_eq!(ex["idle_contradiction_gate_open"], json!(false), "{ex}");

        // Not running explains itself rather than returning a bare "".
        let s = signals();
        let (status, ex) = s.derive_status_explain("x", false);
        assert_eq!(status, "");
        assert_eq!(ex["decided_by"], json!("not_running"));
    }

    #[test]
    fn a_model_reported_under_the_last_provider_is_not_shown_under_this_one() {
        assert!(!model_may_run_on("gpt-6.1-sol", "claude") && !model_may_run_on("gpt-6.1-sol", ""));
        assert!(!model_may_run_on("claude-sonnet-5-5", "codex") && !model_may_run_on("gemini-4-pro", "grok"));
        assert!(!model_may_run_on("o3", "claude") && !model_may_run_on("o4-mini", "gemini") && model_may_run_on("o3-pro", "codex"));
        assert!(model_may_run_on("opus", "claude"), "a Claude alias starting with o is not OpenAI's");
        assert!(model_may_run_on("claude-opus-5-5", "claude") && model_may_run_on("opus", "claude"));
        assert!(model_may_run_on("gpt-6.1-sol", "codex") && model_may_run_on("claude-opus-5-5", "opencode"));
    }

    #[test]
    fn codex_hook_review_is_waiting_even_after_an_idle_hook() {
        let frame = "Hooks need review\n10 hooks are new or changed.\nHooks can run outside the sandbox after you trust them.\n› 1. Review hooks\n2. Trust all and continue\n3. Continue without trusting (hooks won't run)\nPress enter to confirm or esc to go back";
        assert_eq!(
            crate::api::session_verbs::detect_claude_status(frame),
            "waiting"
        );
        let mut s = signals();
        s.running.insert("amux-x".into());
        s.activity.insert("amux-x".into(), s.now as i64);
        s.panes.insert("x".into(), frame.into());
        s.reports = json!({"x":{"native_status":true,"state":"idle","ts":s.now-5.0}});
        let (status, why) = s.derive_status_explain("x", true);
        assert_eq!(status, "waiting", "{why}");
        assert_eq!(why["decided_by"], "provider_picker");
        assert_ne!(
            crate::api::session_verbs::detect_claude_status(&format!("{frame}\n›")),
            "waiting"
        );
    }

    #[test]
    fn native_hooks_lead_older_rollouts_and_yield_to_newer_evidence() {
        let mut s = signals();
        let lane = "native-test";
        s.started.insert(lane.into(), s.now - 100.0);
        s.reports = json!({lane: {"native_status":true,"state":"blocked","ts":s.now - 1.0,"source":"codex-hook","event":"PermissionRequest","sequence":4}});
        s.codex_turns.insert(
            lane.into(),
            crate::api::session_verbs::CodexTurnSignal {
                state: "active".into(),
                ts: s.now - 10.0,
                heartbeat_ts: s.now,
                boundary: "task_started".into(),
                rollout_file: None,
            },
        );
        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(status, "blocked", "{ex}");
        assert_eq!(ex["decided_by"], "native_hook");
        assert_eq!(ex["report"]["sequence"], 4);
        // Completion after a lost hook still heals from the native transcript.
        let signal = s.codex_turns.get_mut(lane).unwrap();
        signal.state = "idle".into();
        signal.ts = s.now;
        assert_eq!(s.derive_status_explain(lane, true).0, "idle");
        // Killed processes always beat the last hook.
        assert_eq!(
            s.derive_status_explain(lane, false).1["decided_by"],
            "not_running"
        );
        s.reports[lane]["ts"] = json!(s.now - 200.0);
        assert_ne!(
            s.derive_status_explain(lane, true).1["decided_by"],
            "native_hook"
        );
    }

    #[test]
    fn native_claude_question_cancel_overrides_its_older_notification() {
        let mut s = signals();
        let lane = "claude-question";
        s.started.insert(lane.into(), s.now - 100.0);
        s.reports = json!({lane:{"native_status":true,"state":"waiting","ts":s.now - 10.0,"transcript_interrupt_ts":s.now - 1.0}});
        let (status, explain) = s.derive_status_explain(lane, true);
        assert_eq!(status, "idle");
        assert_eq!(explain["decided_by"], "claude_transcript_interrupt");
        s.started.insert(lane.into(), s.now);
        assert_ne!(
            s.derive_status_explain(lane, true).1["decided_by"],
            "claude_transcript_interrupt"
        );
    }

    #[test]
    fn native_parent_stop_does_not_hide_claude_background_shell() {
        let mut s = signals();
        let lane = "claude-shell";
        s.started.insert(lane.into(), s.now - 100.0);
        s.activity.insert(format!("amux-{lane}"), s.now as i64);
        s.reports =
            json!({lane:{"native_status":true,"state":"idle","ts":s.now - 1.0,"event":"Stop"}});
        s.panes.insert(lane.into(), "✻ Baked for 7s · done 9:52 PM · 1 shell still running\n❯\n  ⏸ manual mode on · 1 shell · ← 5 agents".into());
        assert_eq!(s.derive_status_explain(lane, true).0, "active");
        s.panes.insert(lane.into(), "✻ Baked for 7s · done 9:52 PM · 1 shell still running\n❯\n  ⏸ manual mode on · ? for shortcuts · ← 5 agents".into());
        assert_eq!(s.derive_status_explain(lane, true).0, "idle");
        s.panes.insert(
            lane.into(),
            "❯ Text saying 1 shell\n  ⏸ manual mode on · 0 shells".into(),
        );
        assert_eq!(s.derive_status_explain(lane, true).0, "idle");
    }

    #[test]
    fn codex_rollout_lifecycle_overrides_stale_tmux_activity() {
        let mut s = signals();
        s.running.insert("amux-codex-lane".into());
        s.activity
            .insert("amux-codex-lane".into(), (s.now - 2_500.0) as i64);
        s.started.insert("codex-lane".into(), s.now - 300.0);
        s.codex_turns.insert(
            "codex-lane".into(),
            crate::api::session_verbs::CodexTurnSignal {
                state: "active".into(),
                ts: s.now - 120.0,
                heartbeat_ts: s.now - 2.0,
                boundary: "task_started".into(),
                rollout_file: Some("rollout-codex-lane.jsonl".into()),
            },
        );
        let (status, ex) = s.derive_status_explain("codex-lane", true);
        assert_eq!(
            status, "active",
            "structured turn-start must beat a 41-minute-old tmux clock: {ex}"
        );
        assert_eq!(ex["decided_by"], json!("codex_rollout"));
        assert_eq!(ex["codex_rollout"]["applied"], json!(true));
        assert_eq!(
            ex["codex_rollout"]["rollout_file"],
            json!("rollout-codex-lane.jsonl")
        );

        let signal = s.codex_turns.get_mut("codex-lane").unwrap();
        signal.state = "idle".into();
        signal.boundary = "task_complete".into();
        let (status, ex) = s.derive_status_explain("codex-lane", true);
        assert_eq!(
            status, "idle",
            "task-complete is the provider's terminal truth: {ex}"
        );
        assert_eq!(ex["decided_by"], json!("codex_rollout"));

        s.started.insert("codex-lane".into(), s.now - 10.0);
        let (status, ex) = s.derive_status_explain("codex-lane", true);
        assert_eq!(
            status, "idle",
            "pre-restart rollout evidence must be ignored: {ex}"
        );
        assert_eq!(ex["codex_rollout"]["applied"], json!(false));
        assert_ne!(ex["decided_by"], json!("codex_rollout"));
    }

    /// Wingtip live acceptance, 2026-09-08: the parent Codex turn had stopped
    /// producing provider events 56 minutes earlier and both named subagents
    /// were historical, but Codex kept repainting `Working (11h 27m)`. Pane
    /// mtime and churn therefore looked fresh forever. The worker is active
    /// only with a bounded rollout heartbeat or a process below native Codex.
    #[test]
    fn stale_codex_parent_and_historical_children_cannot_hold_working() {
        let lane = "wingtip";
        let frame = "\
• Interacted with `/root/video_media_hydration_fix`
• Interacted with `/root/cache_invalidation_root`
• Working (11h 27m • esc to interrupt)
› Ask Codex to do anything
  gpt-6-astra xhigh · ~/Dev/mixpeek/customers/wingtip";
        let mut s = signals();
        s.running.insert(format!("amux-{lane}"));
        s.started.insert(lane.into(), s.now - 12.0 * 3600.0);
        // The footer counter repaints every second even though no work event
        // has landed for nearly an hour.
        s.activity
            .insert(format!("amux-{lane}"), (s.now - 1.0) as i64);
        s.panes.insert(lane.into(), frame.into());
        s.reports = json!({lane: {
            "state": "idle", "ts": s.now - 13.0 * 3600.0,
            "subagents": {"count": 0, "live_ids": []}
        }});
        s.codex_turns.insert(
            lane.into(),
            crate::api::session_verbs::CodexTurnSignal {
                state: "active".into(),
                ts: s.now - 11.5 * 3600.0,
                heartbeat_ts: s.now - 56.0 * 60.0,
                boundary: "task_started".into(),
                rollout_file: None,
            },
        );

        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(
            status, "idle",
            "stale provider chrome is not a current turn: {ex}"
        );
        assert_eq!(
            ex["decided_by"],
            json!("codex_stale_active_refused"),
            "{ex}"
        );
        assert_eq!(ex["codex_rollout"]["heartbeat_fresh"], json!(false), "{ex}");
        assert_eq!(
            ex["codex_rollout"]["tool_child_running"],
            json!(false),
            "{ex}"
        );
        assert_eq!(ex["subagents_live"], json!(0), "{ex}");

        s.provider_child_activity.insert(lane.into());
        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(
            status, "active",
            "a real tool descendant is positive live evidence: {ex}"
        );
        assert_eq!(
            ex["codex_rollout"]["tool_child_running"],
            json!(true),
            "{ex}"
        );
    }

    #[test]
    fn quiet_hookless_gemini_still_has_a_measurable_boundary() {
        let mut s = signals();
        let lane = "gemini-boundary";
        s.hookless_workers.insert(lane.into());
        let frame = include_str!("../../tests/fixtures/boundary/gemini-0.58-idle.txt");
        s.running.insert(format!("amux-{lane}"));
        s.activity
            .insert(format!("amux-{lane}"), (s.now - 7200.0) as i64);
        s.panes.insert(lane.into(), frame.into());
        assert!(
            s.pane_probe_candidate(lane),
            "a quiet hookless worker must still be probed"
        );
        assert_eq!(s.turn_boundary_status(lane).as_deref(), Some("idle"));
        s.panes.insert(
            lane.into(),
            format!("⠙ Thinking... (esc to cancel, 9s)\n{frame}"),
        );
        assert_ne!(s.turn_boundary_status(lane).as_deref(), Some("idle"));
        s.panes.insert(lane.into(), String::new());
        assert!(s.turn_boundary_status(lane).is_none());
        s.panes.clear();
        assert!(s.turn_boundary_status(lane).is_none());
    }

    #[test]
    fn fresh_claude_without_a_hook_keeps_its_quiet_composer_observable() {
        let mut s = signals();
        let lane = "fresh-claude";
        s.running.insert(format!("amux-{lane}"));
        s.activity
            .insert(format!("amux-{lane}"), (s.now - 7200.0) as i64);
        assert!(no_current_hook_report(None, s.now - 100.0));
        assert!(no_current_hook_report(
            Some(&json!({"state":"idle","ts":s.now-200.0})),
            s.now - 100.0
        ));
        assert!(!no_current_hook_report(
            Some(&json!({"state":"idle","ts":s.now-50.0})),
            s.now - 100.0
        ));
        if no_current_hook_report(None, s.now - 100.0) {
            s.hookless_workers.insert(lane.into());
        }
        s.panes.insert(lane.into(),"Claude Code\n❯ \n────────────────────\n⏵⏵ bypass permissions on (shift+tab to cycle) · ← 5 agents".into());
        assert_eq!(s.turn_boundary_status(lane).as_deref(), Some("idle"));
        s.panes.insert(lane.into(), WORKING_BAR.into());
        assert_ne!(s.turn_boundary_status(lane).as_deref(), Some("idle"));
        s.panes.insert(lane.into(), String::new());
        assert!(s.turn_boundary_status(lane).is_none());
    }

    #[test]
    fn expired_hook_keeps_fallback_observable_without_authorizing_unknown_or_busy_panes() {
        for state in ["active", "blocked", "idle"] {
            let mut s = signals();
            let lane = "expired-hook";
            s.running.insert(format!("amux-{lane}"));
            s.started.insert(lane.into(), s.now - 200_000.0);
            s.activity
                .insert(format!("amux-{lane}"), (s.now - 7200.0) as i64);
            s.reports =
                json!({lane: {"state":state,"ts":s.now - 100_000.0,"subagents":{"count":0}}});
            assert!(
                s.pane_probe_candidate(lane),
                "expired {state} must not suppress the fallback measurement"
            );
            assert!(
                s.turn_boundary_status(lane).is_none(),
                "an absent capture is not idle evidence"
            );
            s.panes.insert(lane.into(), "Claude Code\n❯ \n────────────────────\n⏵⏵ bypass permissions on (shift+tab to cycle)".into());
            assert_eq!(
                s.turn_boundary_status(lane).as_deref(),
                Some("idle"),
                "expired {state}"
            );
            s.panes.insert(lane.into(), WORKING_BAR.into());
            assert_ne!(
                s.turn_boundary_status(lane).as_deref(),
                Some("idle"),
                "busy {state}"
            );
            s.panes
                .insert(lane.into(), "unrecognized provider output".into());
            assert!(s.turn_boundary_status(lane).is_none(), "unknown {state}");
            s.panes.insert(lane.into(), String::new());
            assert!(s.turn_boundary_status(lane).is_none(), "empty {state}");
        }
    }

    #[test]
    fn boundary_and_workers_share_structured_codex_truth_and_fail_closed() {
        let mut s = signals();
        let lane = "boundary";
        s.running.insert(format!("amux-{lane}"));
        s.activity.insert(format!("amux-{lane}"), s.now as i64);
        s.started.insert(lane.into(), s.now - 7200.0);
        s.reports = json!({lane: {"state":"idle", "ts":s.now - 7300.0, "subagents":{"count":0}}});
        s.panes.insert(lane.into(), "• Working (1h • esc to interrupt)\n› Ask Codex to do anything\n  gpt-6-astra xhigh · /tmp".into());
        s.codex_turns.insert(
            lane.into(),
            crate::api::session_verbs::CodexTurnSignal {
                state: "active".into(),
                ts: s.now - 3600.0,
                heartbeat_ts: s.now - 3500.0,
                boundary: "task_started".into(),
                rollout_file: None,
            },
        );
        assert_eq!(s.turn_boundary_status(lane).as_deref(), Some("idle"));
        assert_eq!(s.derive_status(lane, true), "idle");
        s.provider_children_measured = false;
        assert_eq!(
            s.turn_boundary_status(lane).as_deref(),
            Some("active"),
            "missing process probe must hold"
        );
        s.provider_children_measured = true;
        s.codex_turns.get_mut(lane).unwrap().heartbeat_ts = s.now;
        assert_eq!(s.turn_boundary_status(lane).as_deref(), Some("active"));
        s.codex_turns.get_mut(lane).unwrap().heartbeat_ts = s.now - 3500.0;
        s.provider_child_activity.insert(lane.into());
        assert_eq!(s.turn_boundary_status(lane).as_deref(), Some("active"));
        s.provider_child_activity.clear();
        s.reports[lane]["subagents"]["count"] = json!(1);
        assert_eq!(s.turn_boundary_status(lane).as_deref(), Some("active"));
        s.reports[lane]["subagents"]["count"] = json!(0);
        for edge in ["task_complete", "turn_aborted"] {
            let signal = s.codex_turns.get_mut(lane).unwrap();
            signal.state = "idle".into();
            signal.boundary = edge.into();
            assert_eq!(
                s.turn_boundary_status(lane).as_deref(),
                Some("idle"),
                "{edge}"
            );
        }
        s.codex_turns.clear();
        s.panes.clear();
        s.reports = json!({});
        assert!(
            s.turn_boundary_status(lane).is_none(),
            "no structured or pane evidence is not permission"
        );
        s.running.clear();
        assert!(s.turn_boundary_status(lane).is_none());
    }

    #[test]
    fn codex_tool_child_is_resolved_below_provider_not_from_provider_existence() {
        let roots = vec![("wingtip".to_string(), "100".to_string())];
        let idle = "100 1 S bash\n110 100 S node\n120 110 S /opt/codex\n";
        assert!(sessions_with_codex_tool_children(&roots, idle).is_empty());
        let sleeping_helper = format!("{idle}125 120 S mcp-server\n");
        assert!(sessions_with_codex_tool_children(&roots, &sleeping_helper).is_empty());
        let active = format!("{sleeping_helper}130 120 S cargo\n131 130 R rustc\n");
        assert_eq!(
            sessions_with_codex_tool_children(&roots, &active),
            BTreeSet::from(["wingtip".to_string()])
        );
    }

    #[test]
    fn a_codex_interrupted_turn_is_a_durable_terminal_edge_at_the_prompt() {
        // ATE-45 live frame, 2026-09-04 16:28. The pane had returned to the
        // provider's empty prompt, but the rollout's latest recognized event
        // was still task_started because the real `turn_aborted` edge was
        // ignored. That pinned both Workers surfaces WORKING until another turn
        // eventually completed. The rollout boundary, not an mtime grace, owns
        // this answer.
        let lane = "ate45-codex-interrupted";
        let frame = "\
• Confirmed: b228d3dc is on origin/main, and live /health reports descendant commit b228d3dc1f03173fbccd07d7a36e0fbcdf10c5ef (build 73beeb35e4a579e2). Awaiting your browser reruns.

• Ran amux board discard ATE-52 --outcome-stdin
  └ ATE-52 → discarded

■ Conversation interrupted - tell the model what to do differently. Something went wrong? Hit `/feedback` to report the issue.

› Ask Codex to do anything

  gpt-5.6-sol xhigh · ~/Dev/amux · Main [default]";
        let mut s = signals();
        s.activity
            .insert(format!("amux-{lane}"), (s.now - 1.0) as i64);
        s.running.insert(format!("amux-{lane}"));
        s.started.insert(lane.into(), s.now - 300.0);
        s.reports = json!({lane: {
            "state": "idle", "ts": s.now - 1607.0, "source": "stop-hook"
        }});
        s.panes.insert(lane.into(), frame.into());
        s.codex_turns.insert(
            lane.into(),
            crate::api::session_verbs::CodexTurnSignal {
                state: "idle".into(),
                ts: s.now - 1.0,
                heartbeat_ts: s.now - 1.0,
                boundary: "turn_aborted".into(),
                rollout_file: None,
            },
        );

        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(
            status, "idle",
            "turn_aborted must close the live rollout: {ex}"
        );
        assert_eq!(ex["decided_by"], json!("codex_rollout"), "{ex}");
        assert_eq!(
            ex["codex_rollout"]["boundary"],
            json!("turn_aborted"),
            "{ex}"
        );
        assert_eq!(ex["subagents_live"], serde_json::Value::Null, "{ex}");
        assert_eq!(ex["provider_background_working"], json!(false), "{ex}");
        assert_eq!(ex["subagents_working"], json!(false), "{ex}");
    }

    // ── AMUX-3896: a FRESH idle claim is falsifiable too ────────────────────
    //
    // The owner, 2026-08-29 22:54: "tailspin worker says idle but its not". That
    // lane's own status-explain history holds the derivation: status=idle,
    // decided_by=report, a stop-hook `idle` 8.8s old, over a pane with a spinner
    // and 20 distinct content frames. It read idle for 49s while generating,
    // because the contradiction window (60s) refuses the pane's evidence until
    // the claim is a minute old — and the normal amux flow (turn ends, next turn
    // starts at once from queued input or standing orders) lives entirely inside
    // that minute. 8 of 57 running lanes carried the same shape when sampled.
    //
    // These three cases are the whole discriminator: work redraws AFTER the
    // claim, a stale post-Stop frame does not, and frames from BEFORE the claim
    // are the finished turn's and may never vote.

    /// One planted frame per element, spaced 1s apart, ending `newest_age_s`
    /// ago. Distinct `body` values are what make a frame count as a redraw —
    /// `pane_content_hash` ignores the bottom bar, so the varying line has to be
    /// above it.
    fn plant_frames(lane: &str, now: f64, bodies: &[&str], newest_age_s: f64) {
        for (i, b) in bodies.iter().rev().enumerate() {
            let frame = format!(
                "{b}\n\u{273b} Doing\u{2026} (3m 56s \u{b7} \u{2193} 6.8k tokens)\n\
                 \u{2500}\u{2500}\u{2500}\u{2500}\n\u{276f}\n\u{2500}\u{2500}\u{2500}\u{2500}\n\
                 \u{23f5}\u{23f5} bypass permissions on \u{b7} esc to interrupt \u{b7} \u{2190} 2 agents"
            );
            super::note_pane_frame(lane, &frame, now - newest_age_s - i as f64, 600.0);
        }
    }

    fn fresh_idle_lane(lane: &str, claim_age_s: f64) -> FleetSignals {
        let mut s = signals();
        s.activity
            .insert(format!("amux-{lane}"), (s.now - 1.0) as i64);
        s.running.insert(format!("amux-{lane}"));
        s.reports =
            json!({lane: {"state": "idle", "ts": s.now - claim_age_s, "source": "stop-hook"}});
        s.panes.insert(lane.into(), WORKING_BAR.into());
        s
    }

    /// THE FIX. A spinner plus two distinct frames recorded since the claim is
    /// evidence a frozen frame cannot manufacture, so the lane reads working —
    /// and the verdict names the narrow rule, not the aged one.
    #[test]
    fn a_fresh_idle_claim_loses_to_a_pane_that_redrew_since_the_claim() {
        let lane = "t3896-redrew";
        let s = fresh_idle_lane(lane, 9.0);
        plant_frames(lane, s.now, &["frame one", "frame two"], 1.0);
        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(
            status, "active",
            "a generating lane must not read idle: {ex}"
        );
        assert_eq!(
            ex["decided_by"],
            json!("contradiction_pane_redrew_since_claim"),
            "{ex}"
        );
        assert_eq!(
            ex["idle_contradiction_gate_open"],
            json!(false),
            "the 60s gate is still shut: {ex}"
        );
        assert_eq!(ex["fresh_idle_contradicted"], json!(true), "{ex}");
        assert!(ex["churn_since_claim"].as_u64().unwrap() >= 2, "{ex}");
    }

    /// AMUX-4024, THE FALSE IDLE. A lane blocked on a BACKGROUND agent, with a
    /// fresh stop-hook `idle` — which is not a contradiction but the expected
    /// pair, because yielding to a background agent ends the main turn and
    /// fires the stop hook while the agent keeps running.
    ///
    /// The owner, 2026-08-30: tailspin read IDLE with its pane on "Waiting for 1
    /// background agent to finish". The pane is deliberately IDLE_WITH_AGENTS
    /// here — no spinner, nothing for a string rule to find, which is what such
    /// a lane actually looks like once the main loop stops generating. The
    /// reported count is the only evidence, and it must not have to wait out
    /// the 60s window.
    /// mixpeek-general, 2026-11-08 ("This status is wrong"): three lost
    /// SubagentStop events left a reported count of 3 in a report 36h old,
    /// over transcripts silent for 114h, and the lane read WORKING with an
    /// AGENTS badge indefinitely. A count is believed while its report is
    /// inside the idle trust window; past it the transcripts decide.
    #[test]
    fn a_subagent_count_nobody_renewed_in_a_day_does_not_keep_a_lane_working() {
        let lane = "t-subagent-leak";
        let mut s = fresh_idle_lane(lane, 9.0);
        s.reports[lane]["subagents"] = json!({"count": 3, "live_ids": ["a", "b", "c"]});
        assert!(s.subagents_working(lane), "a fresh report's count is believed");
        s.reports[lane]["ts"] = json!(s.now - 129_000.0);
        s.subagent_activity.insert(lane.into(), s.now - 410_000.0);
        assert!(!s.subagents_working(lane), "a day-old count over silent transcripts is a leak");
        // The whole derivation agrees: a fresh idle report over an old leaked
        // count reads idle, not structured_live_children.
        s.reports[lane]["ts"] = json!(s.now - 9.0);
        s.reports[lane]["subagents"]["ts"] = json!(s.now - 129_000.0);
        s.panes.insert(lane.into(), IDLE_WITH_AGENTS.into());
        let (status, ex) = s.derive_status_explain(lane, true);
        assert_ne!(ex["decided_by"], json!("structured_live_children"), "{ex}");
        assert_eq!(status, "idle", "{ex}");
        // A subagent still writing its transcript keeps the lane working anyway.
        s.subagent_activity.insert(lane.into(), s.now - 30.0);
        assert!(s.subagents_working(lane));
    }

    #[test]
    fn a_reported_live_subagent_beats_a_fresh_idle_claim() {
        let lane = "t4024-bg";
        let mut s = fresh_idle_lane(lane, 9.0);
        s.panes.insert(lane.into(), IDLE_WITH_AGENTS.into());
        s.reports[lane]["subagents"] =
            json!({"count": 1, "live_ids": ["explore-live"], "ts": s.now - 3.0});
        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(
            status, "active",
            "a lane waiting on a background agent is not idle: {ex}"
        );
        assert_eq!(
            ex["decided_by"],
            json!("contradiction_subagents_reported_live"),
            "{ex}"
        );
        assert_eq!(
            ex["idle_contradiction_gate_open"],
            json!(false),
            "the 60s gate is still shut: {ex}"
        );
        assert_eq!(
            ex["subagents_live"],
            json!(1),
            "the count is the evidence: {ex}"
        );
        assert_eq!(ex["subagent_live_ids"], json!(["explore-live"]), "{ex}");
    }

    /// AMUX-4024, THE FALSE WORKING — the same card's other direction, and the
    /// reason the count has to be authoritative rather than OR'd.
    ///
    /// The owner, 2026-09-02: mvs-pitr showed WORKING and an AGENTS badge over an
    /// empty composer. Its agents had finished; their transcripts were merely
    /// still inside the 240s mtime window, and `decided_by` was
    /// `contradiction_subagents_working` on nothing else. A lane that REPORTS
    /// zero live subagents is telling us the window is stale, so the window
    /// must lose.
    #[test]
    fn a_reported_zero_count_beats_a_warm_subagent_mtime() {
        let mut s = signals();
        let lane = "t4024-finished";
        s.activity
            .insert(format!("amux-{lane}"), (s.now - 1.0) as i64);
        s.running.insert(format!("amux-{lane}"));
        s.reports = json!({lane: {"state": "idle", "ts": s.now - 1076.0, "source": "stop-hook"}});
        // A transcript written 20s ago — well inside the 240s window, and on its
        // own enough to pin the lane WORKING for four minutes.
        s.subagent_activity.insert(lane.into(), s.now - 20.0);
        assert!(
            s.subagents_working(lane),
            "control: the warm mtime alone reads as working"
        );

        s.reports[lane]["subagents"] = json!({"count": 0, "ts": s.now - 5.0});
        assert!(
            !s.subagents_working(lane),
            "a reported zero must override the warm mtime"
        );
        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(
            status, "idle",
            "finished agents must not pin a lane WORKING: {ex}"
        );
        assert_eq!(ex["subagents_live"], json!(0), "{ex}");
    }

    #[test]
    fn a_final_prompt_after_background_wait_does_not_override_idle() {
        // ATE-45 live Wingtip acceptance, including the provider's retained
        // agent-count footer. The capture-shell card is attached later in
        // build_array and never participates in this derivation; its presence
        // cannot turn a terminal pane back into runtime work.
        let lane = "ate45-wingtip-complete";
        let mut s = fresh_idle_lane(lane, 4.0);
        s.reports[lane]["subagents"] = json!({"count": 0, "live_ids": []});
        s.panes.insert(
            lane.into(),
            "\
\u{2736} Waiting for 1 background agent to finish
\u{23fa} Agent \"Post-fix status verification\" finished \u{b7} 16s
\u{23fa} The background Explore agent finished and returned CLAUDE-POSTFIX-DONE.
CLAUDE-POSTFIX-COMPLETE
\u{273b} Churned for 23s \u{b7} done 3:40 PM
\u{276f}\u{a0}
\u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle) \u{b7} \u{2190} 2 agents"
                .into(),
        );
        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(
            status, "idle",
            "the later terminal boundary must keep the lane idle: {ex}"
        );
        assert_eq!(ex["provider_background_working"], json!(false), "{ex}");
        assert_eq!(ex["subagents_live"], json!(0), "{ex}");
        assert_eq!(ex["decided_by"], json!("report"), "{ex}");
    }

    /// The blast radius of making the count authoritative, stated as a test: a
    /// lane that reports NO count at all (gemini, codex, any hookless runtime)
    /// is pure mtime exactly as before. Without this, "authoritative" could
    /// quietly mean "lanes we cannot hook always read idle".
    #[test]
    fn a_lane_that_reports_no_count_still_uses_the_mtime_window() {
        let mut s = signals();
        let lane = "t4024-hookless";
        s.reports = json!({lane: {"state": "idle", "ts": s.now - 1076.0, "source": "stop-hook"}});
        s.subagent_activity.insert(lane.into(), s.now - 90.0);
        assert_eq!(
            s.reported_subagent_count(lane),
            None,
            "fixture: this lane reports no count"
        );
        assert!(
            s.subagents_working(lane),
            "a hookless lane must still read its mtime window"
        );
    }

    /// THE RACE THE WINDOW EXISTS FOR, WHICH MUST KEEP WINNING. The live
    /// specimens at 0.6s and 0.7s are a stop-hook landing while the just-drawn
    /// frame is still on screen. A frozen frame hashes the same however often it
    /// is sampled, so it can never reach two distinct contents.
    #[test]
    fn a_frozen_post_stop_frame_does_not_falsify_a_fresh_idle_claim() {
        let lane = "t3896-frozen";
        let s = fresh_idle_lane(lane, 0.7);
        // Sampled four times, same content every time — which is what "stale"
        // means. Planting one distinct body four times is the point.
        plant_frames(lane, s.now, &["same", "same", "same", "same"], 0.1);
        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(status, "idle", "a stale frame must not read as work: {ex}");
        assert_eq!(ex["decided_by"], json!("report"), "{ex}");
        assert_eq!(ex["fresh_idle_contradicted"], json!(false), "{ex}");
        assert_eq!(ex["churn_since_claim"], json!(1), "{ex}");
    }

    /// THE WINDOW HAS TO START AT THE CLAIM. Frames from before it belong to the
    /// turn the lane just finished; counting them would make every stop-hook
    /// look like live work and turn the fix into "no idle status at all".
    #[test]
    fn frames_from_before_the_claim_do_not_count_as_redrawing_since_it() {
        let lane = "t3896-before";
        let s = fresh_idle_lane(lane, 5.0);
        // Four distinct frames, all older than the 5s-old claim.
        plant_frames(lane, s.now, &["a", "b", "c", "d"], 8.0);
        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(
            status, "idle",
            "the finished turn's own frames are not evidence: {ex}"
        );
        assert_eq!(ex["churn_since_claim"], json!(0), "{ex}");
        assert_eq!(ex["fresh_idle_contradicted"], json!(false), "{ex}");
    }

    /// A REDRAWING PANE IS NOT ENOUGH ON ITS OWN. Churn is content-only and a
    /// human typing at the composer also changes content; the gate requires a
    /// SPINNER in the same frame, so a genuinely idle lane whose pane is
    /// changing stays idle. Without this the fix would flip lanes that just
    /// finished and are being typed into.
    #[test]
    fn churn_without_a_spinner_does_not_falsify_a_fresh_idle_claim() {
        let lane = "t3896-nospinner";
        let mut s = fresh_idle_lane(lane, 9.0);
        s.panes.insert(lane.into(), IDLE_WITH_AGENTS.into());
        plant_frames(lane, s.now, &["frame one", "frame two", "frame three"], 1.0);
        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(
            crate::api::session_verbs::detect_claude_status(IDLE_WITH_AGENTS),
            "idle",
            "fixture guard: this pane must not detect as active, or the test proves nothing"
        );
        assert_eq!(
            status, "idle",
            "content churn alone is not a generating turn: {ex}"
        );
        assert_eq!(ex["fresh_idle_contradicted"], json!(false), "{ex}");
    }

    /// AMUX-3756. The status badge and the turn-boundary gate must reach the
    /// same verdict about the same stored report.
    ///
    /// The bug was not that either side was wrong in isolation. `derive_status`
    /// judged the report and published `applied:false`; the gate on auto-pickup
    /// / nudges / steering read the same row and asked only `state == "idle"`.
    /// A stuck `active` report therefore showed IDLE on the dashboard and
    /// `mid-turn` to the drive loop — permanently, because the only thing that
    /// writes a new report is a turn and the only thing that starts a turn on a
    /// lane the loop refuses to touch is a human typing at it.
    ///
    /// The cells below are the four lanes MEASURED in that state on 2026-08-26,
    /// with their real ages. Each carries the drive loop's old answer beside the
    /// new one, so the row that used to deadlock is named rather than implied.
    #[test]
    fn the_boundary_gate_and_the_badge_judge_a_report_the_same_way() {
        let now = 1_787_766_000.0;
        let born = now - 400_000.0; // every lane started well before its report
                                    // (state, age_s, applies?, lane it was measured on)
        let cells: &[(&str, f64, bool, &str)] = &[
            (
                "active",
                214_567.0,
                false,
                "ai-video-editor (59.5h, prompt-hook)",
            ),
            (
                "active",
                221_356.0,
                false,
                "creative-dna (61.4h, tool-hook)",
            ),
            (
                "active",
                22_952.0,
                false,
                "mixpeek-autopilot (6.4h, prompt-hook)",
            ),
            ("active", 3_390.0, false, "primer (56m, tool-hook)"),
            (
                "active",
                9.0,
                true,
                "tailspin — genuinely mid-turn, must stay held",
            ),
            // THE CELLS THAT ISOLATE `stale_active` FROM THE TRUST WINDOW.
            // Every measured lane above is also past the 1800s active window,
            // so without these three the whole `stale_active` leg could be
            // deleted and this test would stay green — verified by mutation,
            // which is the only reason they exist. An `active` report is
            // refreshed by the tool hook on every tool call, so silence past
            // the 120s heartbeat means the turn died; without this leg the
            // deadlock window is 30 minutes rather than 2.
            (
                "active",
                119.0,
                true,
                "inside the heartbeat — a real turn between tool calls",
            ),
            (
                "active",
                121.0,
                false,
                "one second past it: the turn stopped reporting",
            ),
            (
                "active",
                600.0,
                false,
                "10m silent but inside the 1800s window — stale_active only",
            ),
            ("idle", 50.0, true, "gtm-research — fresh stop-hook idle"),
            (
                "idle",
                40_000.0,
                true,
                "idle survives silence inside its 24h window",
            ),
            ("idle", 90_000.0, false, "past the 24h idle window"),
            ("waiting", 60.0, true, "a fresh selector report"),
            (
                "blocked",
                50.0,
                true,
                "a fresh blocked report — permission dialog",
            ),
            (
                "blocked",
                500.0,
                true,
                "blocked survives 8 minutes of the 10m window",
            ),
            (
                "blocked",
                700.0,
                false,
                "past the 10m blocked window — stale permission dialog",
            ),
            (
                "compacting",
                5.0,
                false,
                "a state no rule knows is not evidence",
            ),
        ];
        for (st, age, want, why) in cells {
            let ts = now - age;
            assert_eq!(
                report_applies(st, ts, born, now),
                *want,
                "report_applies({st}, age={age}s): {why}"
            );
            // THE ANTI-DRIFT HALF: the badge's own `applied` field, produced by
            // the shipped derivation over the same row, must agree. A second
            // copy of this rule inside derive_status_explain would pass every
            // assertion above and still deadlock the fleet.
            let mut s = signals();
            s.now = now;
            s.running.insert("amux-x".into());
            s.reports = json!({"x": {"state": st, "ts": ts, "source": "t"}});
            let (_, ex) = s.derive_status_explain("x", true);
            assert_eq!(
                ex["report"]["applied"],
                json!(*want),
                "the badge disagrees with the gate about {st}/{age}s: {ex}"
            );
        }

        // A report from a PREVIOUS LIFE is refused whatever its age says. The
        // gate had no life check at all, so a pre-restart `active` held a lane
        // that had since been restarted and was sitting at a fresh prompt.
        assert!(
            !report_applies("active", now - 5.0, now - 1.0, now),
            "a report predating the last session.started describes a dead process"
        );
    }

    /// AMUX-3433, the property the card exists for: a lane generating with a
    /// spinner glyph NO string rule knows must still read active, because its
    /// pane demonstrably REDRAWS. Frames use ◐/◑/◒ (U+25D0..) — outside every
    /// glyph range detect_claude_status covers, so detection says idle and
    /// only churn can carry the flip. Distinct lane names on purpose: the
    /// churn store is process-global and shared-key tests would pollute each
    /// other (the ROLLUP_CACHE lesson).
    #[test]
    fn churn_flips_idle_to_active_for_a_glyph_no_string_rule_knows() {
        let frame = |glyph: &str, secs: u32| {
            format!(
                "  {glyph} Mystifying\u{2026} ({secs}s \u{b7} \u{2193} 1.2k tokens)\n\
                 \u{2500}\u{2500}\u{2500}\u{2500}\n\u{276f}\u{a0}\n\u{2500}\u{2500}\u{2500}\u{2500}\n  \
                 \u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle) \u{b7} \u{2190} 2 agents\n"
            )
        };
        let mut s = signals();
        let lane = "churn-glyphless";
        s.activity
            .insert(format!("amux-{lane}"), (s.now - 1.0) as i64);
        s.running.insert(format!("amux-{lane}"));
        s.reports =
            json!({lane: {"state": "idle", "ts": s.now - 1076.0, "source": "stop-hook-test"}});
        let last = frame("\u{25d2}", 5);
        // The string rules genuinely do not know this glyph — the control
        // that makes the churn assertion mean something.
        assert_eq!(
            crate::api::session_verbs::detect_claude_status(&last),
            "idle",
            "fixture must be invisible to string detection or this test proves nothing"
        );
        for (i, f) in [frame("\u{25d0}", 3), frame("\u{25d1}", 4), last.clone()]
            .iter()
            .enumerate()
        {
            note_pane_frame(lane, f, s.now - 4.0 + i as f64, s.contradiction_window());
        }
        s.panes.insert(lane.into(), last);
        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(status, "active", "{ex}");
        assert_eq!(
            ex["decided_by"],
            json!("contradiction_pane_generating"),
            "{ex}"
        );
        assert!(
            ex["pane"]["churn_distinct_frames"].as_u64().unwrap() >= 3,
            "{ex}"
        );
    }

    /// ATE-36, the second live false-WORKING shape. Codex had finished and
    /// painted its empty prompt/model bar below a queued-message notice, but
    /// the dashboard projection OR'd recent pane churn back into "working".
    /// A provider-specific terminal boundary is stronger evidence than the
    /// model-agnostic churn fallback: the latter describes recent history,
    /// while the former says what the newest frame is doing now.
    #[test]
    fn a_newer_codex_prompt_beats_queued_message_prose_and_recent_churn() {
        let lane = "ate36-codex-complete";
        let completed = "\
• Messages to be submitted after next tool call (press esc to interrupt and send immediately)
↳ [amux-origin: amux-frustrations]
Checked, nothing of mine was at risk, no action needed from you.
› Ask Codex to do anything
  gpt-5.6-sol xhigh · ~/Dev/amux";
        let mut s = signals();
        s.activity
            .insert(format!("amux-{lane}"), (s.now - 1.0) as i64);
        s.running.insert(format!("amux-{lane}"));
        s.reports = json!({lane: {
            "state": "idle", "ts": s.now - 1076.0, "source": "stop-hook-test"
        }});

        // The preceding turn painted multiple distinct bodies. This is the
        // exact stale history that the live status-explain exposed as
        // churn_distinct_frames=9 after the prompt was already idle.
        for (i, body) in ["working one", "working two", "working three"]
            .iter()
            .enumerate()
        {
            let frame = format!("{body}\n{completed}");
            note_pane_frame(
                lane,
                &frame,
                s.now - 4.0 + i as f64,
                s.contradiction_window(),
            );
        }
        s.panes.insert(lane.into(), completed.into());

        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(
            status, "idle",
            "the newest Codex prompt is authoritative over queued-message prose and stale churn: {ex}"
        );
        assert_eq!(ex["pane"]["says_working"], json!(false), "{ex}");
        assert!(
            ex["pane"]["churn_distinct_frames"].as_u64().unwrap() >= 3,
            "{ex}"
        );
    }

    /// ATE-38, the opposite live edge of ATE-36. Codex leaves the prompt shell
    /// visible while generating; an exact active status row immediately above
    /// it means the prompt is disabled, not that the worker is idle.
    #[test]
    fn a_codex_working_row_above_its_prompt_shell_is_active() {
        let lane = "ate38-codex-active";
        let active = "\
• Waiting for background terminal (16m 29s • esc to interrupt)
› Ask Codex to do anything
  gpt-5.6-sol xhigh · ~/Dev/amux";
        let mut s = signals();
        s.activity
            .insert(format!("amux-{lane}"), (s.now - 1.0) as i64);
        s.running.insert(format!("amux-{lane}"));
        s.reports = json!({lane: {
            "state": "idle", "ts": s.now - 1076.0, "source": "stop-hook-test"
        }});
        s.panes.insert(lane.into(), active.into());

        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(
            status, "active",
            "the adjacent live status row must win: {ex}"
        );
        assert_eq!(ex["pane"]["says_working"], json!(true), "{ex}");
        assert_eq!(
            ex["decided_by"],
            json!("contradiction_provider_background_working"),
            "{ex}"
        );

        // ATE-45 live variant: an in-flight command moves to Codex's
        // background terminal, but the parent conversation is still active
        // and must not accept board-drive input.
        let background_terminal = "\
• Working (0s • esc to interrupt) · 1 background terminal running · /ps to view · /stop to close
› Ask Codex to do anything
  gpt-5.6-sol xhigh · ~/Dev/amux";
        s.panes.insert(lane.into(), background_terminal.into());
        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(
            status, "active",
            "a live Codex background terminal is lane work: {ex}"
        );
        assert_eq!(ex["pane"]["says_working"], json!(true), "{ex}");
        assert_eq!(
            ex["decided_by"],
            json!("contradiction_provider_background_working"),
            "{ex}"
        );
    }

    /// The two controls that keep churn honest: the SAME frame re-captured is
    /// one distinct hash (a parked pane never churns), and frames that differ
    /// ONLY in the bar zone (an agents-count tick, a mode toggle) hash equal —
    /// so neither flips idle.
    #[test]
    fn a_stable_or_bar_only_repaint_never_reads_as_churn() {
        let bar_frame = |agents: u32| {
            format!(
                "  some finished output text\n\u{2500}\u{2500}\n\u{276f}\u{a0}\n\u{2500}\u{2500}\n  \
                 \u{23f5}\u{23f5} bypass permissions on \u{b7} \u{2190} {agents} agents\n"
            )
        };
        let mut s = signals();
        let lane = "churn-baronly";
        s.activity
            .insert(format!("amux-{lane}"), (s.now - 1.0) as i64);
        s.running.insert(format!("amux-{lane}"));
        s.reports =
            json!({lane: {"state": "idle", "ts": s.now - 1076.0, "source": "stop-hook-test"}});
        for (i, f) in [bar_frame(1), bar_frame(2), bar_frame(3)]
            .iter()
            .enumerate()
        {
            note_pane_frame(lane, f, s.now - 4.0 + i as f64, s.contradiction_window());
        }
        s.panes.insert(lane.into(), bar_frame(3));
        let (status, ex) = s.derive_status_explain(lane, true);
        assert_eq!(
            status, "idle",
            "bar-only repaints must not read as generation: {ex}"
        );
        assert_eq!(ex["pane"]["churn_distinct_frames"], json!(1), "{ex}");
    }

    /// AMUX-5374. The board reuses a recent active set only for the SAME home:
    /// parallel tests (and a second server) each have their own, and reading
    /// another home's set would flag the wrong cards stale. The control is the
    /// expired entry, which must not be reused either.
    #[test]
    fn a_cached_active_set_is_reused_only_for_its_own_home_while_recent() {
        let set: BTreeSet<String> = ["lane-a".to_string()].into_iter().collect();
        let home = std::path::PathBuf::from("/tmp/home-a");
        let fresh: ActiveSetSlot = Some((home.clone(), std::time::Instant::now(), set.clone()));
        assert_eq!(cached_active_set(&fresh, &home), Some(set.clone()));
        assert_eq!(cached_active_set(&fresh, std::path::Path::new("/tmp/home-b")), None);
        let old = std::time::Instant::now()
            .checked_sub(BOARD_ACTIVE_SET_TTL + std::time::Duration::from_secs(1));
        if let Some(old) = old {
            let expired: ActiveSetSlot = Some((home.clone(), old, set));
            assert_eq!(cached_active_set(&expired, &home), None);
        }
        assert_eq!(cached_active_set(&None, &home), None);
    }

    /// The wrapper IS the explain's verdict — one fn, so the view can never
    /// disagree with the mechanism it describes.
    #[test]
    fn derive_status_is_the_explain_verdict() {
        let mut s = signals();
        s.activity.insert("amux-x".into(), (s.now - 1.0) as i64);
        s.running.insert("amux-x".into());
        s.panes.insert("x".into(), WORKING_BAR.into());
        assert_eq!(
            s.derive_status("x", true),
            s.derive_status_explain("x", true).0
        );
    }

    /// THE TABLE. Every cell is a (report, age, source, pane, activity,
    /// running) combination with the status it must produce.
    #[test]
    fn status_truth_table() {
        let cases = [
            // ---- the bug, in both of its live shapes -------------------
            Case {
                what: "STALE idle report + pane mid-turn (bar) = THE BUG",
                report: Some(("idle", 1076.0, "stop-hook-test")),
                transition: None,
                pane: Some(WORKING_BAR),
                activity_age_s: 1.0,
                running: true,
                expect: "active",
            },
            Case {
                what: "STALE idle report + pane mid-turn (spinner only) = THE SPECIMEN",
                report: Some(("idle", 1076.0, "stop-hook-test")),
                transition: None,
                pane: Some(WORKING_SPINNER_ONLY),
                activity_age_s: 1.0,
                running: true,
                expect: "active",
            },
            Case {
                what: "a DAY-old idle report loses to a live pane just the same",
                report: Some(("idle", 80_000.0, "stop-hook")),
                transition: None,
                pane: Some(WORKING_BAR),
                activity_age_s: 2.0,
                running: true,
                expect: "active",
            },
            // ---- the grace window: a fresh report is still the authority
            Case {
                what: "FRESH idle report wins over the pane (report/repaint race)",
                report: Some(("idle", 3.0, "stop-hook")),
                transition: None,
                pane: Some(WORKING_BAR),
                activity_age_s: 1.0,
                running: true,
                expect: "idle",
            },
            Case {
                what: "fresh idle report + quiet pane: plain idle",
                report: Some(("idle", 5.0, "stop-hook")),
                transition: None,
                pane: Some(IDLE_WITH_AGENTS),
                activity_age_s: 1.0,
                running: true,
                expect: "idle",
            },
            // ---- silence is NOT contradiction --------------------------
            Case {
                what: "stale idle + a parked lane that has not painted: stays idle",
                report: Some(("idle", 9_000.0, "stop-hook")),
                transition: None,
                // The pane still holds a mid-turn frame in scrollback, but
                // nothing has painted for an hour: not evidence.
                pane: Some(WORKING_BAR),
                activity_age_s: 3_600.0,
                running: true,
                expect: "idle",
            },
            Case {
                what: "idle lane WITH BACKGROUND AGENTS is idle, not active",
                report: Some(("idle", 700.0, "stop-hook")),
                transition: None,
                pane: Some(IDLE_WITH_AGENTS),
                activity_age_s: 2.0,
                running: true,
                expect: "idle",
            },
            // ---- no report at all (hookless lane, dropped POST) --------
            Case {
                what: "no report + working pane",
                report: None,
                transition: None,
                pane: Some(WORKING_SPINNER_ONLY),
                activity_age_s: 1.0,
                running: true,
                expect: "active",
            },
            Case {
                what: "no report + shell prompt (agent exited)",
                report: None,
                transition: None,
                pane: Some(SHELL_PROMPT),
                activity_age_s: 1.0,
                running: true,
                expect: "idle",
            },
            Case {
                what: "no report + selector = waiting on a human",
                report: None,
                transition: None,
                pane: Some(WAITING_SELECTOR),
                activity_age_s: 1.0,
                running: true,
                expect: "waiting",
            },
            Case {
                what: "no report + usage-limit menu = waiting (never invented as active)",
                report: None,
                transition: None,
                pane: Some(RATE_LIMIT_MENU),
                activity_age_s: 1.0,
                running: true,
                expect: "waiting",
            },
            // ---- active reports ---------------------------------------
            Case {
                what: "fresh active report + dead/unreadable pane: believed",
                report: Some(("active", 10.0, "tool-hook")),
                transition: None,
                pane: Some(HERDR_MID_TURN),
                activity_age_s: 1.0,
                running: true,
                expect: "active",
            },
            Case {
                what: "STALE active report (past the heartbeat) never overrides",
                report: Some(("active", 4_000.0, "tool-hook")),
                transition: None,
                pane: Some(IDLE_WITH_AGENTS),
                activity_age_s: 2.0,
                running: true,
                expect: "idle",
            },
            // ---- herdr: an empty capture is not evidence of anything ---
            Case {
                what: "herdr lane, empty capture, painting: NOT idle",
                report: None,
                transition: None,
                pane: Some(HERDR_MID_TURN),
                activity_age_s: 2.0,
                running: true,
                expect: "active",
            },
            Case {
                what: "herdr lane, empty capture, silent for an hour: idle",
                report: None,
                transition: None,
                pane: Some(HERDR_MID_TURN),
                activity_age_s: 3_600.0,
                running: true,
                expect: "idle",
            },
            // ---- transitions and liveness ------------------------------
            Case {
                what: "waiting transition survives (no report, no pane)",
                report: None,
                transition: Some(("waiting", 100.0)),
                pane: None,
                activity_age_s: 3_600.0,
                running: true,
                expect: "waiting",
            },
            Case {
                what: "stale active transition demotes when the pane is silent",
                report: None,
                transition: Some(("active", 900.0)),
                pane: None,
                activity_age_s: 1_000.0,
                running: true,
                expect: "idle",
            },
            Case {
                what: "not running is blank, whatever anything else says",
                report: Some(("active", 1.0, "tool-hook")),
                transition: None,
                pane: Some(WORKING_BAR),
                activity_age_s: 1.0,
                running: false,
                expect: "",
            },
        ];
        let mut failed = vec![];
        for c in &cases {
            let got = run(c);
            if got != c.expect {
                failed.push(format!(
                    "  {}\n     want {:?}, got {:?}",
                    c.what, c.expect, got
                ));
            }
        }
        assert!(
            failed.is_empty(),
            "status truth table:\n{}",
            failed.join("\n")
        );
    }

    /// THE PROPERTY, over the full product of the table's inputs: a lane whose
    /// pane is unambiguously mid-turn is never reported `idle` — unless an
    /// idle report younger than the contradiction window is standing behind
    /// it, which is the one deliberate exception (the report is the D1
    /// authority and this is where the report/repaint race lives).
    ///
    /// Exhaustive rather than random: the input space is small enough to
    /// enumerate, and an enumerated space cannot get lucky.
    #[test]
    fn no_input_combination_reports_idle_over_a_working_pane() {
        let states = ["idle", "active", "waiting", "error", "bogus"];
        let ages = [0.0, 1.0, 59.0, 61.0, 121.0, 1_076.0, 1_801.0, 86_401.0];
        let sources = [
            "stop-hook",
            "tool-hook",
            "prompt-hook",
            "stop-hook-test",
            "",
        ];
        let working_panes = [WORKING_BAR, WORKING_SPINNER_ONLY];
        let act_ages = [0.0, 1.0, 30.0, 59.0];
        let transitions = [
            None,
            Some(("idle", 10.0)),
            Some(("active", 900.0)),
            Some(("waiting", 5.0)),
        ];
        let mut checked = 0usize;
        for pane in working_panes {
            for act in act_ages {
                for tr in transitions {
                    for st in states {
                        for age in ages {
                            for src in sources {
                                let c = Case {
                                    what: "property",
                                    report: Some((st, age, src)),
                                    transition: tr,
                                    pane: Some(pane),
                                    activity_age_s: act,
                                    running: true,
                                    expect: "",
                                };
                                let got = run(&c);
                                checked += 1;
                                // THE NAME OVER-CLAIMS, AND THIS LINE IS WHERE
                                // (AMUX-3896). A totalizing title with a
                                // carve-out reads as a total guarantee to
                                // everyone who greps it, and the carve-out was
                                // the bug: a lane starting its next turn read
                                // idle for up to 60s. The window is now
                                // falsifiable by a pane that REDREW since the
                                // claim, which this table cannot express — it
                                // plants no frames, so churn_since_claim is 0
                                // in every row here. The discriminator is
                                // pinned by the four `*_since_the_claim` tests
                                // above; grace stays permissive so both
                                // outcomes are legal here.
                                let grace = st == "idle" && age <= 60.0;
                                assert!(
                                    got != "idle" || grace,
                                    "idle over a working pane: report=({st},{age}s,{src}) \
                                     transition={tr:?} activity_age={act}s"
                                );
                            }
                        }
                    }
                }
            }
        }
        // The enumeration must have RUN. A property test over an empty product
        // passes vacuously and looks identical to one that proved something.
        assert_eq!(checked, 2 * 4 * 4 * 5 * 8 * 5);
        // And the exception must be REACHABLE, or "unless grace" is dead prose
        // rather than a documented carve-out.
        assert_eq!(
            run(&Case {
                what: "grace is reachable",
                report: Some(("idle", 5.0, "stop-hook")),
                transition: None,
                pane: Some(WORKING_BAR),
                activity_age_s: 0.0,
                running: true,
                expect: "idle",
            }),
            "idle"
        );
    }

    /// The two detectors this composes must actually discriminate the frames.
    /// If `pane_says_working` returned true for everything, the table above
    /// would still pass on its bug rows while quietly breaking every idle row
    /// — so assert the evidence function's verdict directly, per frame.
    #[test]
    fn evidence_discriminates_between_the_live_frames() {
        let mut s = signals();
        s.activity.insert("amux-x".into(), s.now as i64);
        let verdict = |s: &mut FleetSignals, raw: &str| {
            s.panes.insert("x".into(), raw.into());
            s.pane_says_working("x")
        };
        assert!(
            verdict(&mut s, WORKING_BAR),
            "bar `esc to interrupt` is work"
        );
        assert!(
            verdict(&mut s, WORKING_SPINNER_ONLY),
            "a live spinner is work"
        );
        assert!(
            !verdict(&mut s, IDLE_WITH_AGENTS),
            "background agents are NOT the main turn"
        );
        assert!(!verdict(&mut s, SHELL_PROMPT), "a shell is not work");
        assert!(
            !verdict(&mut s, WAITING_SELECTOR),
            "waiting on a human is not work"
        );
        assert!(
            !verdict(&mut s, RATE_LIMIT_MENU),
            "a usage-limit menu is not work"
        );
        assert!(
            !verdict(&mut s, HERDR_MID_TURN),
            "an empty capture proves nothing"
        );
    }

    /// Evidence must be admissible only while it is FRESH — this is the half
    /// that keeps `idle survives silence` true, and the half a reader is most
    /// likely to delete as redundant.
    #[test]
    fn stale_evidence_is_inadmissible_however_loud_it_is() {
        let mut s = signals();
        s.panes.insert("x".into(), WORKING_BAR.into());
        s.activity.insert("amux-x".into(), (s.now - 61.0) as i64);
        assert!(
            !s.pane_says_working("x"),
            "a pane that has not painted in 61s is not evidence"
        );
        s.activity.insert("amux-x".into(), (s.now - 59.0) as i64);
        assert!(s.pane_says_working("x"), "…and one that painted 59s ago is");
    }

    /// 2026-09-30, gs12 workers: a lane whose turn ended (current idle report)
    /// and whose footer shows live background shells read `idle` for an hour,
    /// because a static footer never repaints and the pane was never read. The
    /// footer marker is now read for idle-reported lanes; the stale-pane rule
    /// for every other claim is untouched.
    /// RCA hog 20261015-182512: a 3s build against a 2s TTL counted from build
    /// start was expired on publication, so the builder ran back to back. From
    /// publication, and for at least the build's own duration, it rests at
    /// least as long as it works.
    #[test]
    fn task_name_changes_record_only_a_new_name_per_worker() {
        let mut last = std::collections::HashMap::new();
        let snap = |t: &str| vec![json!({"name": "w1", "task_name": t, "task_source": "generated_title", "task_board_id": "AMUX-1"}),
                                  json!({"name": "w2", "task_name": ""})];
        let c = task_name_changes(&snap("Fix the build gate"), &mut last);
        assert_eq!(c, vec![("w1".into(), "".into(), "Fix the build gate".into(), "generated_title".into(), "AMUX-1".into())],
            "the first name seen is recorded; an empty one is not");
        assert!(task_name_changes(&snap("Fix the build gate"), &mut last).is_empty(), "the same name again records nothing");
        let stopped = vec![json!({"name": "w3", "task_name": "From a card", "task_source": "board", "task_board_id": "", "task_name_card": "AMUX-9"})];
        assert_eq!(task_name_changes(&stopped, &mut last)[0].4, "AMUX-9", "a stopped worker's board-named task keeps its card");
        let c = task_name_changes(&snap("Ship the stopwatch"), &mut last);
        assert_eq!((c[0].1.as_str(), c[0].2.as_str()), ("Fix the build gate", "Ship the stopwatch"), "a change records from and to");
    }

    /// 2026-11-02: the list build waited on this write while the writer ran a
    /// long job, so /api/sessions answered 503 after 30 s. A busy writer must
    /// not hold the build, and the rename must still be recorded.
    #[test]
    fn task_name_history_write_does_not_hold_the_list_build() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        let busy = store.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            busy.write(move |_| {
                started_tx.send(()).ok();
                std::thread::sleep(std::time::Duration::from_secs(3));
                Ok(crate::db::WriteOutcome { applied: false, events: vec![] })
            })
        });
        started_rx.recv().unwrap();
        let name = format!("zz-history-{}", std::process::id());
        let conn = store.read().unwrap();
        let t = std::time::Instant::now();
        record_task_changes(&store, &conn, &[json!({"name": name, "task_name": "Ship it", "task_source": "generated_title"})]);
        assert!(t.elapsed() < std::time::Duration::from_secs(1),
            "record_task_changes waited {:?} on a busy writer", t.elapsed());
        holder.join().unwrap().unwrap();
        let count = || -> i64 {
            store.read().unwrap().query_row(
                "SELECT COUNT(*) FROM session_events WHERE type='task.renamed' AND session=?1",
                [&name], |r| r.get(0)).unwrap()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while count() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(count(), 1, "the rename is recorded once the writer is free");
    }

    #[test]
    fn task_rows_are_tasks_in_order_with_when_each_ended() {
        let c = crate::db::migrate::test_memdb();
        c.execute("INSERT INTO issues (id, title, status, created, updated) VALUES ('AA-1', 'The card', 'doing', 1, 1)", []).unwrap();
        let add = |ts: f64, s: &str, to: &str, ty: &str, card: &str| {
            c.execute("INSERT INTO session_events (ts, session, type, data) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![ts, s, ty, json!({"from": "", "to": to, "source": "board", "card": card}).to_string()]).unwrap();
        };
        let msg = |ts_s: i64, s: &str, ty: &str, text: &str| {
            c.execute("INSERT INTO cmd_history (text, type, session, ts) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![text, ty, s, ts_s * 1000]).unwrap();
        };
        add(1000.0, "w1", "Fix the build", "task.renamed", "AA-1");
        add(2000.0, "w2", "Ship 100% of maps", "task.renamed", "");
        add(3000.0, "w1", "Write the docs", "task.renamed", "");
        add(3500.0, "w1", "not a task", "session.started", "");
        msg(990, "w1", "user", "please fix the flaky linker");   // inside the 120s lead
        msg(1500, "w1", "session", "peer note about zebra stripes");
        msg(1600, "w1", "pickup", "machine pickup about zebra");     // amux-authored: not a task message
        msg(3000, "w1", "user", "now write the docs");               // starts the NEXT task
        msg(2500, "w2", "user", "zebra for w2");
        msg(1500, "w2", "user", "zebra before w2 had a task");   // outside every w2 window
        let all = |q: Option<&'static str>| TaskQuery { q, asc: true, limit: 100, ..Default::default() };
        let (n, rows, _) = task_rows(&c, &all(None)).unwrap();
        assert_eq!(n, 3, "only task.renamed rows are tasks");
        let names: Vec<&str> = rows.iter().map(|r| r["task"].as_str().unwrap()).collect();
        assert_eq!(names, ["Fix the build", "Ship 100% of maps", "Write the docs"], "oldest first");
        assert_eq!(rows[0]["ended"], json!(3000.0), "a task ends when that worker takes its next one");
        assert_eq!(rows[1]["ended"], Value::Null, "w2's only task is still current");
        assert_eq!(rows[0]["session"], json!("w1"));
        // w1's first task window is [880s, 3000s): two task messages, the pickup excluded.
        assert_eq!(rows[0]["messages"], json!(2), "messages counted per task window, amux-authored excluded");
        assert_eq!(rows[2]["messages"], json!(1), "the message that names the next task belongs to it");
        assert_eq!((rows[0]["card_title"].as_str(), rows[0]["card_status"].as_str()), (Some("The card"), Some("doing")));
        let f = TaskQuery { session: Some("w1"), q: Some("docs"), names_only: true, asc: true, limit: 100, ..Default::default() };
        let (n, rows, _) = task_rows(&c, &f).unwrap();
        assert_eq!((n, rows.len()), (1, 1), "worker and text filters both apply");
        let (_, rows, _) = task_rows(&c, &all(Some("100%"))).unwrap();
        assert_eq!(rows.len(), 1, "% in the search is literal");
        // Search reaches the task's messages, and says where it matched.
        let (n, rows, _) = task_rows(&c, &all(Some("zebra"))).unwrap();
        assert_eq!(n, 2, "a message hit finds its task, per worker window");
        assert_eq!(rows[0]["match"]["in"], json!(["message"]));
        assert!(rows[0]["match"]["snippet"].as_str().unwrap().contains("zebra stripes"), "{}", rows[0]);
        let f = TaskQuery { q: Some("zebra"), names_only: true, asc: true, limit: 100, ..Default::default() };
        assert_eq!(task_rows(&c, &f).unwrap().0, 0, "in=names does not search messages");
        let (n, _, _) = task_rows(&c, &all(Some("AA-1"))).unwrap();
        assert_eq!(n, 1, "a card id finds its task");
        let f = TaskQuery { card: Some("AA-1"), asc: true, limit: 100, ..Default::default() };
        assert_eq!(task_rows(&c, &f).unwrap().0, 1, "card filter");
        let f = TaskQuery { since: Some(2500.0), asc: true, limit: 100, ..Default::default() };
        assert_eq!(task_rows(&c, &f).unwrap().0, 3, "since keeps tasks still running then");
        let f = TaskQuery { since: Some(3200.0), asc: true, limit: 100, ..Default::default() };
        assert_eq!(task_rows(&c, &f).unwrap().0, 2, "a task that ended before since is out");
        let f = TaskQuery { locate: Some(3000.0), asc: true, limit: 100, ..Default::default() };
        assert_eq!(task_rows(&c, &f).unwrap().2, Some(2), "locate gives the task's index");
        let f = TaskQuery { asc: false, limit: 1, offset: 1, ..Default::default() };
        let (n, rows, _) = task_rows(&c, &f).unwrap();
        assert_eq!((n, rows[0]["task"].as_str().unwrap()), (3, "Ship 100% of maps"), "newest-first paging");
        assert_eq!(task_snippet("aaa ZEBRA bbb", "zebra"), "aaa ZEBRA bbb");
    }

    #[test]
    fn task_at_handoffs_and_commits_link_a_task_to_what_it_touched() {
        let c = crate::db::migrate::test_memdb();
        for (ts, to) in [(1000.0, "First"), (2000.0, "Second")] {
            c.execute("INSERT INTO session_events (ts, session, type, data) VALUES (?1, 'w1', 'task.renamed', ?2)",
                rusqlite::params![ts, json!({"from": "", "to": to, "card": ""}).to_string()]).unwrap();
        }
        // The task in effect: a message just before a task was named belongs to it.
        assert_eq!(task_at(&c, "w1", 500.0).unwrap(), None, "no task yet");
        assert_eq!(task_at(&c, "w1", 1500.0).unwrap().unwrap()["task"], json!("First"));
        assert_eq!(task_at(&c, "w1", 1950.0).unwrap().unwrap()["task"], json!("Second"), "inside the 120 s lead");
        assert_eq!(task_at(&c, "w2", 1500.0).unwrap(), None, "per worker");
        // A peer's message 100 s before "Second" is its handoff; an owner message is not.
        c.execute("INSERT INTO cmd_history (text, type, session, ts, origin) VALUES ('do it', 'session', 'w1', 1900000, 'w9')", []).unwrap();
        c.execute("INSERT INTO cmd_history (text, type, session, ts, origin) VALUES ('owner', 'user', 'w1', 990000, '')", []).unwrap();
        // One that lands 10 s after "First" was named arrived while it ran: not
        // First's handoff (CI, 2026-10-18: it drew a second arrow onto First).
        c.execute("INSERT INTO cmd_history (text, type, session, ts, origin) VALUES ('late', 'session', 'w1', 1010000, 'w8')", []).unwrap();
        let f = TaskQuery { handoffs: true, asc: true, limit: 10, ..Default::default() };
        let (_, rows, _) = task_rows(&c, &f).unwrap();
        assert_eq!(rows[0].get("handoff"), None, "no peer message before First");
        assert_eq!(rows[1]["handoff"]["from"], json!("w9"));
        let (_, plain, _) = task_rows(&c, &TaskQuery { asc: true, limit: 10, ..Default::default() }).unwrap();
        assert_eq!(plain[1].get("handoff"), None, "handoffs only when asked");

        assert_eq!(web_repo_url("git@github.com:mixpeek/amux.git\n").as_deref(), Some("https://github.com/mixpeek/amux"));
        assert_eq!(web_repo_url("https://github.com/mixpeek/amux.git").as_deref(), Some("https://github.com/mixpeek/amux"));
        assert_eq!(web_repo_url("/srv/git/x"), None);

        // Commits on origin/main by this worker's exact trailer, inside the window.
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str], date: &str| {
            let mut st = std::process::Command::new("git");
            st.arg("-C").arg(dir.path()).args(args)
                .env("GIT_COMMITTER_DATE", date).env("GIT_AUTHOR_DATE", date)
                .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@x").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@x")
                .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
            let st = run_bounded_output(st, std::time::Duration::from_secs(30), "task-test-git").expect("git ran");
            assert!(st.status.success(), "{:?}", String::from_utf8_lossy(&st.stderr));
        };
        git(&["init", "-q", "-b", "main"], "1700000000 +0000");
        git(&["commit", "-q", "--allow-empty", "-m", "mine\n\nAmux-Request: MSG-7, MSG-8\nAmux-Session: w1"], "1700000500 +0000");
        git(&["commit", "-q", "--allow-empty", "-m", "a peer\n\nAmux-Session: w1-other"], "1700000600 +0000");
        git(&["commit", "-q", "--allow-empty", "-m", "too late\n\nAmux-Session: w1"], "1700001500 +0000");
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"], "1700001500 +0000");
        let got = commits_during(dir.path(), "w1", 1_700_000_000.0, 1_700_001_000.0).unwrap();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!((got[0].1, got[0].2.as_str()), (1_700_000_500, "mine"));
        assert_eq!(got[0].3, vec!["MSG-7".to_string(), "MSG-8".to_string()], "the requests it cites");
    }

    #[test]
    fn a_stale_list_is_rebuilt_and_answers_until_then() {
        let store: std::sync::Weak<crate::db::Store> = std::sync::Weak::new();
        let mut c = ListSnapshot {
            store: store.clone(), stamp: 100.0, json: "[1]".into(), epoch: 4, runtime_epoch: 0,
            registry: 9, published: 100.0, build_s: 4.0,
        };
        assert!(snapshot_fresh(101.0, c.published, c.build_s, 2.0));
        c.mark_stale();
        assert!(!snapshot_fresh(101.0, c.published, c.build_s, 2.0), "the next reader starts a rebuild");
        assert!(c.answers(&store, 4, || Some(9)), "and is answered from the last list");
        assert!(!c.answers(&store, 5, || Some(9)), "a structural change still refuses it");
        assert!(!c.answers(&store, 4, || Some(8)), "so does a worker added or removed");
        assert_eq!(c.stamp, 100.0, "the build time stays, so a projection written before it keeps the list");
    }

    #[test]
    fn a_snapshot_stays_fresh_for_as_long_as_it_took_to_build() {
        // A quick build: the TTL governs.
        assert!(snapshot_fresh(101.5, 100.0, 0.3, 2.0));
        assert!(!snapshot_fresh(102.1, 100.0, 0.3, 2.0));
        // A slow build: fresh for its own duration after publication.
        assert!(snapshot_fresh(103.5, 100.0, 4.0, 2.0));
        assert!(!snapshot_fresh(104.1, 100.0, 4.0, 2.0));
        // Never published: stale.
        assert!(!snapshot_fresh(100.0, 0.0, 0.0, 2.0));
    }

    #[test]
    fn shells_that_only_sleep_are_waiting_and_a_real_child_is_work() {
        let roots = vec![("lfv".to_string(), "100".to_string()), ("busy".to_string(), "200".to_string())];
        let ps = "100 1 S /bin/sh\n101 100 S+ claude\n102 101 Ss /bin/bash\n103 102 S sleep\n104 101 S node\n\
                  200 1 S /bin/sh\n201 200 S+ claude\n202 201 Ss /bin/bash\n203 202 R ffmpeg\n";
        let w = super::claude_lanes_with_only_waiting_shells(&roots, ps);
        assert!(w.contains("lfv"), "an until/sleep watcher is waiting, and an MCP node child is not a shell");
        assert!(!w.contains("busy"), "a shell running ffmpeg is work");
        let none = vec![("x".to_string(), "300".to_string())];
        assert!(super::claude_lanes_with_only_waiting_shells(&none, "300 1 S /bin/sh\n301 300 S claude\n").is_empty(), "no shells: nothing to discount");
    }

    #[test]
    fn process_tree_results_are_keyed_by_worker_name_not_tmux_session() {
        assert_eq!(super::pane_root_key("amux-tailspin-parity"), "tailspin-parity");
        assert_eq!(super::pane_root_key("amux-amux-helper"), "amux-helper");
        assert_eq!(super::pane_root_key("plain"), "plain");
    }

    /// MSG-99658: tailspin-parity read idle while `bash etl_rest2.sh` ran
    /// for 1h02m. Its shell's children were `sleep` between writes, so it read
    /// exactly like a watch loop. The command line tells them apart, and the
    /// session row now names each job with its age.
    #[test]
    fn a_script_job_is_named_with_its_age_and_is_work_while_a_watch_loop_only_waits() {
        assert_eq!(super::etime_secs("1:02:05"), Some(3725));
        assert_eq!(super::etime_secs("02:05"), Some(125));
        assert_eq!(super::etime_secs("2-01:00:00"), Some(176_400));
        assert_eq!(super::etime_secs("x"), None);
        let wrap = |cmd: &str| format!(
            "/bin/bash -c -l source /Users/u/.claude/shell-snapshots/snapshot-bash-1.sh 2>/dev/null || true && eval '{cmd}' < /dev/null && pwd -P >| /tmp/claude-1-cwd");
        assert_eq!(super::shell_command(&wrap("cd /w && bash etl_rest2.sh --views")), "cd /w && bash etl_rest2.sh --views");
        assert_eq!(super::job_label("cd /w && bash scripts/etl_rest2.sh --views"), "etl_rest2.sh");
        assert_eq!(super::job_label("make build -j 4"), "make build -j 4");
        assert_eq!(super::job_label("AMUX_RESOURCES_ACK=\"run test.sh later\" bash -c 'cd /w && scripts/safe-cargo.sh test -j 2 -p amux-server'"), "cargo test",
            "a wrapper is labelled by what it runs, and a NAME=value reason is not the job");
        assert!(super::is_watch_command("until grep -q done log; do sleep 15; done"));
        assert!(!super::is_watch_command("cd /w && bash etl_rest2.sh"));
        assert!(super::is_watch_command("P='done|fail'; L=/tmp/x.log; until grep -qE \"$P\" $L; do sleep 60; done"), "settings before a watch loop");
        assert!(super::job_label("P=x; L=y; until grep -q a b; do sleep 1; done").starts_with("until"), "no leading separator");

        let roots = vec![("tsp".to_string(), "100".to_string()), ("lfv".to_string(), "200".to_string())];
        let ps = "100 1 S /bin/sh\n101 100 S+ claude\n102 101 Ss /bin/bash\n103 102 S sleep\n\
                  200 1 S /bin/sh\n201 200 S+ claude\n202 201 Ss /bin/bash\n203 202 S sleep\n";
        let shells = super::claude_shell_pids(&roots, ps);
        assert_eq!(shells.get("tsp"), Some(&vec!["102".to_string()]));
        for runner in ["/h/.amux/bin/amux-tool-runner", "amux-tool-runne"] {
            let ps = format!("100 1 S /bin/sh\n101 100 S+ claude\n102 101 Ss {runner}\n103 102 S sleep\n");
            assert_eq!(super::claude_shell_pids(&roots, &ps).get("tsp"), Some(&vec!["102".to_string()]), "a job behind amux's runner: {runner}");
            assert!(super::claude_lanes_with_only_waiting_shells(&roots, &ps).contains("tsp"), "{runner}");
        }
        let args = format!("102 1:02:05 {}\n202 3:00 {}\n",
            wrap("cd /w && bash etl_rest2.sh"), wrap("until grep -q done log; do sleep 15; done"));
        let jobs = super::background_jobs_from_ps(&shells, &args);
        assert_eq!(jobs["tsp"], vec![super::BackgroundJob { pid: "102".into(), label: "etl_rest2.sh".into(), elapsed_s: 3725, waiting: false, waits_on: None }]);
        assert!(jobs["lfv"][0].waiting, "an until/sleep loop only waits");

        // Claude's own helper (a git it keeps open) runs under its stdin-watcher
        // wrapper, not eval '…': it is not the worker's job (owner, 12-15).
        let helper = "/bin/sh -c exec 3<&0; \"$@\" & watcher=$!; (read -r _ <&3; kill 0) & stopper=$!; wait $watcher; kill $stopper sh /usr/bin/git -c protocol.ext.allow=never status";
        assert!(super::is_claude_helper_spawn(helper));
        assert!(!super::is_claude_helper_spawn(&wrap("cd /w && bash etl_rest2.sh")));
        assert!(!super::is_claude_helper_spawn(&wrap("exec 3<&0; watcher=$!; real job")), "a Bash-tool command that happens to use the same words is still a job");
        let with_helper: std::collections::BTreeMap<String, Vec<String>> = [("tsp".to_string(), vec!["102".to_string(), "104".to_string()])].into();
        let args = format!("102 1:02:05 {}\n104 6:07:13 {helper}\n", wrap("cd /w && bash etl_rest2.sh"));
        let jobs = super::background_jobs_from_ps(&with_helper, &args);
        assert_eq!(jobs["tsp"].iter().map(|j| j.pid.as_str()).collect::<Vec<_>>(), vec!["102"], "only the Bash-tool job is listed");
        let only_helper: std::collections::BTreeMap<String, Vec<String>> = [("lfv".to_string(), vec!["104".to_string()])].into();
        assert!(!super::background_jobs_from_ps(&only_helper, &format!("104 6:07:13 {helper}\n")).contains_key("lfv"),
            "a lane whose only shell is a Claude helper has no background job");

        // AF-1843: a loop waiting for a pattern to vanish machine-wide says
        // so, with how many processes match now (two other lanes' gates here),
        // instead of wearing the name of the script it waits on.
        // The jobs `ps` holds ONLY the lanes' own shells, as in production;
        // af2ae34c5's fixture put the gates in that same text and passed while
        // the live count read 0 beside two running gates.
        let loop_cmd = wrap("while pgrep -f \"land_gate.py\" >/dev/null; do sleep 15; done");
        let args = format!("102 6:11:39 {loop_cmd}\n");
        let only_tsp: std::collections::BTreeMap<String, Vec<String>> = [("tsp".to_string(), vec!["102".to_string()])].into();
        let mut waits = super::background_jobs_from_ps(&only_tsp, &args);
        assert_eq!(waits["tsp"][0].label, "waiting until no land_gate.py runs", "no count before the machine-wide read");
        let machine = format!("102 {loop_cmd}\n301 python3 scripts/land_gate.py\n302 /usr/bin/Python scripts/land_gate.py\n303 pgrep -f land_gate.py\n304 /bin/zsh\n");
        super::recount_waits(&mut waits, &machine);
        let j = &waits["tsp"][0];
        assert!(j.waiting);
        assert_eq!(j.waits_on, Some(super::WaitsOn { pattern: "land_gate.py".into(), matching_now: 2, other_loops: 0 }),
            "the two gates; not the loop's own shell, not pgrep");

        // Loops that hold each other (12-13, mxp-solutions-pages): with no
        // tiles_round.py running, each loop still sees the other's shell.
        let a = wrap("while pgrep -f tiles_round.py >/dev/null; do sleep 30; done");
        let two: std::collections::BTreeMap<String, Vec<String>> = [("msp".to_string(), vec!["501".to_string(), "502".to_string()])].into();
        let mut held = super::background_jobs_from_ps(&two, &format!("501 8:00:00 {a}\n502 7:30:00 {a}\n"));
        let stuck = super::recount_waits(&mut held, &format!("501 {a}\n502 {a}\n503 pgrep -f tiles_round.py\n"));
        for j in &held["msp"] {
            assert_eq!(j.waits_on.as_ref().map(|w| (w.matching_now, w.other_loops)), Some((1, 1)), "{}", j.pid);
            assert_eq!(j.label, "waiting until no tiles_round.py runs (1 now, 1 of them wait loops like this one)");
        }
        // #572: the held loops come back to be told to their worker, each
        // naming the loop that holds it, in one message with a stable id.
        assert_eq!(stuck.iter().map(|h| (h.pid.as_str(), h.other_loop_pids.clone())).collect::<Vec<_>>(),
            vec![("501", vec!["502".to_string()]), ("502", vec!["501".to_string()])]);
        let (id, text) = super::held_wait_loop_notice("msp", &stuck).unwrap();
        assert_eq!(id, "wait-loop-held:msp:501,502");
        assert!(text.contains("pid 501") && text.contains("pid 502") && text.contains("8.0h") && text.contains("tiles_round.py"), "{text}");
        assert!(text.contains("kill -0") && text.contains("leaves ending the loop to you"), "{text}");
        // A loop with a real process behind it is waiting for something: no message.
        let mut live = super::background_jobs_from_ps(&two, &format!("501 8:00:00 {a}\n502 7:30:00 {a}\n"));
        let told = super::recount_waits(&mut live, &format!("501 {a}\n502 {a}\n601 python3 tiles_round.py\n"));
        assert!(told.is_empty(), "{told:?}");
        assert_eq!(j.label, "waiting until no land_gate.py runs (2 now)");
        assert_eq!(super::watch_pgrep_pattern("until ! pgrep -f 'cargo test'; do sleep 5; done").as_deref(), Some("cargo test"));
        assert_eq!(super::watch_pgrep_pattern("while pgrep -x node>/dev/null; do sleep 5; done").as_deref(), Some("node"));
        assert_eq!(super::watch_pgrep_pattern("until grep -q done log; do sleep 15; done"), None);

        // On the row: the jobs, with their age.
        let mut s = signals();
        s.background_jobs = jobs;
        let p = s.status_projection("tsp", "idle", "report", &serde_json::Map::new());
        assert_eq!(p["background_jobs"][0]["label"], "etl_rest2.sh", "{p}");
        assert_eq!(p["background_jobs"][0]["elapsed_s"], 3725);
        assert_eq!((p["background_jobs_total"].as_u64(), p["background_jobs_running"].as_u64()), (Some(1), Some(1)), "{p}");

        // AF-1730: 89 jobs became a 44-65 KB session read. Running ones first, then the oldest, five at most.
        let mut many = Vec::new();
        for i in 0..40 {
            many.push(super::BackgroundJob { pid: format!("{}", 1000 + i), label: format!("w{i}"), elapsed_s: i, waiting: true, waits_on: None });
        }
        many.push(super::BackgroundJob { pid: "9".into(), label: "build".into(), elapsed_s: 1, waiting: false, waits_on: None });
        let mut s = signals();
        s.background_jobs.insert("tsp".into(), many);
        let p = s.status_projection("tsp", "idle", "report", &serde_json::Map::new());
        let shown = p["background_jobs"].as_array().unwrap();
        assert_eq!(shown.len(), 5, "{p}");
        assert_eq!((shown[0]["label"].as_str(), shown[1]["label"].as_str()), (Some("build"), Some("w39")), "the running job, then the oldest");
        assert_eq!((p["background_jobs_total"].as_u64(), p["background_jobs_running"].as_u64()), (Some(41), Some(1)));
    }

    #[test]
    fn a_job_list_that_could_not_be_read_is_not_an_empty_one() {
        let job = |pid: &str, waiting| BackgroundJob { pid: pid.into(), label: "build.sh".into(), elapsed_s: 60, waiting, waits_on: None };
        let last: BTreeMap<String, (f64, Vec<BackgroundJob>)> = [("a".to_string(), (1000.0, vec![job("11", false), job("12", true)])),
            ("b".to_string(), (1000.0, vec![job("21", false)]))].into();
        let kept = super::jobs_still_there(&last, 1030.0, |_, pid| pid == "11");
        assert_eq!(kept.len(), 1, "a worker whose jobs all ended has none: {kept:?}");
        assert_eq!((kept["a"].len(), kept["a"][0].elapsed_s), (1, 90), "the live one, older by the time since");
        let pids = vec!["11".to_string()];
        assert!(super::known_to_only_wait(Some(&pids), Some(&vec![job("11", true)])));
        assert!(!super::known_to_only_wait(Some(&pids), Some(&vec![job("11", false)])));
        assert!(!super::known_to_only_wait(Some(&pids), None), "a shell nobody read is not known to wait");
    }

    #[test]
    fn an_idle_reported_lane_with_background_shells_is_not_idle() {
        let mut s = signals();
        s.running.insert("amux-x".into());
        s.started.insert("x".into(), s.now - 5_000.0);
        s.activity.insert("amux-x".into(), (s.now - 6_000.0) as i64);
        s.reports = serde_json::json!({"x": {"state": "idle", "ts": s.now - 300.0, "event": "Stop"}});
        s.panes.insert(
            "x".into(),
            "earlier output\n\u{276f}\u{a0}\n\u{2500}\u{2500}\u{2500}\n  \u{23f5}\u{23f5} bypass permissions on \u{b7} 3 shells \u{b7} \u{2190} 5 agents\n".into(),
        );
        assert!(!s.pane_probe_candidate("x"), "premise: a quiet lane is not a paint-recency candidate");
        assert!(!s.pane_says_working("x"), "the stale-pane rule still holds for spinner and bar evidence");
        let (status, ex) = s.derive_status_explain("x", true);
        assert_eq!(ex["provider_background_working"], serde_json::json!(true), "{ex}");
        assert_ne!(status, "idle", "background shells are work: {ex}");
        assert_eq!(ex["projection"]["authority"], "inferred", "the footer alone is a screen reading: {ex}");
        // The process table shows the job: the status rests on a probe, not a guess.
        s.background_jobs.insert("x".into(), vec![BackgroundJob { pid: "1".into(), label: "watch.sh".into(), elapsed_s: 4_000, waiting: false, waits_on: None }]);
        let (_, ex) = s.derive_status_explain("x", true);
        assert_eq!(ex["projection"]["authority"], "corroborated", "{ex}");
        assert_eq!(ex["projection"]["activity"], "background_shell", "{ex}");
        // A job that only waits does not corroborate work.
        s.background_jobs.insert("x".into(), vec![BackgroundJob { pid: "1".into(), label: "watch.sh".into(), elapsed_s: 4_000, waiting: true, waits_on: None }]);
        assert_eq!(s.derive_status_explain("x", true).1["projection"]["authority"], "inferred");
        s.background_jobs.remove("x");
        // Without the marker the lane stays idle: this is the control.
        s.panes.insert("x".into(), "earlier output\n\u{276f}\u{a0}\n  \u{23f5}\u{23f5} bypass permissions on\n".into());
        assert_eq!(s.derive_status_explain("x", true).0, "idle");
    }

    /// The capture predicate and the belief predicate are the same predicate.
    /// If they drift, the board (which captures a few panes) and the session
    /// list (which has every running pane in hand) derive different statuses
    /// for the same lane, and the user sees a card that contradicts itself.
    #[test]
    fn a_pane_the_probe_would_not_have_taken_is_not_believed() {
        let mut s = signals();
        s.activity.insert("amux-x".into(), (s.now - 6_000.0) as i64);
        assert!(!s.pane_probe_candidate("x"));
        // A caller stuffs the map anyway (a superset capture, or a test).
        s.panes.insert("x".into(), WORKING_BAR.into());
        assert!(
            !s.pane_says_working("x"),
            "belief must re-apply the capture predicate"
        );
        assert_eq!(s.derive_status("x", true), "idle");
    }

    /// THE LIVE-FLEET CONSISTENCY CHECK, read-only, on demand:
    ///
    /// ```text
    /// CARGO_TARGET_DIR=/tmp/amux-status-target cargo test -p amux-server \
    ///   sessions_legacy::status_truth::live_fleet -- --ignored --nocapture
    /// ```
    ///
    /// `#[ignore]` because it reads the machine's real fleet, so it is not a
    /// CI check — it is the sweep instrument. It opens `~/.amux/amux.db`
    /// READ-ONLY (never the live DB read-write: this is real user data) and
    /// captures panes, which is what `tmux capture-pane -p` already does on
    /// every dashboard poll.
    ///
    /// It exists because the ONLY thing that caught AMUX-2646 was a human
    /// noticing a terminal. This is that human, as a command, in one second.
    #[test]
    #[ignore = "reads the live fleet; run explicitly with --ignored"]
    fn live_fleet_status_matches_pane_truth() {
        let home = std::env::var("HOME").unwrap_or_default();
        let db = format!("{home}/.amux/amux.db");
        let conn = rusqlite::Connection::open_with_flags(
            &db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )
        .unwrap_or_else(|e| panic!("live db {db} unreadable: {e}"));
        let mut s = FleetSignals::load(&conn);
        assert!(
            !s.running.is_empty(),
            "no tmux fleet visible — probe is broken, not fleet empty"
        );
        s.capture_panes();
        let probed = s.probed_lanes();
        let mut bad = vec![];
        for (name, working) in &probed {
            let status = s.derive_status(name, true);
            let rep = s.reports.get(name).cloned().unwrap_or(json!({}));
            if *working && status == "idle" {
                bad.push(format!(
                    "  {name}: card=idle but the pane is mid-turn \
                     (report={} age={:.0}s source={} origin={})",
                    rep["state"].as_str().unwrap_or("-"),
                    s.now - rep["ts"].as_f64().unwrap_or(s.now),
                    rep["source"].as_str().unwrap_or("-"),
                    rep["origin"].as_str().unwrap_or("-"),
                ));
            }
        }
        // The whole registry, not only the probed lanes: a status histogram is
        // how a REGRESSION in the other direction shows up (everything flipping
        // to active), which a disagreement count of 0 would happily hide.
        let mut hist: BTreeMap<String, usize> = BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir(amux_home().join("sessions")) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) != Some("env") {
                    continue;
                }
                let Some(n) = p.file_stem().and_then(|x| x.to_str()) else {
                    continue;
                };
                let running = s.agent_running(&format!("amux-{n}"));
                let st = s.derive_status(n, running);
                *hist
                    .entry(if st.is_empty() { "<blank>".into() } else { st })
                    .or_default() += 1;
            }
        }
        println!(
            "live fleet: {} tmux sessions, {} painted inside the probe window, \
             {} of those mid-turn, DISAGREEMENTS: {}\n  status histogram: {:?}",
            s.running.len(),
            probed.len(),
            probed.iter().filter(|(_, w)| *w).count(),
            bad.len(),
            hist
        );
        for l in &bad {
            println!("{l}");
        }
        assert!(
            bad.is_empty(),
            "card/pane disagreements:\n{}",
            bad.join("\n")
        );
    }

    /// tmux's `session_activity` does not move for a DETACHED session, and
    /// every amux lane is detached — so the parser must take the max with
    /// `window_activity` or the fleet's only liveness signal reads as
    /// permanent silence (measured: 60/63 lanes, one of them 34.5h stale).
    #[test]
    fn activity_is_the_max_of_session_and_window() {
        // The REAL line `amux-rust` produced while it was mid-turn, through
        // the REAL parser. `session_activity` had not moved since the session
        // was created 34.5h earlier; `window_activity` was current.
        let line = "amux-rust:1786206640:1786206640:1786330900";
        assert_eq!(
            parse_list_sessions_line(line),
            Some(("amux-rust", Some(1_786_330_900), Some(1_786_206_640))),
            "window activity must win when it is newer — this is the whole fleet's \
             only liveness signal"
        );
        // The other direction still works, and a short line does not panic.
        assert_eq!(
            parse_list_sessions_line("amux-x:200:100:50"),
            Some(("amux-x", Some(200), Some(100)))
        );
        assert_eq!(
            parse_list_sessions_line("amux-x:200"),
            Some(("amux-x", Some(200), None))
        );
        assert_eq!(parse_list_sessions_line(""), None);
    }

    /// AMUX-3504 — the elapsed-counter suffix is what kept the sessions ETag
    /// from ever answering 304 (5 of 119 rows churned across an idle 3s, every
    /// diff a ticking `3m 17s`). Specimens are the live capture's own lines.
    /// The controls matter as much: prose that merely ENDS in something
    /// time-shaped, and a single-space gap, must pass through untouched — an
    /// over-eager strip would corrupt real preview text fleet-wide.
    /// AMUX-4778: the branch must come from `.git/HEAD`, and agree with git.
    ///
    /// The sessions build spent ~2.4s of every cold rebuild on
    /// `git rev-parse --abbrev-ref HEAD`, once per distinct checkout. The file
    /// read that replaces it was verified against git on all 100 real session
    /// directories on this box (100/100, 0.031ms vs 37.4ms each). A unit test
    /// still has to build the shapes itself, because my FIRST attempt at this
    /// read agreed on only 21 of those 100 and every miss was a different
    /// shape.
    #[test]
    fn the_branch_read_matches_git_across_checkout_shapes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // 1. A repo ROOT on a branch.
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(
            branch_from_head_file(repo.to_str().unwrap()).as_deref(),
            Some("main")
        );

        // 2. A SUBDIRECTORY. This is what broke the naive version: 79 of the
        // 100 real directories are nested, have no `.git` of their own, and git
        // finds the root by walking up.
        let nested = repo.join("a/b/c");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(
            branch_from_head_file(nested.to_str().unwrap()).as_deref(),
            Some("main"),
            "a nested directory must resolve to its repo's branch, not None"
        );

        // 3. A WORKTREE: `.git` is a FILE holding `gitdir: <path>`.
        let wt = root.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let wtgit = repo.join(".git/worktrees/wt");
        std::fs::create_dir_all(&wtgit).unwrap();
        std::fs::write(wtgit.join("HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wtgit.display())).unwrap();
        assert_eq!(
            branch_from_head_file(wt.to_str().unwrap()).as_deref(),
            Some("feature/x"),
            "a slash in the branch must survive: refs/heads/feature/x is ONE branch name"
        );

        // 4. DETACHED head. `rev-parse --abbrev-ref HEAD` prints the literal
        // "HEAD", not the sha, so returning the sha would silently disagree
        // with the command this replaces.
        let det = root.join("det");
        std::fs::create_dir_all(det.join(".git")).unwrap();
        std::fs::write(
            det.join(".git/HEAD"),
            "9fceb02a1b0e4e1f0000000000000000deadbeef\n",
        )
        .unwrap();
        assert_eq!(
            branch_from_head_file(det.to_str().unwrap()).as_deref(),
            Some("HEAD"),
            "detached must report HEAD, matching --abbrev-ref, never the sha"
        );

        // 5. A `.git` FILE with junk in it must not be read as a branch: answer
        // None so the caller pays for git rather than inventing one.
        let junk = root.join("junk");
        std::fs::create_dir_all(&junk).unwrap();
        std::fs::write(junk.join(".git"), "this is not a gitdir pointer\n").unwrap();
        assert_eq!(
            branch_from_head_file(junk.to_str().unwrap()),
            None,
            "unparseable .git must fall back to git, not guess"
        );
    }

    #[test]
    fn elapsed_suffix_strips_the_ticker_and_only_the_ticker() {
        // The live specimens (column-padded status lines).
        assert_eq!(
            strip_elapsed_suffix(
                "◯ general-purpose  Pricing gala event ticket costs         3m 13s "
            ),
            "◯ general-purpose  Pricing gala event ticket costs"
        );
        assert_eq!(
            strip_elapsed_suffix("◯ x  Fetching pages   47s"),
            "◯ x  Fetching pages"
        );
        assert_eq!(strip_elapsed_suffix("task   1h 2m 3s"), "task");
        // Controls: no elapsed shape, or no 2-space gap -> untouched.
        assert_eq!(
            strip_elapsed_suffix("deploys in 3m 13s"),
            "deploys in 3m 13s"
        );
        assert_eq!(
            strip_elapsed_suffix("meeting at  9am sharp"),
            "meeting at  9am sharp"
        );
        assert_eq!(strip_elapsed_suffix("plain line"), "plain line");
        assert_eq!(strip_elapsed_suffix(""), "");
        // Multi-byte final char must not panic (byte-indexed split would).
        assert_eq!(strip_elapsed_suffix("計測  3分"), "計測  3分");
    }

    // AMUX-2820 / last_human_ts. `"last_human_ts": 0` was a literal, not
    // computed from anything — the exact "constant wearing a variable's
    // clothes" shape the comment three lines above it in the source warns
    // about for a sibling field. Reported live: a session that had just
    // received several real human messages this turn still showed
    // `last_human_ts: 0` over the API, silently disabling app.js's
    // "messages from a person" sort for every session, fleet-wide, since
    // nothing ever populated it.
    #[test]
    fn last_human_ts_takes_the_latest_row_per_session_pure() {
        let rows = vec![
            ("a".to_string(), "first".to_string(), None, 1_000),
            ("b".to_string(), "only".to_string(), None, 5_000),
            ("a".to_string(), "second, later".to_string(), None, 2_000),
        ];
        let out = last_human_ts_from_user_messages(&rows);
        assert_eq!(
            out.get("a"),
            Some(&2_000),
            "the LATER row for session a must win, not the first"
        );
        assert_eq!(out.get("b"), Some(&5_000));
        assert_eq!(
            out.get("c"),
            None,
            "a session with no rows must be absent, not zero"
        );
    }

    // AMUX-4879. A lane that has moved a card recently and one that has not
    // must be DISTINGUISHABLE, because `status` alone cannot tell them apart:
    // it is an instantaneous between-turn sample, so a working lane reads
    // `idle` on most samples exactly like a stalled one. That ambiguity
    // produced the same wrong conclusion twice, from two different readers.
    //
    // The ordering case is the one that can actually fail. The sibling above
    // takes the LAST row seen because its caller orders by ts ASC; this
    // caller GROUPs instead, so row order is not guaranteed and taking the
    // last row would silently return an older timestamp. Feeding the newest
    // row first is what separates a real MAX from a copied idiom.
    #[test]
    fn last_board_change_takes_the_max_per_session_regardless_of_row_order() {
        let rows = vec![
            ("busy".to_string(), 3_000.5_f64),
            ("quiet".to_string(), 10.0_f64),
            // Deliberately OUT OF ORDER: an older row after a newer one.
            ("busy".to_string(), 1_000.0_f64),
        ];
        let out = last_board_change_from_rows(&rows);
        assert_eq!(
            out.get("busy").copied(),
            Some(3_000.5),
            "the MAX must win even when the older row arrives last; a last-row-wins \
             implementation returns 1000.0 here"
        );
        assert_eq!(out.get("quiet").copied(), Some(10.0));
        assert_eq!(
            out.get("never").copied(),
            None,
            "a lane that has never moved a card must be ABSENT, so the caller's \
             unwrap_or(0.0) means 'never' rather than 'just now'"
        );
        assert_ne!(
            out.get("busy").copied(),
            out.get("quiet").copied(),
            "a recently-active lane and a long-quiet one must not read identically; \
             that indistinguishability is the whole defect this field exists to fix"
        );
    }

    // Junk must not become a timestamp. A 0.0 or a NaN reaching the payload
    // would render as an age, and the caller cannot tell a parsed-but-invalid
    // value from an absent one once it is a number.
    #[test]
    fn last_board_change_drops_unusable_rows_rather_than_publishing_them() {
        let rows = vec![
            ("".to_string(), 500.0_f64),
            ("zero".to_string(), 0.0_f64),
            ("negative".to_string(), -5.0_f64),
            ("nan".to_string(), f64::NAN),
            ("good".to_string(), 42.0_f64),
        ];
        let out = last_board_change_from_rows(&rows);
        assert_eq!(out.get("good").copied(), Some(42.0));
        for bad in ["", "zero", "negative", "nan"] {
            assert_eq!(
                out.get(bad).copied(),
                None,
                "{bad} must not reach the payload"
            );
        }
    }

    /// GitHub #487: one race is rebuilt, not refused; two in a row still 503.
    #[test]
    fn a_list_newer_than_the_reader_answers_it_and_an_older_one_never_does() {
        let none = std::sync::Weak::new();
        let at = |epoch: u64, json: &str| ListSnapshot {
            store: std::sync::Weak::new(), stamp: 0.0, json: json.into(), epoch, runtime_epoch: 0, registry: 5, published: 0.0, build_s: 0.0,
        };
        assert!(at(7, "[]").answers(&none, 7, || Some(5)));
        assert!(at(8, "[]").answers(&none, 7, || Some(5)),
            "a worker was created while this reader waited: the newer list holds all it asked for");
        assert!(!at(6, "[]").answers(&none, 7, || Some(5)), "a list from before the reader's change is refused");
        assert!(!at(8, "").answers(&none, 7, || Some(5)), "an invalidated list is refused");
        assert!(!at(8, "[]").answers(&none, 7, || Some(6)), "the set of workers on disk must still match");
        assert!(!at(8, "[]").answers(&none, 7, || None), "an unreadable registry confirms nothing");
    }

    #[test]
    fn a_raced_build_is_rebuilt_once_before_the_reader_is_refused() {
        let mut calls = 0;
        let got = retry_once_on_race(|| { calls += 1; if calls == 1 { Err(DiscoveryRaced.into()) } else { Ok("[]".into()) } });
        assert_eq!((got.unwrap(), calls), ("[]".to_string(), 2));
        let mut calls = 0;
        let got = retry_once_on_race(|| { calls += 1; Err(DiscoveryRaced.into()) });
        assert!(got.unwrap_err().downcast_ref::<DiscoveryRaced>().is_some());
        assert_eq!(calls, 2, "a second race is refused, never a loop");
        let mut calls = 0;
        let got = retry_once_on_race(|| { calls += 1; Err(BuilderBusy { waited_s: 30.0 }.into()) });
        assert!(got.is_err() && calls == 1, "a busy builder is not retried: that would pile scans on it");
    }

    #[test]
    fn last_human_ts_query_counts_a_typed_message_and_excludes_a_peer_relay() {
        // The REAL migration chain (AF-436/AMUX-3504's own lesson, walked into
        // here): ensure_fleet_tables's base cmd_history predates `card_id`,
        // `delivery`, `submit_verdict` — those arrive via migrations/0014 and
        // 0016. A hand-rolled ALTER would test a schema production never runs.
        let mut conn = crate::db::migrate::test_memdb();
        crate::db::migrate::apply_all(&mut conn).expect("schema");
        // A real human send: type='user' (session_verbs.rs's own distinction —
        // `record_history` true -> ctype="user"; a peer's `amux send` instead
        // stamps ctype="session", origin=<sender>). The LATER row here is the
        // peer relay, which is the exact case that must NOT count: a lane
        // fielding nothing but inter-session traffic must not look freshly
        // human-messaged.
        conn.execute(
            "INSERT INTO cmd_history (text, type, session, ts, origin) VALUES (?,?,?,?,?)",
            rusqlite::params![
                "hi from a person",
                "user",
                "amux-frustrations",
                1_000_i64,
                "owner"
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cmd_history (text, type, session, ts, origin) VALUES (?,?,?,?,?)",
            rusqlite::params![
                "peer relay, not a person",
                "session",
                "amux-frustrations",
                9_000_i64,
                "amux-homepage"
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cmd_history (text, type, session, ts, origin) VALUES (?,?,?,?,?)",
            rusqlite::params![
                "cron fire, not a person",
                "schedule",
                "amux-frustrations",
                9_500_i64,
                ""
            ],
        )
        .unwrap();

        let mut stmt = conn
            .prepare(
                "SELECT session, text, card_id, ts FROM cmd_history \
                 WHERE type='user' AND COALESCE(submit_verdict,'') <> 'stuck' \
                 ORDER BY ts ASC, id ASC",
            )
            .unwrap();
        let rows: Vec<(String, String, Option<String>, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let out = last_human_ts_from_user_messages(&rows);
        assert_eq!(
            out.get("amux-frustrations"),
            Some(&1_000),
            "the peer relay (ts=9000) and the schedule fire (ts=9500) are both LATER \
             than the real human message (ts=1000) but must not win: the query's own \
             type='user' filter, not the aggregation, is what excludes them"
        );
    }
}

#[cfg(test)]
#[path = "status_chaos_tests.rs"]
mod status_chaos_tests;

#[cfg(test)]
mod discovery_race_tests {
    use super::*;

    /// AMUX-4637: the race is 503 with Retry-After and keeps its message; any
    /// other build failure stays 500.
    #[tokio::test]
    async fn a_discovery_race_is_503_with_retry_after_and_other_failures_stay_500() {
        // The construction site: a moved epoch or a moved registry is the race.
        // AMUX-4838 made the samples Option; measured values behave as before.
        assert_eq!(race_verdict(1, 1, Some(7), Some(7)), RaceVerdict::Fresh);
        assert_eq!(
            race_verdict(1, 1, Some(7), Some(8)),
            RaceVerdict::Raced,
            "a registry change alone is a race"
        );
        assert_eq!(race_verdict(1, 2, Some(7), Some(7)), RaceVerdict::Raced);
        let raced: anyhow::Error = DiscoveryRaced.into();

        let r = discovery_failure(&raced, raced.to_string());
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            r.headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        let body = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], "sessions list changed during discovery; retry");

        // Wrapped in context, the way sessions-git reports it, it is still the race.
        let wrapped = anyhow::Error::from(DiscoveryRaced).context("session list unavailable");
        let r = discovery_failure(&wrapped, format!("{wrapped:#}"));
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);

        // CONTROLS: the same words untyped, and an ordinary failure, stay 500
        // with no Retry-After.
        let untyped = anyhow::anyhow!("sessions list changed during discovery; retry");
        let r = discovery_failure(&untyped, untyped.to_string());
        assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(r.headers().get(axum::http::header::RETRY_AFTER).is_none());
        let db = anyhow::anyhow!("database query failed");
        assert_eq!(
            discovery_failure(&db, db.to_string()).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn dashboard_retries_only_short_discovery_races_before_surfacing_failure() {
        let raced: anyhow::Error = DiscoveryRaced.into();
        assert_eq!(
            dashboard_race_retry_delay(1, &raced),
            Some(std::time::Duration::from_millis(125))
        );
        assert_eq!(
            dashboard_race_retry_delay(2, &raced),
            Some(std::time::Duration::from_millis(250))
        );
        assert_eq!(dashboard_race_retry_delay(3, &raced), None);

        let busy: anyhow::Error = BuilderBusy { waited_s: 30.0 }.into();
        assert_eq!(dashboard_race_retry_delay(1, &busy), None);
        let untyped = anyhow::anyhow!("sessions list changed during discovery; retry");
        assert_eq!(dashboard_race_retry_delay(1, &untyped), None);
    }

    /// AMUX-4838: an unreadable registry is NOT a changed registry.
    ///
    /// These are the exact shapes the live instrumentation caught. Annotating
    /// `race_verdict` to name which half moved (with `eprintln!`, because
    /// `tracing` emits nothing in tests) showed all 18 races in one `api::` run
    /// were `<hash>->0` or `0-><hash>`: one sample read the directory and the
    /// other failed to, reported as a change and served as a 503 on a build
    /// that raced with nothing.
    #[test]
    fn an_unreadable_registry_is_not_a_changed_registry() {
        assert_eq!(
            race_verdict(1, 1, Some(11720959678383719654), None),
            RaceVerdict::Unverifiable,
            "the end sample failing to read is not evidence the registry moved"
        );
        assert_eq!(
            race_verdict(1, 1, None, Some(4361722783805985690)),
            RaceVerdict::Unverifiable,
            "the start sample failing to read is not evidence either"
        );
        assert_eq!(race_verdict(1, 1, None, None), RaceVerdict::Unverifiable);
    }

    /// The sentinel that could not have worked: 0 is a REACHABLE fingerprint.
    ///
    /// `registry_fingerprint` seeds its accumulator at 0 and XORs into it, so a
    /// directory containing no `.env` files hashes to 0 legitimately. Under the
    /// old `return 0` an empty registry and an unreadable one were one value,
    /// which is why this had to become `Option` rather than a reserved number.
    #[test]
    fn an_empty_registry_is_a_measured_zero_and_compares_like_any_other_value() {
        assert_eq!(
            race_verdict(1, 1, Some(0), Some(0)),
            RaceVerdict::Fresh,
            "an empty registry that stayed empty did not race"
        );
        assert_eq!(
            race_verdict(1, 1, Some(0), Some(99)),
            RaceVerdict::Raced,
            "a registry that went from empty to populated really did change"
        );
        // And the pair the old code could not tell apart at all.
        assert_ne!(
            race_verdict(1, 1, Some(0), Some(0)),
            race_verdict(1, 1, None, None),
            "empty and unreadable must not be the same verdict"
        );
    }

    /// An epoch move decides on its own, whatever the registry did. Those
    /// counters are in-process and always measured, so a `None` registry must
    /// never soften a real epoch race into `Unverifiable`.
    #[test]
    fn a_moved_epoch_is_a_race_even_when_the_registry_is_unmeasured() {
        assert_eq!(race_verdict(1, 2, None, None), RaceVerdict::Raced);
        assert_eq!(race_verdict(1, 2, Some(7), None), RaceVerdict::Raced);
    }

    /// The three states AT THE SOURCE, which is where the sentinel used to
    /// collapse two of them into one number.
    ///
    /// Deliberately NOT via `AMUX_HOME`: swapping that global is the mechanism
    /// behind the flake this card came from, so a test that set it to make a
    /// point about reading it would be racing the very bug it describes.
    #[test]
    fn the_fingerprint_tells_unreadable_from_empty_from_populated() {
        let dir = tempfile::tempdir().unwrap();

        let missing = dir.path().join("no-such-sessions-dir");
        assert_eq!(
            registry_fingerprint_at(&missing),
            None,
            "an unreadable directory is a NON-MEASUREMENT, not a fingerprint"
        );

        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert_eq!(
            registry_fingerprint_at(&empty),
            Some(0),
            "a readable directory with no .env files is a measured 0"
        );

        let populated = dir.path().join("populated");
        std::fs::create_dir(&populated).unwrap();
        std::fs::write(populated.join("alpha.env"), "X=1").unwrap();
        let one = registry_fingerprint_at(&populated).expect("readable");
        assert_ne!(
            one, 0,
            "a populated registry must not hash to the empty value"
        );

        // The pair the old `return 0` could not tell apart, stated as the
        // inequality that used to be an equality.
        assert_ne!(
            registry_fingerprint_at(&missing),
            registry_fingerprint_at(&empty),
            "unreadable and empty must not be the same answer"
        );

        // And the set really is a set: adding a name moves it, order does not.
        std::fs::write(populated.join("beta.env"), "X=2").unwrap();
        let two = registry_fingerprint_at(&populated).expect("readable");
        assert_ne!(one, two, "a new .env must move the fingerprint");
        std::fs::write(populated.join("gamma.meta.json"), "{}").unwrap();
        assert_eq!(
            registry_fingerprint_at(&populated),
            Some(two),
            "a non-.env file must not move it; .meta.json churn is why this hashes the name set"
        );
    }

    /// AMUX-4764: the SECOND refusal in the same function. AMUX-4637 typed the
    /// race and left the builder-busy `bail!` untyped, so a saturated builder
    /// kept answering 500 and reaching every 5xx sweep as a server fault.
    ///
    /// The untyped control is what makes this a test of the TYPE rather than of
    /// the wording: the identical message built with `anyhow!` must still be a
    /// 500, so a future `bail!` reintroducing the defect cannot pass by having
    /// the right words in it.
    #[tokio::test]
    async fn a_busy_builder_is_503_with_its_own_retry_hint_and_the_same_words_untyped_are_not() {
        let busy: anyhow::Error = BuilderBusy { waited_s: 30.0 }.into();
        let message = busy.to_string();
        assert_eq!(
            message, "sessions list temporarily unavailable: builder busy after 30.0s",
            "Display must keep the pre-AMUX-4764 wording, which clients quote"
        );

        let r = discovery_failure(&busy, message.clone());
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            r.headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("5"),
            "a caller that already waited 30s should not be told to retry in 1s; \
             that hint belongs to DiscoveryRaced, whose answer exists a moment later"
        );
        let body = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], message);

        // Wrapped in context, the way sessions-git reports it, still a refusal.
        let wrapped =
            anyhow::Error::from(BuilderBusy { waited_s: 30.0 }).context("session list unavailable");
        assert_eq!(
            discovery_failure(&wrapped, format!("{wrapped:#}")).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        // THE CONTROL: identical words, untyped, is the shape this card is
        // about and must stay a 500 with no Retry-After.
        let untyped =
            anyhow::anyhow!("sessions list temporarily unavailable: builder busy after 30.0s");
        let r = discovery_failure(&untyped, untyped.to_string());
        assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(r.headers().get(axum::http::header::RETRY_AFTER).is_none());

        // And the two refusals stay distinguishable, so collapsing them into
        // one arm with one hint would redden this.
        let raced: anyhow::Error = DiscoveryRaced.into();
        assert_eq!(retry_after_hint(&raced), Some("1"));
        assert_eq!(retry_after_hint(&busy), Some("5"));
        assert_eq!(retry_after_hint(&untyped), None);
    }
}

#[cfg(test)]
mod picker_companion_tests {
    #[test]
    fn only_a_generated_summary_outranks_the_board_title() {
        assert!(super::task_title_is_generated(Some("generated")));
        assert!(!super::task_title_is_generated(None), "a hand-set summary keeps its place");
    }

    #[test]
    fn claude_code_title_is_the_latest_ai_title_in_the_transcript() {
        let recs = vec![
            serde_json::json!({"type":"custom-title","customTitle":"amux"}),
            serde_json::json!({"type":"ai-title","aiTitle":"Fix the split view"}),
            serde_json::json!({"type":"user","message":"this happens when I open Split View"}),
            serde_json::json!({"type":"ai-title","aiTitle":"  Compact mobile headers  "}),
        ];
        assert_eq!(super::latest_ai_title(&recs).as_deref(), Some("Compact mobile headers"));
        assert_eq!(super::latest_ai_title(&recs[..3]).as_deref(), Some("Fix the split view"));
        assert_eq!(super::latest_ai_title(&recs[..1]), None);
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("t.jsonl");
        std::fs::write(&f, recs.iter().map(|r| r.to_string() + "\n").collect::<String>()).unwrap();
        assert_eq!(super::ai_title_from_file(&f).as_deref(), Some("Compact mobile headers"));
    }

    use super::is_chat_companion_row;

    #[test]
    fn chat_turned_on_keeps_the_worker_and_only_a_companion_is_hidden() {
        // A worker with Chat on carries AMUX_CHAT_COMPANION=1 and no
        // CC_COMPANION_OF: it stays a share target.
        assert!(!is_chat_companion_row("amux", None));
        assert!(!is_chat_companion_row("amux", Some("")));
        // Its companion is hidden either way it is marked.
        assert!(is_chat_companion_row("amux@chat", None));
        assert!(is_chat_companion_row("amux-chat-1", Some("amux")));
    }
}

#[cfg(test)]
mod config_overlay_tests {
    use super::*;

    #[test]
    fn a_pending_write_replaces_the_stale_field_and_nothing_else() {
        let json = r#"[{"name":"a","tags":["x","y"],"desc":"d"},{"name":"b","tags":["x"]}]"#;
        let mut f = serde_json::Map::new();
        f.insert("tags".into(), json!(["x"]));
        let out = overlay_rows(json, &[("a".into(), f)]).unwrap();
        let v: Vec<Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(v[0]["tags"], json!(["x"]));
        assert_eq!(v[0]["desc"], json!("d"));
        assert_eq!(v[1]["tags"], json!(["x"]));
    }

    /// A switched model shows in the list being served, which is no longer dropped for it:
    /// every page waited for a full build and got a 503 (2026-12-26).
    #[tokio::test]
    async fn a_model_change_is_laid_over_the_served_list() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let lane = "overlay-model-lane";
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join(format!("sessions/{lane}.env")), "CC_DIR=\"/tmp\"\nCC_FLAGS=\"--model claude-haiku-5-5\"\n").unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&home.path().join("t.db")).unwrap());
        let state = AppState { store: store.clone(), started: std::time::Instant::now(), build_hash: "test".into(),
            auth_token: None, reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)) };
        let out = crate::api::session_verbs::config_patch(&state, lane, &json!({"model": "claude-sonnet-5-5"})).await;
        assert!(out.status().is_success(), "{}", out.status());
        let f = config_overlays().lock().unwrap().get(lane).unwrap().1.clone();
        let served = format!(r#"[{{"name":"{lane}","flags":"--model claude-haiku-5-5","active_model":"claude-haiku-5-5","desc":"d"}}]"#);
        let rows: Vec<Value> = serde_json::from_str(&overlay_rows(&served, &[(lane.into(), f)]).unwrap()).unwrap();
        assert!(rows[0]["flags"].as_str().unwrap().contains("claude-sonnet-5-5"), "{rows:?}");
        assert_eq!(rows[0]["model_change"]["state"], json!("next_start"));
        assert_eq!(rows[0]["active_model"], json!("claude-haiku-5-5"), "a stopped worker runs the new one at its next start");
        assert_eq!(rows[0]["desc"], json!("d"));
    }

    #[test]
    fn only_a_model_change_keeps_the_served_list() {
        let keeps = crate::api::session_verbs::only_changes_the_model;
        for b in [json!({"model": "x"}), json!({"effort": "max"}), json!({"provider": "codex", "model": "x"})] { assert!(keeps(&b), "{b}"); }
        // Who may see or reach a worker: an old list must never answer for these.
        for b in [json!({}), json!({"isolated": true}), json!({"model": "x", "tags": ["g"]}), json!({"rename": "y"})] { assert!(!keeps(&b), "{b}"); }
    }

    #[test]
    fn a_confirmed_switch_shows_the_model_it_runs() {
        let env = [("CC_PROVIDER".to_string(), "codex".to_string())].into();
        let meta = json!({"active_model_confirmed":"gpt-6.3-astra","active_model_provider":"codex","active_model_confirmed_at":200,"last_started":190});
        let f = model_fields(&env, &meta);
        assert_eq!((&f["active_model"], &f["provider"]), (&json!("gpt-6.3-astra"), &json!("codex")));
    }

    /// A queued message reaches the list being served without a fleet build,
    /// and the last one gone leaves an empty queue, not the old one.
    #[tokio::test]
    async fn a_queue_change_is_laid_over_the_served_list() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        let lane = "overlay-queue-lane";
        let served = format!(r#"[{{"name":"{lane}","steering":[],"desc":"d"}},{{"name":"other","steering":[]}}]"#);
        let laid = || {
            let f = config_overlays().lock().unwrap().get(lane).unwrap().1.clone();
            let rows: Vec<Value> = serde_json::from_str(&overlay_rows(&served, &[(lane.into(), f)]).unwrap()).unwrap();
            rows
        };
        let write = |sql: &'static str| {
            let store = store.clone();
            async move {
                store.write_async(move |c| { c.execute_batch(sql)?; Ok(crate::db::WriteOutcome { applied: true, events: vec![] }) }).await.unwrap();
            }
        };
        write("INSERT INTO steering_queue(id,session,text,queued_at,guard) VALUES('q1','overlay-queue-lane','first',1,''),('q2','overlay-queue-lane','second',2,''),('q3','other','not mine',3,'')").await;
        assert!(overlay_steering_queue(&store, lane).await);
        let rows = laid();
        let texts: Vec<_> = rows[0]["steering"].as_array().unwrap().iter().map(|m| m["text"].as_str().unwrap()).collect();
        assert_eq!(texts, ["first", "second"]);
        assert_eq!(rows[0]["desc"], json!("d"));
        assert_eq!(rows[1]["steering"], json!([]), "another worker's row is untouched");
        write("DELETE FROM steering_queue WHERE session='overlay-queue-lane'").await;
        assert!(overlay_steering_queue(&store, lane).await);
        assert_eq!(laid()[0]["steering"], json!([]));
    }
}

#[cfg(test)]
mod subagent_scan_cache_tests {

    /// AF-1032: a kept snapshot is adopted only while young and while the
    /// registry is the one it was built against; anything else rebuilds cold.
    #[test]
    fn a_kept_snapshot_is_adopted_only_young_and_with_the_same_registry() {
        let raw = |published: f64| serde_json::json!({"registry": "42", "published": published, "json": "[]"}).to_string();
        let (ok, _, kept) = super::adoptable(&raw(1000.0), 1060.0, Some(42));
        assert_eq!(ok, "adopted");
        assert_eq!(kept, Some(("[]".to_string(), 42, 1000.0)));
        assert_eq!(super::adoptable(&raw(1000.0), 1000.0 + super::PERSISTED_MAX_AGE_S + 1.0, Some(42)).0, "too_old");
        assert_eq!(super::adoptable(&raw(1000.0), 1060.0, Some(43)).0, "registry_changed", "a worker added or deleted since");
        assert_eq!(super::adoptable(&raw(1000.0), 1060.0, None).0, "registry_changed", "an unreadable registry is not a match");
        assert_eq!(super::adoptable(&raw(2000.0), 1000.0, Some(42)).0, "too_old", "a snapshot from the future is not trusted");
        assert_eq!(super::adoptable("{", 1000.0, Some(42)).0, "unreadable");
    }

    /// AF-1011: one background refresh at a time, and the flag clears when
    /// the refresh ends, including when it panics.
    #[test]
    fn a_background_refresh_runs_once_at_a_time_and_always_clears() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let first = super::spawn_refresh_with(move || {
            let _ = release_rx.recv();
        })
        .ok()
        .expect("the first refresh starts");
        assert!(
            matches!(super::spawn_refresh_with(|| {}), Err(super::RefreshSpawn::AlreadyRunning)),
            "a second caller must serve the snapshot, not start another fleet scrape"
        );
        release_tx.send(()).unwrap();
        first.join().unwrap();
        let panicking = super::spawn_refresh_with(|| panic!("build failed")).ok().expect("free again after the first ended");
        assert!(panicking.join().is_err());
        let after = super::spawn_refresh_with(|| {}).ok().expect("a panicking refresh must not block every later one");
        after.join().unwrap();
    }

    use super::{subagent_cache_step, SubagentCacheStep, SUBAGENT_SCAN_TTL_S};

    #[test]
    fn a_request_gets_the_last_answer_and_a_stale_one_starts_a_scan() {
        let t = 1_000_000.0;
        let mut started = 0;
        assert_eq!(super::last_answer_and_refresh(t, t - 1.0, "kept", || started += 1), "kept");
        assert_eq!(started, 0, "a fresh answer starts nothing");
        assert_eq!(super::last_answer_and_refresh(t, t - SUBAGENT_SCAN_TTL_S - 1.0, "old", || started += 1), "old");
        assert_eq!(super::last_answer_and_refresh(t, 0.0, "", || started += 1), "", "the first request does not wait either");
        assert_eq!(started, 2);
    }

    /// Mac hog RCA 20261026-235522: callers that find the cache stale while a
    /// scan is already running reuse the old answer instead of starting a
    /// second walk of ~/.claude/projects.
    #[test]
    fn a_stale_cache_with_a_scan_in_flight_is_reused_not_rescanned() {
        let t = 1_000_000.0;
        assert_eq!(subagent_cache_step(t, t - 1.0, false), SubagentCacheStep::Fresh);
        assert_eq!(subagent_cache_step(t, t - 1.0, true), SubagentCacheStep::Fresh);
        assert_eq!(subagent_cache_step(t, t - SUBAGENT_SCAN_TTL_S - 1.0, true), SubagentCacheStep::InFlight);
        assert_eq!(subagent_cache_step(t, t - SUBAGENT_SCAN_TTL_S - 1.0, false), SubagentCacheStep::Scan);
        assert_eq!(subagent_cache_step(t, 0.0, false), SubagentCacheStep::Scan, "an empty cache scans");
        // The walk takes seconds under load; a 10s TTL kept it running.
        const { assert!(SUBAGENT_SCAN_TTL_S >= 30.0) };
    }
}

#[cfg(test)]
mod spawn_group_tests {
    use super::*;

    fn set(gs: &[&str]) -> std::collections::BTreeSet<String> {
        gs.iter().map(|g| g.to_string()).collect()
    }

    /// The rule alone: inherit when none named (never `admin`), allow a
    /// subset, refuse a group the creator is not in unless it speaks for the owner.
    #[test]
    fn spawn_groups_inherits_allows_a_subset_and_refuses_a_wider_set() {
        let boss = set(&["admin", "amux", "ops"]);
        assert_eq!(spawn_groups(&boss, None, false, true), SpawnGroups::Inherited(vec!["amux".into(), "ops".into()]));
        assert_eq!(spawn_groups(&boss, Some(&["Ops".into()]), false, true), SpawnGroups::Requested);
        assert_eq!(spawn_groups(&boss, Some(&[]), false, true), SpawnGroups::Requested, "explicit none is an opt-out");
        assert_eq!(spawn_groups(&boss, Some(&["ops".into(), "gtm".into()]), false, true),
            SpawnGroups::Refused(vec!["gtm".into()]));
        assert_eq!(spawn_groups(&boss, Some(&["gtm".into()]), true, true), SpawnGroups::Requested);
        assert_eq!(spawn_groups(&set(&[]), None, false, true), SpawnGroups::Inherited(vec![]));
        // The owner's off switch: nothing inherited, an explicit subset still allowed.
        assert_eq!(spawn_groups(&boss, None, false, false), SpawnGroups::InheritOff);
        assert_eq!(spawn_groups(&boss, Some(&["ops".into()]), false, false), SpawnGroups::Requested);
    }

    #[test]
    fn requested_tags_reads_arrays_strings_and_absence() {
        assert_eq!(requested_tags(&json!({})), None);
        assert_eq!(requested_tags(&json!({"tags": null})), None);
        assert_eq!(requested_tags(&json!({"tags": ["a", " b ", ""]})), Some(vec!["a".into(), "b".into()]));
        assert_eq!(requested_tags(&json!({"tags": "a, b"})), Some(vec!["a".into(), "b".into()]));
        assert_eq!(requested_tags(&json!({"tags": []})), Some(vec![]));
    }

    async fn create(headers: &[(&str, &str)], body: serde_json::Value) -> (StatusCode, serde_json::Value) {
        let mut h = HeaderMap::new();
        for (k, v) in headers {
            h.insert(axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap());
        }
        let st = crate::api::standing_approvals::tests::test_state();
        let resp = create_session_legacy(State(st), h, Some(Json(body))).await;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    /// The shipped handler: a worker's new worker lands in its groups and can
    /// be told apart from the owner's; a wider request is refused before any
    /// file is written.
    #[tokio::test]
    async fn a_worker_created_worker_joins_its_creators_groups() {
        let dir = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(dir.path());
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("boss.env"), "CC_TAGS=amux,admin,ops\n").unwrap();
        std::fs::write(sessions.join("lead.env"), "CC_TAGS=amux,ops\n").unwrap();
        let wd = dir.path().join("work");
        let wd = wd.to_string_lossy();
        let groups_of = |n: &str| crate::api::session_verbs::lane_groups(n);
        let env_of = |n: &str| std::fs::read_to_string(sessions.join(format!("{n}.env"))).unwrap_or_default();

        let (s, b) = create(&[("x-amux-session", "boss")], json!({"name": "kid", "dir": wd, "start": false})).await;
        assert!(s.is_success(), "{s} {b}");
        assert_eq!(groups_of("kid"), set(&["amux", "ops"]), "inherits, never admin");
        assert!(env_of("kid").contains("CC_SPAWNED_BY=\"boss\"") || env_of("kid").contains("CC_SPAWNED_BY=boss"),
            "{}", env_of("kid"));

        let (s, _) = create(&[("x-amux-session", "boss")], json!({"name": "solo", "dir": wd, "start": false, "tags": []})).await;
        assert!(s.is_success());
        assert!(groups_of("solo").is_empty(), "explicit [] opts out");

        let (s, b) = create(&[("x-amux-session", "lead")],
            json!({"name": "wide", "dir": wd, "start": false, "tags": ["ops", "gtm"]})).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
        assert_eq!(b["code"], "worker_group_membership_refused");
        assert_eq!(b["groups"], json!(["gtm"]));
        assert!(!sessions.join("wide.env").exists(), "refused before anything is written");
        let (s, _) = create(&[("x-amux-session", "lead")],
            json!({"name": "narrow", "dir": wd, "start": false, "tags": ["OPS"]})).await;
        assert!(s.is_success(), "a subset of the creator's groups is allowed");
        // An admin-group worker speaks for the owner and may name any group.
        let (s, _) = create(&[("x-amux-session", "boss")],
            json!({"name": "adminkid", "dir": wd, "start": false, "tags": ["gtm"]})).await;
        assert!(s.is_success());
        assert_eq!(groups_of("adminkid"), set(&["gtm"]));

        // The owner's switch, set at GROUP scope (~/.amux/env/<group>.env), is
        // read for the creator through the real resolver.
        std::fs::create_dir_all(dir.path().join("env")).unwrap();
        std::fs::write(dir.path().join("env/ops.env"), "AMUX_SPAWN_INHERIT_GROUPS=0\n").unwrap();
        let (s, _) = create(&[("x-amux-session", "lead")], json!({"name": "offkid", "dir": wd, "start": false})).await;
        assert!(s.is_success());
        assert!(groups_of("offkid").is_empty(), "group-scope off switch: {}", env_of("offkid"));
        assert!(env_of("offkid").contains("CC_SPAWNED_BY"), "lineage is still recorded");
        // A worker-scope 1 beats the group's 0.
        std::fs::write(sessions.join("lead.env"), "CC_TAGS=amux,ops\nAMUX_SPAWN_INHERIT_GROUPS=1\n").unwrap();
        let (s, _) = create(&[("x-amux-session", "lead")], json!({"name": "onkid", "dir": wd, "start": false})).await;
        assert!(s.is_success());
        assert_eq!(groups_of("onkid"), set(&["amux", "ops"]));

        // The owner (no worker header) names any group and is not a creator.
        let (s, _) = create(&[], json!({"name": "mine", "dir": wd, "start": false, "tags": ["gtm"]})).await;
        assert!(s.is_success());
        assert_eq!(groups_of("mine"), set(&["gtm"]));
        assert!(!env_of("mine").contains("CC_SPAWNED_BY"));
    }
}

#[cfg(test)]
mod sessions_delta_tests {
    use super::sessions_delta;
    use serde_json::{json, Value};

    fn list(rows: &[(&str, u32)]) -> String {
        // Padding, so one changed row is a small part of the list.
        json!(rows.iter().map(|(n, v)| json!({"name": n, "v": v, "pad": "x".repeat(200)})).collect::<Vec<_>>()).to_string()
    }

    /// What the page does with a patch (app.js _sessionsFromAnswer).
    fn patched(old: &str, delta: &str) -> Value {
        let d: Value = serde_json::from_str(delta).unwrap();
        let mut rows: Vec<Value> = serde_json::from_str(old).unwrap();
        for r in d["rows"].as_array().unwrap() {
            match rows.iter_mut().find(|o| o["name"] == r["name"]) {
                Some(o) => *o = r.clone(),
                None => rows.push(r.clone()),
            }
        }
        if let Some(order) = d["order"].as_array() {
            rows = order.iter().map(|n| rows.iter().find(|r| &r["name"] == n).unwrap().clone()).collect();
        }
        Value::Array(rows)
    }

    #[test]
    fn a_known_list_gets_only_its_changed_rows_and_an_unknown_one_gets_everything() {
        let a = list(&[("t1", 1), ("t2", 1), ("t3", 1), ("t4", 1)]);
        assert!(sessions_delta("", "\"d-a\"", &a).is_none(), "nobody holds a list yet");
        let b = list(&[("t1", 1), ("t2", 2), ("t3", 1), ("t4", 1)]);
        let d = sessions_delta("\"d-a\"", "\"d-b\"", &b).expect("a patch");
        assert!(d.len() < b.len() / 2, "{d}");
        assert!(!d.contains("t1") && d.contains("t2"), "{d}");
        assert_eq!(patched(&a, &d), serde_json::from_str::<Value>(&b).unwrap());
        assert!(sessions_delta("\"d-never-sent\"", "\"d-b\"", &b).is_none());
        assert!(sessions_delta("W/\"d-a\"", "\"d-b\"", &b).is_some(), "a proxy may weaken the validator");
    }

    #[test]
    fn a_worker_added_removed_or_moved_is_carried_by_the_order() {
        let a = list(&[("o1", 1), ("o2", 1), ("o3", 1), ("o4", 1), ("o5", 1)]);
        sessions_delta("", "\"o-a\"", &a);
        let b = list(&[("o3", 1), ("o1", 1), ("new", 1), ("o4", 1), ("o5", 1)]);
        let d = sessions_delta("\"o-a\"", "\"o-b\"", &b).expect("a patch");
        assert_eq!(patched(&a, &d), serde_json::from_str::<Value>(&b).unwrap());
    }

    #[test]
    fn a_list_that_mostly_changed_is_sent_whole() {
        let a = list(&[("m1", 1), ("m2", 1)]);
        sessions_delta("", "\"m-a\"", &a);
        assert!(sessions_delta("\"m-a\"", "\"m-b\"", &list(&[("m1", 2), ("m2", 2)])).is_none());
    }
}

#[cfg(test)]
mod sessions_body_memo_tests {
    use super::*;

    #[test]
    fn an_unchanged_list_reuses_its_body_and_a_changed_one_does_not() {
        let a = r#"[{"name":"w","status":"idle","status_evidence":{"x":1}}]"#.to_string();
        let (b1, e1) = sessions_body_etag(a.clone(), true);
        assert!(!b1.contains("status_evidence"), "the dashboard view is slimmed");
        let (b2, e2) = sessions_body_etag(a, true);
        assert!(std::sync::Arc::ptr_eq(&b1, &b2), "an unchanged list is not slimmed again");
        assert_eq!(e1, e2);
        let (b3, e3) = sessions_body_etag(r#"[{"name":"w","status":"active"}]"#.to_string(), true);
        assert_ne!(e1, e3, "a changed list gets a new validator");
        assert!(b3.contains("active"));
    }
}

#[cfg(test)]
mod lane_probe_tests {
    use super::*;

    #[test]
    fn one_answer_reads_as_the_three_listings() {
        let (listing, dead, pid) = split_lane_probe("amux-w:100:50:120:1:41:bash\namux-w:100:50:120:0:42:claude: x\n");
        assert_eq!(parse_list_sessions_line(listing.lines().next().unwrap()), Some(("amux-w", Some(120), Some(50))));
        assert!(sessions_with_all_panes_dead(&dead).is_empty(), "one live pane keeps the worker live");
        assert_eq!(pid, "amux-w:41:bash\namux-w:42:claude: x\n");
        assert_eq!(sessions_with_all_panes_dead(&split_lane_probe("amux-w:1:1:1:1:41:bash").1).len(), 1);
        assert_eq!(split_lane_probe("can't find pane"), Default::default());
    }
}
