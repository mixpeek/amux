//! Goal keeper: keeps a worker going while its owner-set Claude Code `/goal`
//! is not met.
//!
//! # Why this exists
//!
//! Claude Code's `/goal` evaluates the goal each time the agent stops and, if
//! it is not met, sends the agent back to work. That loop does not survive a
//! resume. Measured 2026-09-26 on gs-10-zero-base-cicd: the goal was set at
//! 13:14, evaluated at 13:48, then a resume at 18:50 re-registered it (a
//! `goal_status` record with `sentinel: true`) and no evaluation ran again. The
//! footer still read "◎ /goal active" while the worker sat idle with work it
//! could do, and the owner had to notice ("this needs to have been continued
//! automatically on the harness level. especially since its a /goal").
//!
//! # What counts as an active, unmet goal
//!
//! Two signals, both required: the transcript's latest `goal_status`
//! attachment says `met: false`, AND the provider's footer shows
//! "/goal active" (a cleared goal leaves no footer). The worker's turn must
//! have ended (a background shell may still run) with no progress for
//! `AMUX_GOAL_CONTINUE_IDLE_S` (120s), which also means Claude Code's own loop
//! did not continue it. Auto-continue lanes are included: the keeper defers to
//! board-drive only when board-drive actually delivered within the interval.
//!
//! # Bounds
//!
//! At most one continue per `AMUX_GOAL_CONTINUE_INTERVAL_S` (600s). A continue
//! after which the agent did no WORK counts as no progress; after two in a row
//! the keeper stops for that goal (`goal_continue_exhausted`) until the goal
//! changes or someone else sends the worker a message. The text tells the agent
//! to stop and list what needs the owner when only that remains, so a goal
//! blocked on the owner costs two short turns, not a loop.
//!
//! A worker waiting on its own background shell or subagents gets no continue
//! (`waiting on its own background work`): Claude Code wakes it when the job
//! ends. After `AMUX_GOAL_BACKGROUND_WAIT_S` (3600 s) since the last continue
//! one is sent anyway, so a job that never ends cannot hold the goal.
//!
//! WORK, NOT ANY TOOL CALL (owner, 2026-12-03: "make sure amux capabilities
//! dont introduce excess tokens needlessly"). Progress is [`did_work`]: an edit,
//! a write, or a shell command that commits, lands, pushes, sends or writes to
//! an API. Any tool call used to count, so a lane that answered each continue
//! with one read-only status check ("still not live") reset the two-strike stop
//! every time: amux-app, 12-03, 47 continues in a day to a goal whose every
//! remaining step needed the owner, each one a full-context model turn.
//!
//! A STALL STOPS IT TOO, isolated lanes included. The goal-loop guard
//! (`api/goal_loop.rs`) runs on the turn-end pipeline, which skips isolated
//! lanes, so it never saw that same loop. Before each continue the keeper reads
//! the transcript it already loaded: three near-identical turn endings with no
//! work since the first is a stall (`goal_loop::stall_detected`), and the keeper
//! sends nothing (`goal_continue_stalled`) until the lane works, writes
//! something different, or someone writes to it. Sending less is all it does,
//! so the isolation rule holds: the owner's goal is never cleared by amux.
//!
//! # What "met" means (mxp-gs12, 2026-10-17)
//!
//! Claude Code writes `goal_status {met: true, sentinel: true}` when a goal is
//! CLEARED, by `/goal clear` or by an error: at 22:54:45Z an authentication
//! failure logged "Goal cleared after an unrecoverable error" in the same
//! millisecond as a sentinel `met: true`, amux read it as met, and the keeper
//! stopped while the worker's own checker said 44 of 56 rows. An evaluator's
//! real verdict carries `reason`, `iterations` and `durationMs` and no
//! `sentinel`. So a sentinel `met` is a clear, an error clear reads UNKNOWN and
//! keeps being continued (a failure to read the goal never clears it), and a
//! configured checker (`goal_check`, `AMUX_GOAL_CHECK`) outranks both: the
//! checker decides "met". [`resolve`] is the one predicate the payload, the
//! keeper and the schedule gate share.
//!
//! # Usage limits (gs12 review, 2026-10-18)
//!
//! A worker whose last turn ended on a usage limit is held, not continued:
//! a continue into an unexpired limit fails at once and used to spend the
//! two-continue budget, leaving the keeper exhausted through the reset
//! (mxp-gs12, 10-12 17:13Z). The hold ends at the named reset or at an account
//! switch after the limit, and that end clears any exhaustion the limit
//! caused. A continue answered by a 429 is not counted as no progress. The
//! continue also lists the worker's background agents a limit or logout
//! killed (`api::agent_limit_resume`). Log verdicts:
//! `goal_continue_held_for_limit`, `goal_continue_rearmed_after_limit`, and
//! `killed_agents_listed` on `goal_continue_sent`.
//!
//! # Isolated workers
//!
//! The owner set the goal in that CLI, so continuing toward it is the owner's
//! standing instruction, like a schedule: it is delivered with a `goal:` guard,
//! which the isolation gate treats as owner configuration. `AMUX_GOAL_CONTINUE=0`
//! (process env, or scoped per worker/group/global) opts out.

use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;

use super::registry::ids;

const JOB: &str = ids::GOAL_KEEPER;
/// Prefix on every continue, so the keeper can tell its own messages from the
/// owner's when it resets.
pub const MARK: &str = "[amux goal keeper]";

fn env_f64(k: &str, d: f64) -> f64 {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(d)
}

fn enabled(name: &str) -> bool {
    let off = |v: &str| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no");
    // Process env, then worker > group > global (environment::REGISTRY).
    crate::environment::resolve(crate::environment::Scope::Lane(name), "AMUX_GOAL_CONTINUE")
        .map(|v| !off(&v))
        .unwrap_or(true)
}

fn ts_of(r: &Value) -> f64 {
    r["timestamp"]
        .as_str()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.timestamp_millis() as f64 / 1000.0)
        .unwrap_or(0.0)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Goal {
    /// The EVALUATOR said met. A sentinel `met: true` is a clear, never this.
    pub met: bool,
    pub condition: String,
    pub ts: f64,
    pub cleared: Option<Cleared>,
}

/// A `/goal` Claude Code cleared, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Cleared {
    /// Cleared by an error (authentication, usage), not by anyone's decision.
    pub by_error: bool,
    pub why: String,
}

/// The informational Claude Code logs when an error clears a goal.
const ERROR_CLEAR: &str = "Goal cleared after an unrecoverable error";

fn goal_of(r: &Value) -> Option<Goal> {
    let a = &r["attachment"];
    (a["type"] == "goal_status").then(|| {
        let raw_met = a["met"].as_bool().unwrap_or(false);
        let sentinel = a["sentinel"].as_bool().unwrap_or(false);
        Goal {
            met: raw_met && !sentinel,
            condition: a["condition"].as_str().unwrap_or("").to_string(),
            ts: ts_of(r),
            cleared: (raw_met && sentinel).then(|| Cleared {
                by_error: false,
                why: "the /goal was cleared (by /goal clear or amux's goal-loop park)".into(),
            }),
        }
    })
}

/// `(ts, text)` of an error-clear informational record.
fn error_clear_of(r: &Value) -> Option<(f64, String)> {
    let t = r["content"].as_str()?;
    (r["type"] == "system" && t.starts_with(ERROR_CLEAR)).then(|| (ts_of(r), t.chars().take(240).collect()))
}

/// Folds transcript records, oldest first, into the newest goal.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scan {
    pub goal: Option<Goal>,
    err: Option<(f64, String)>,
}

impl Scan {
    /// Clear records and the error informational share a timestamp (to the
    /// millisecond in the specimen); 5 s allows for either order.
    fn attach(g: &mut Goal, err: &(f64, String)) {
        if g.cleared.is_some() && (err.0 - g.ts).abs() <= 5.0 {
            g.cleared = Some(Cleared { by_error: true, why: err.1.clone() });
        }
    }
    pub fn feed(&mut self, r: &Value) {
        if let Some(mut g) = goal_of(r) {
            if let Some(e) = &self.err {
                Self::attach(&mut g, e);
            }
            self.goal = Some(g);
        } else if let Some(e) = error_clear_of(r) {
            if let Some(g) = self.goal.as_mut() {
                Self::attach(g, &e);
            }
            self.err = Some(e);
        }
    }
}

fn relevant(line: &[u8]) -> bool {
    line.windows(11).any(|w| w == b"goal_status") || line.windows(ERROR_CLEAR.len()).any(|w| w == ERROR_CLEAR.as_bytes())
}

/// The newest goal in a transcript tail.
pub fn latest_goal(records: &[Value]) -> Option<Goal> {
    let mut s = Scan::default();
    for r in records {
        s.feed(r);
    }
    s.goal
}

/// The newest `goal_status` in a whole transcript, scanning backward from
/// `len` in chunks until one is found or the file start is reached.
///
/// A fixed tail was not enough: measured 2026-10-09 on mxp-gs12, the goal was
/// set at 01:27Z and by 12:04Z the transcript had grown 7.1 MB past it. The
/// keeper read the last 6 MB, found no goal, and skipped the worker silently
/// while its footer read "/goal active" and it sat idle for hours.
fn last_goal_before(f: &mut std::fs::File, len: u64, chunk: u64) -> Scan {
    use std::io::{Read, Seek, SeekFrom};
    let mut end = len;
    let mut chunk = chunk.max(1);
    // Relevant records AFTER the goal (seen first, going backward).
    let mut later: Vec<Value> = Vec::new();
    while end > 0 {
        let start = end.saturating_sub(chunk);
        let mut buf = Vec::with_capacity((end - start) as usize);
        if f.seek(SeekFrom::Start(start)).is_err() || f.by_ref().take(end - start).read_to_end(&mut buf).is_err() {
            return Scan::default();
        }
        // Unless at the file start, the first line may be cut: leave it whole
        // for the next chunk. A chunk with no newline is inside one long line,
        // so widen it rather than skip what might be the record.
        let first = if start == 0 { 0 } else {
            match buf.iter().position(|&b| b == b'\n') {
                // A newline as the last byte leaves no whole line either.
                Some(i) if i + 1 < buf.len() => i + 1,
                _ => {
                    chunk = chunk.saturating_mul(2);
                    continue;
                }
            }
        };
        for line in buf[first..].split(|&b| b == b'\n').rev() {
            if relevant(line) {
                if let Ok(v) = serde_json::from_slice::<Value>(line) {
                    if goal_of(&v).is_some() {
                        let mut s = Scan::default();
                        s.feed(&v);
                        for r in later.iter().rev() {
                            s.feed(r);
                        }
                        return s;
                    }
                    later.push(v);
                }
            }
        }
        end = start + first as u64;
    }
    let mut s = Scan::default();
    for r in later.iter().rev() {
        s.feed(r);
    }
    s
}

/// A transcript's newest goal, INCREMENTAL: per path it keeps the bytes
/// already read and the last goal seen, and on a later call scans only what
/// was appended. A new or truncated file is scanned backward from its end
/// once ([`last_goal_before`]), so a goal set long ago is still found.
pub fn cached_goal(path: &std::path::Path) -> Result<Option<Goal>, String> {
    use std::io::{Read, Seek, SeekFrom};
    type Cache = std::collections::HashMap<std::path::PathBuf, (u64, Scan)>;
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Cache>> = std::sync::OnceLock::new();
    let len = std::fs::metadata(path).map_err(|e| format!("transcript unreadable: {e}"))?.len();
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let (mut offset, mut scan) = cache.get(path).cloned().unwrap_or((u64::MAX, Scan::default()));
    if offset == u64::MAX || len < offset {
        let mut f = std::fs::File::open(path).map_err(|e| format!("transcript unreadable: {e}"))?;
        scan = last_goal_before(&mut f, len, 4 << 20);
        offset = len;
    } else if len > offset {
        let mut buf = Vec::new();
        if let Ok(mut f) = std::fs::File::open(path) {
            if f.seek(SeekFrom::Start(offset)).is_ok() {
                let _ = f.take(len - offset).read_to_end(&mut buf);
            }
        }
        // Only whole lines; a half-written last record is read next time.
        let whole = buf.iter().rposition(|&b| b == b'\n').map(|i| i + 1).unwrap_or(0);
        for line in buf[..whole].split(|&b| b == b'\n') {
            if relevant(line) {
                if let Ok(v) = serde_json::from_slice::<Value>(line) {
                    scan.feed(&v);
                }
            }
        }
        offset += whole as u64;
    }
    let goal = scan.goal.clone();
    cache.insert(path.to_path_buf(), (offset, scan));
    Ok(goal)
}

/// A worker's Claude Code `/goal` for the session payload (amux-helper ask,
/// 2026-10-08: GET /api/sessions/mxp-gs12 carried no goal while the worker
/// showed "/goal active (10m)", and the absence was read as "no goal").
///
/// Polled ~6000 times an hour, so it reads through [`cached_goal`]. Always
/// answers `measured`; a transcript that cannot be read says why instead of
/// leaving the field out.
pub fn goal_payload(name: &str) -> Value {
    let home = crate::api::session_verbs::home();
    let checker = super::goal_check::view(&home, name, crate::config::now_f64());
    let mut v = match crate::api::session_verbs::session_jsonl_path(name) {
        None => goal_view_unread("no transcript for this worker", &checker),
        Some(path) => match cached_goal(&path) {
            // A failure to read the goal never clears it: it reads unknown.
            Err(why) => goal_view_unread(&why, &checker),
            Ok(g) => goal_view(g, || footer_goal_active(name), &checker),
        },
    };
    v["checker"] = checker;
    if let Some((line, since)) = crate::api::prompt_block::current(name) {
        v["blocked_on_prompt"] = serde_json::json!({"line": line, "since": since});
    }
    v
}

/// The goal could not be read. Without a checker that is UNKNOWN with why;
/// with one, the checker still decides.
fn goal_view_unread(why: &str, checker: &Value) -> Value {
    let r = resolve(None, || None, checker);
    let (state, state_why) = if r.state == "none" {
        ("unknown", why.to_string())
    } else {
        (r.state, format!("{}; transcript: {why}", r.why))
    };
    serde_json::json!({"measured": false, "why_unmeasured": why, "active": false, "met": state == "met",
        "state": state, "state_why": state_why})
}

/// The goal as the payload, the keeper and the schedule gate all see it.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// `none`, `unmet`, `met`, `cleared` or `unknown`.
    pub state: &'static str,
    pub why: String,
    /// The keeper continues this worker.
    pub active: bool,
    /// What the pane footer said, when it was read.
    pub footer: Option<bool>,
}

/// THE ONE PREDICATE. The checker (`goal_check`), when configured and
/// measured, decides met; a checker that could not run makes the answer
/// unknown, never met. Without a checker, Claude Code's evaluator decides,
/// a clear is a clear, and an ERROR clear is unknown and still continued.
///
/// The footer is read only when the transcript says an uncleared goal is
/// unmet (owner, 2026-10-10: a cleared `/goal` only removes the footer).
pub fn resolve(goal: Option<&Goal>, footer: impl FnOnce() -> Option<bool>, checker: &Value) -> Resolved {
    #[derive(PartialEq)]
    enum Ck {
        None,
        Met,
        Unmet,
        Unknown(String),
    }
    let ck = if checker["configured"] != true {
        Ck::None
    } else if checker["measured"] == true {
        if checker["met"] == true { Ck::Met } else { Ck::Unmet }
    } else {
        Ck::Unknown(checker["why_unmeasured"].as_str().unwrap_or("the checker has no verdict").to_string())
    };
    let progress = match (checker["done"].as_u64(), checker["total"].as_u64()) {
        (Some(d), Some(t)) => format!(" ({d} of {t})"),
        _ => String::new(),
    };
    let r = |state, why: String, active, footer| Resolved { state, why, active, footer };
    let Some(g) = goal else {
        return match ck {
            Ck::None => r("none", "no /goal and no checker".into(), false, None),
            Ck::Met => r("met", format!("the checker says met{progress}"), false, None),
            Ck::Unmet => r("unmet", format!("the checker says not met{progress}; no /goal is set"), false, None),
            Ck::Unknown(w) => r("unknown", format!("the checker could not decide: {w}"), false, None),
        };
    };
    if let Some(c) = &g.cleared {
        if c.by_error {
            return match ck {
                Ck::Met => r("met", format!("the checker says met{progress}"), false, None),
                Ck::Unmet => r("unmet", format!("Claude Code cleared the goal after an error, and the checker says not met{progress}: {}", c.why), true, None),
                Ck::None => r("unknown", format!("{}; nothing decided it met, so the keeper keeps going", c.why), true, None),
                Ck::Unknown(w) => r("unknown", format!("{}; the checker could not decide either: {w}", c.why), true, None),
            };
        }
        return match ck {
            Ck::Met => r("met", format!("the checker says met{progress}"), false, None),
            _ => r("cleared", c.why.clone(), false, None),
        };
    }
    if g.met {
        return match ck {
            Ck::Unmet => r("unmet", format!("Claude Code's evaluator said met, but the checker says not met{progress}, and the checker decides"), true, None),
            Ck::Unknown(w) => r("unknown", format!("Claude Code's evaluator said met, but the checker could not run: {w}"), false, None),
            _ => r("met", if ck == Ck::Met { format!("the checker says met{progress}") } else { "Claude Code's goal evaluator said met".into() }, false, None),
        };
    }
    if g.condition.trim().is_empty() {
        return r("none", "the goal record has no condition".into(), false, None);
    }
    if ck == Ck::Met {
        return r("met", format!("the checker says met{progress}"), false, None);
    }
    let note = match &ck {
        Ck::Unknown(w) => format!("; the checker could not decide: {w}"),
        Ck::Unmet => format!("; the checker says not met{progress}"),
        _ => String::new(),
    };
    match footer() {
        Some(true) => r("unmet", format!("the /goal is active and not met{note}"), true, Some(true)),
        Some(false) => r("cleared", format!("the footer no longer shows /goal active, so it was cleared{note}"), false, Some(false)),
        // No pane to read (worker stopped): nothing is pursuing the goal.
        None => r("unmet", format!("not met; the worker is not running{note}"), false, None),
    }
}

/// The goal for a worker, resolved, for callers outside the payload (the
/// schedule gate). Blocking: reads the transcript cache and the footer.
pub fn resolved_for(name: &str) -> Resolved {
    let home = crate::api::session_verbs::home();
    let checker = super::goal_check::view(&home, name, crate::config::now_f64());
    match crate::api::session_verbs::session_jsonl_path(name).map(|p| cached_goal(&p)) {
        Some(Ok(g)) => resolve(g.as_ref(), || footer_goal_active(name), &checker),
        Some(Err(why)) => Resolved { state: "unknown", why, active: false, footer: None },
        None => resolve(None, || None, &checker),
    }
}

/// THE BADGE AND THE KEEPER SHARE ONE PREDICATE (owner, 2026-10-10: "goal
/// indicator seems wrong"): both go through [`resolve`].
pub(crate) fn goal_view(goal: Option<Goal>, footer: impl FnOnce() -> Option<bool>, checker: &Value) -> Value {
    let res = resolve(goal.as_ref(), footer, checker);
    let Some(g) = goal else {
        return serde_json::json!({"measured": true, "active": false, "met": res.state == "met",
            "state": res.state, "state_why": res.why});
    };
    let by_error = g.cleared.as_ref().is_some_and(|c| c.by_error);
    let cleared = res.state == "cleared" || by_error;
    serde_json::json!({
        "measured": true,
        // `active` is "Claude Code's /goal is set". After a clear by error it
        // is not, though the keeper still pursues it (`keeper_pursuing`): a
        // re-arm loop that read `active` true beside cleared_by_error never
        // re-sent /goal (mxp-gs12, mxp-gs12-soak, tubescience-parity,
        // 2026-11-13, after an account move).
        "active": res.active && !cleared,
        "keeper_pursuing": res.active,
        "met": res.state == "met",
        "evaluator_met": g.met,
        "cleared": cleared,
        "cleared_by_error": by_error,
        "state": res.state,
        "state_why": res.why,
        "footer_active": res.footer,
        "condition": g.condition,
        "since": g.ts,
    })
}

/// Whether the worker's pane footer shows "/goal active", cached 30s per
/// worker so the session list (polled often) costs at most one capture per
/// worker per 30s, and only for workers whose transcript holds an unmet goal.
/// None when the pane cannot be read.
type FooterCache = Mutex<HashMap<String, (std::time::Instant, Option<bool>)>>;

/// A permission prompt replaces the footer, so its absence there says nothing
/// about the goal: this is only read when the transcript holds an unmet goal,
/// and a lane on a prompt read "cleared" for 24 minutes (mixpeek-dev,
/// 2026-11-01) while it was blocked and still owed the goal.
fn footer_shows_goal(pane: &str) -> bool {
    pane.contains("/goal active") || crate::api::prompt_block::prompt_line(pane).is_some()
}

pub(crate) fn footer_goal_active(name: &str) -> Option<bool> {
    static CACHE: std::sync::OnceLock<FooterCache> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(map) = cache.lock() {
        if let Some((at, v)) = map.get(name) {
            if at.elapsed() < std::time::Duration::from_secs(30) {
                return *v;
            }
        }
    }
    // Exact-match target: a bare `amux-x` resolves to a sibling `amux-x-2`
    // pane while `amux-x` is briefly absent.
    let pt = crate::backend::tmux::pane_target(&format!("amux-{name}"));
    let v = std::process::Command::new("tmux")
        .args(["capture-pane", "-p", "-t", &pt, "-S", "-12"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| footer_shows_goal(&String::from_utf8_lossy(&o.stdout)));
    if let Ok(mut map) = cache.lock() {
        map.insert(name.to_string(), (std::time::Instant::now(), v));
    }
    v
}

/// Tool calls the agent made after `since` (progress is an event, not text).
pub fn tool_uses_since(records: &[Value], since: f64) -> usize {
    records
        .iter()
        .filter(|r| r["type"] == "assistant" && ts_of(r) > since)
        .map(|r| {
            r["message"]["content"]
                .as_array()
                .map(|c| c.iter().filter(|p| p["type"] == "tool_use").count())
                .unwrap_or(0)
        })
        .sum()
}

/// Shell calls after `since` that commit, land or push: progress toward a
/// checker-backed goal even before its checker reruns.
pub fn commits_since(records: &[Value], since: f64) -> usize {
    const COMMIT: [&str; 3] = ["git commit", "amux land", "git push"];
    records
        .iter()
        .filter(|r| r["type"] == "assistant" && r["isSidechain"] != true && ts_of(r) > since)
        .map(|r| {
            r["message"]["content"]
                .as_array()
                .map(|c| c.iter().filter(|p| p["type"] == "tool_use" && p["name"] == "Bash"
                    && p["input"]["command"].as_str().is_some_and(|cmd| COMMIT.iter().any(|w| cmd.contains(w)))).count())
                .unwrap_or(0)
        })
        .sum()
}

/// Tool calls after `since` that did WORK ([`did_work`]): what counts as
/// progress after a continue. A read-only check is not progress.
pub fn work_since(records: &[Value], since: f64) -> usize {
    records
        .iter()
        .filter(|r| r["type"] == "assistant" && ts_of(r) > since)
        .map(|r| {
            r["message"]["content"]
                .as_array()
                .map(|c| c.iter().filter(|p| p["type"] == "tool_use" && did_work(&p.to_string())).count())
                .unwrap_or(0)
        })
        .sum()
}

/// A typed user message after `since` that is not the keeper's own.
///
/// Claude Code also writes MACHINE records as `type: user`: background task
/// completions (`<task-notification>`), system reminders, slash-command
/// echoes, and `isMeta` records. Counting those as someone writing to the
/// worker reset the keeper on every finished background task, and the reset
/// also cleared the interval: tubescience-parity was continued at 04:39,
/// 04:44 and 04:54 on 2026-09-27 against a 10-minute minimum.
pub fn foreign_input_since(records: &[Value], since: f64) -> bool {
    records.iter().any(|r| {
        if r["type"] != "user" || ts_of(r) <= since || r["isMeta"] == true {
            return false;
        }
        let text = match &r["message"]["content"] {
            Value::String(s) => s.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter(|p| p["type"] == "text")
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        };
        let t = text.trim();
        !t.is_empty() && !t.contains(MARK) && !t.starts_with('<')
    })
}

#[derive(Default, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Keep {
    condition: String,
    last_sent: f64,
    no_progress: u32,
    exhausted_logged: bool,
    no_record_logged: bool,
    override_logged: bool,
    /// The reset a limit hold was last logged for, so it is logged once.
    held_for_reset: i64,
    /// Set when a passed limit voided the no-progress count; logged once.
    rearmed_after_limit: bool,
    /// Agent deaths at or before this were already listed in a continue.
    listed_until: i64,
    /// A background shell or subagents are running. A worker told to continue
    /// may rightly wait on them, so that turn is not a no-progress turn: the
    /// two-strike budget would stop the keeper before the wait ended.
    background_live: bool,
    /// When the goal's checker last moved (its progress_changed_at), when a
    /// checker is configured. Set each tick beside `background_live`.
    #[serde(skip)]
    checker_moved_at: Option<f64>,
    /// The first-seen time of the permission prompt last reported.
    prompt_reported: f64,
    /// The goal record of the error clear already told about. A cleared goal
    /// is told ONCE per clear: the prompt used to repeat every interval, and a
    /// lane idle on purpose answered each one with a model turn ("still
    /// paused"; mixpeek-cicd-lag, 49 in 400 lines, 2026-11-06), while a reply
    /// that ran any tool reset the two-strike stop.
    cleared_told: f64,
    /// Goal-loop backoff (see [`loop_decide`]): the transcript read so far, the
    /// goal evaluations seen in the window, the strikes, and a pause in force.
    loop_path: String,
    loop_offset: u64,
    loop_evals: Vec<f64>,
    loop_strikes: u32,
    loop_paused_until: f64,
    loop_paused_at: f64,
    /// Resumes of a goal-loop pause that failed in a row. backend, 2026-12-02:
    /// the resume's relaunch outran its 55 s receipt on a loaded host, the
    /// resume answered 502, and the keeper had already cleared its pause, so
    /// nothing tried again and the lane sat paused for 38 minutes.
    loop_resume_failures: u32,
}

// ---- goal-loop backoff (mixpeek-meta-worker, 2026-12-02) ---------------------
//
// Claude Code's own `/goal` evaluator runs at every stop and sends the agent back
// while the goal is unmet. On mixpeek-dev mongo-migrate's transcript logged 943
// `goal_status met:false` records from 01:10 to 02:11Z, each a model call on the
// shared Claude week (95% at 02:08Z), while its checker sat at 50/342, which no
// turn that night could move. This keeper sent it 4 continues; the loop was the
// CLI's. When a lane evaluates its goal more than AMUX_GOAL_LOOP_MAX_EVALS (20)
// times in AMUX_GOAL_LOOP_WINDOW_S (600 s), its checker has not moved in that
// window and it made no commit or land, the keeper pauses it and resumes it
// after a doubling wait (10 min, 20, 40 ... capped at 4 h). The strikes reset
// when the checker moves or a commit lands. AMUX_GOAL_LOOP_BACKOFF=0 opts out.

/// What the backoff does for one lane this tick.
#[derive(Debug, PartialEq)]
pub enum LoopAction {
    None,
    /// Pause for this many seconds.
    Pause(f64),
    /// The pause ran out: resume.
    Resume,
}

/// Goal evaluations (`goal_status`, not met) and whether a commit or land ran,
/// in transcript lines.
pub fn loop_scan(lines: &[&str]) -> (Vec<f64>, bool) {
    let mut evals = Vec::new();
    let mut committed = false;
    for l in lines {
        if l.contains("\"goal_status\"") {
            if let Ok(r) = serde_json::from_str::<Value>(l) {
                let a = &r["attachment"];
                if a["type"] == "goal_status" && a["met"] != true {
                    evals.push(ts_of(&r));
                }
            }
        } else if l.contains("\"tool_use\"") && did_work(l) {
            committed = true;
        }
    }
    (evals, committed)
}

/// A tool call that changes something: an edit or a write, or a shell command
/// that commits, lands, pushes, sends a message or writes to an API. Reads do
/// not count, so a lane that only re-reads its order each turn still loops
/// (mongo-migrate, 12-02 01:10Z); a lane landing fixes and answering pages does
/// not (backend, paused at 22:19Z with four commits and an S1 fix that day).
pub fn did_work(line: &str) -> bool {
    const EDITS: [&str; 4] = ["\"name\":\"Edit\"", "\"name\":\"Write\"", "\"name\":\"MultiEdit\"", "\"name\":\"NotebookEdit\""];
    const SHELL: [&str; 10] = ["git commit", "amux land", "git push", "amux send", "amux post", "amux crm", "-X POST", "-X PATCH", "-X PUT", "-X DELETE"];
    EDITS.iter().any(|e| line.contains(e)) || (line.contains("\"name\":\"Bash\"") && SHELL.iter().any(|c| line.contains(c)))
}

/// Pure decision. `checker_moved_at` is the checker's progress_changed_at (0
/// when it has none), `checker_on` whether a checker is configured.
fn loop_decide(k: &mut Keep, new_evals: &[f64], committed: bool, checker_on: bool, checker_moved_at: f64, now: f64) -> LoopAction {
    if k.loop_paused_until > 0.0 {
        // The wait ran out, or the checker moved since the pause: the reason
        // for it is gone, so resume now (land review F2).
        let moved = checker_moved_at > k.loop_paused_at;
        if now >= k.loop_paused_until || moved {
            k.loop_paused_until = 0.0;
            k.loop_evals.clear();
            if moved {
                k.loop_strikes = 0;
            }
            return LoopAction::Resume;
        }
        return LoopAction::None;
    }
    let window = env_f64("AMUX_GOAL_LOOP_WINDOW_S", 600.0);
    let max = env_f64("AMUX_GOAL_LOOP_MAX_EVALS", 20.0) as usize;
    if committed || (checker_moved_at > 0.0 && now - checker_moved_at < window) {
        k.loop_strikes = 0;
        k.loop_evals.clear();
        return LoopAction::None;
    }
    k.loop_evals.extend(new_evals.iter().copied().filter(|t| *t > 0.0));
    k.loop_evals.retain(|t| now - t < window);
    if !checker_on || k.loop_evals.len() <= max {
        return LoopAction::None;
    }
    k.loop_strikes += 1;
    let wait = (600.0 * 2f64.powi(k.loop_strikes as i32 - 1)).min(14_400.0);
    k.loop_paused_until = now + wait;
    k.loop_paused_at = now;
    k.loop_evals.clear();
    LoopAction::Pause(wait)
}

/// After the keeper's own resume of a goal-loop pause: a success clears the
/// failure count; a failure keeps the lane under the keeper's pause and tries
/// again after a doubling wait (2 min, 4, 8 ... capped at 30), returning the
/// failures so far and the wait.
fn resume_outcome(k: &mut Keep, ok: bool, now: f64) -> Option<(u32, f64)> {
    if ok {
        k.loop_resume_failures = 0;
        return None;
    }
    k.loop_resume_failures += 1;
    let wait = (120.0 * 2f64.powi(k.loop_resume_failures as i32 - 1)).min(1800.0);
    k.loop_paused_until = now + wait;
    Some((k.loop_resume_failures, wait))
}

/// Read the lines a transcript gained since the last tick.
fn loop_read_new(k: &mut Keep, path: &std::path::Path) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let p = path.display().to_string();
    let Ok(mut f) = std::fs::File::open(path) else { return vec![] };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if k.loop_path != p || len < k.loop_offset {
        // A new transcript (a resume) or a rewritten one: start at its end.
        k.loop_path = p;
        k.loop_offset = len;
        return vec![];
    }
    let from = k.loop_offset.max(len.saturating_sub(8_000_000));
    if f.seek(SeekFrom::Start(from)).is_err() {
        return vec![];
    }
    let mut buf = String::new();
    if f.take(len - from).read_to_string(&mut buf).is_err() {
        // Not UTF-8 or unreadable this tick: skip it and read from the end next time.
        k.loop_offset = len;
        return vec![];
    }
    // Keep a partial last line for the next tick.
    let whole = buf.rfind('\n').map(|i| i + 1).unwrap_or(0);
    k.loop_offset = from + whole as u64;
    buf[..whole].lines().map(str::to_string).collect()
}

async fn loop_tick(app: &crate::api::AppState, name: &str, running: bool, now: f64) {
    if !enabled_loop(name) {
        // Turned off while a lane is paused by it: resume that lane, or nothing
        // ever would (land review F1).
        let held = state().lock().ok().and_then(|mut m| {
            m.get_mut(name).filter(|k| k.loop_paused_until > 0.0).map(|k| {
                k.loop_paused_until = 0.0;
                k.loop_evals.clear();
            })
        });
        if held.is_some() {
            let r = crate::api::workers::resume_worker(axum::extract::State(app.clone()), None, axum::extract::Path(name.to_string())).await;
            tracing::info!(target: "amux::goal_keeper", session = %name, verdict = "goal_loop_resumed", reason = "backoff_turned_off",
                resumed = r.status().is_success(), measured = true, n_considered = 1,
                "AMUX_GOAL_LOOP_BACKOFF was turned off while this lane was paused by it; the lane is resumed");
        }
        return;
    }
    let checker = super::goal_check::view(&crate::api::session_verbs::home(), name, now);
    let checker_on = checker["configured"] == true;
    let moved_at = checker["progress_changed_at"].as_f64().unwrap_or(0.0);
    let lines = if running {
        match crate::api::session_verbs::session_jsonl_path(name) {
            Some(path) => {
                let Ok(mut map) = state().lock() else { return };
                let k = map.entry(name.to_string()).or_default();
                loop_read_new(k, &path)
            }
            None => vec![],
        }
    } else {
        vec![]
    };
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let (evals, committed) = loop_scan(&refs);
    let (action, strikes, seen) = {
        let Ok(mut map) = state().lock() else { return };
        let k = map.entry(name.to_string()).or_default();
        // A lane paused by someone else is not resumed by the keeper.
        if !running && k.loop_paused_until == 0.0 {
            return;
        }
        let seen = k.loop_evals.len() + evals.len();
        (loop_decide(k, &evals, committed, checker_on, moved_at, now), k.loop_strikes, seen)
    };
    match action {
        LoopAction::None => {}
        LoopAction::Pause(wait) => {
            // SAID, NOT SILENT (mixpeek-meta-worker, 12-02: mongo-harness and
            // backend both went quiet with nobody told). One line to the lane,
            // before the pause so it is in its history, and to every session
            // in AMUX_GOAL_LOOP_NOTIFY (comma separated, scoped).
            let note = format!(
                "[amux goal keeper] Pausing {name} for {} min: its /goal was evaluated {seen} times in 10 min with the checker unchanged ({}) and no edit, commit, land or message. It resumes on its own after the wait, or as soon as the checker moves. AMUX_GOAL_LOOP_BACKOFF=0 exempts this lane.",
                (wait / 60.0).round() as i64, checker["summary"].as_str().unwrap_or("no summary"));
            let mut told = vec![];
            let mut targets = vec![name.to_string()];
            if let Some(list) = crate::environment::resolve(crate::environment::Scope::Lane(name), "AMUX_GOAL_LOOP_NOTIFY") {
                targets.extend(list.split(',').map(str::trim).filter(|t| !t.is_empty() && *t != name).map(str::to_string));
            }
            for t in &targets {
                let out = crate::api::session_verbs::deliver_automated(app, t, &note, &format!("goal:{name}")).await;
                if !out.refused {
                    told.push(t.clone());
                }
            }
            let r = crate::api::workers::pause_worker(axum::extract::State(app.clone()), axum::extract::Path(name.to_string())).await;
            tracing::warn!(target: "amux::goal_keeper", session = %name, verdict = "goal_loop_backed_off", evals = seen,
                strikes, wait_s = wait as i64, told = %told.join(","), checker_summary = %checker["summary"].as_str().unwrap_or(""), paused = r.status().is_success(),
                measured = true, n_considered = 1,
                "the /goal evaluator looped with the checker unchanged and no commit; the lane is paused and resumes after the wait");
        }
        LoopAction::Resume => {
            let r = crate::api::workers::resume_worker(axum::extract::State(app.clone()), None, axum::extract::Path(name.to_string())).await;
            let ok = r.status().is_success();
            let status = r.status().as_u16();
            let retry = {
                let Ok(mut map) = state().lock() else { return };
                let k = map.entry(name.to_string()).or_default();
                resume_outcome(k, ok, now)
            };
            match retry {
                None => tracing::info!(target: "amux::goal_keeper", session = %name, verdict = "goal_loop_resumed", strikes,
                    resumed = true, measured = true, n_considered = 1,
                    "the goal-loop pause ran out; the lane is resumed"),
                Some((fails, wait)) => tracing::warn!(target: "amux::goal_keeper", session = %name, verdict = "goal_loop_resume_failed",
                    status, failures = fails, retry_in_s = wait as i64, measured = true, n_considered = 1,
                    "the goal-loop pause ran out but the resume failed; the pause is kept and the resume is tried again after the wait"),
            }
        }
    }
}

fn enabled_loop(name: &str) -> bool {
    let off = |v: &str| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no");
    crate::environment::resolve(crate::environment::Scope::Lane(name), "AMUX_GOAL_LOOP_BACKOFF")
        .map(|v| !off(&v))
        .unwrap_or(true)
}

/// Kept on disk, so a server restart does not hand every stuck goal a fresh
/// no-progress budget or forget that it already gave up (implicit state
/// machines inventory 2026-10-31, #20). Loaded on first use, saved after each
/// tick.
fn state_path() -> std::path::PathBuf {
    crate::api::session_verbs::home().join("state").join("goal-keeper.json")
}

fn state() -> &'static Mutex<HashMap<String, Keep>> {
    static S: std::sync::OnceLock<Mutex<HashMap<String, Keep>>> = std::sync::OnceLock::new();
    S.get_or_init(|| Mutex::new(load_state(&state_path())))
}

fn load_state(path: &std::path::Path) -> HashMap<String, Keep> {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or_else(|e| {
            tracing::warn!(path = %path.display(), error = %e, verdict = "goal_keeper_state_unreadable", measured = false,
                "the goal keeper's saved state could not be read; starting fresh");
            HashMap::new()
        }),
        Err(_) => HashMap::new(),
    }
}

fn save_state(path: &std::path::Path, map: &HashMap<String, Keep>) {
    let Ok(body) = serde_json::to_string(map) else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension(format!("json.{}", std::process::id()));
    if std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, path)).is_err() {
        let _ = std::fs::remove_file(&tmp);
        tracing::warn!(path = %path.display(), verdict = "goal_keeper_state_unsaved", "the goal keeper could not save its state");
    }
}

/// What to do for one worker, given its transcript, footer and keeper state.
/// Pure so the bounds are testable.
#[derive(Debug, PartialEq)]
pub enum Decision {
    Skip(&'static str),
    Send(String),
    Exhausted,
    /// The lane's last turns are the same text with no work: not continued.
    Stalled,
}

/// The minimum gap between two continuations of one worker, by anyone.
/// Whether the keeper's decision reads the transcript tail: only for a goal
/// that is active and not met (decide_with skips the rest before any record).
fn wants_tail(res: &Resolved) -> bool {
    res.active && res.state != "met"
}

/// Transcript tails the keeper parsed (a worker with a goal) and skipped (no
/// goal), since start: GET /api/debug/goal-keeper's cost line, and the tick's
/// `goal_keeper_tails` log.
pub static TAILS_PARSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static TAILS_SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn interval_s() -> f64 {
    env_f64("AMUX_GOAL_CONTINUE_INTERVAL_S", 600.0)
}

/// How long a worker waiting on its own background shell or subagents goes
/// without a continue (see decide_with).
pub fn background_wait_s() -> f64 {
    env_f64("AMUX_GOAL_BACKGROUND_WAIT_S", 3600.0)
}

/// The last continuation of each worker by ANY mechanism (the keeper, or a
/// goal-continuation schedule), so two of them never wake one worker within
/// [`interval_s`] of each other. mxp-gs12 measured 84 such double wakes
/// inside ten minutes.
fn wakes() -> &'static Mutex<HashMap<String, (f64, String)>> {
    static W: std::sync::OnceLock<Mutex<HashMap<String, (f64, String)>>> = std::sync::OnceLock::new();
    W.get_or_init(Default::default)
}

pub fn note_wake(name: &str, now: f64, by: &str) {
    if let Ok(mut m) = wakes().lock() {
        m.insert(name.to_string(), (now, by.to_string()));
    }
}

pub fn last_wake(name: &str) -> Option<(f64, String)> {
    wakes().lock().ok()?.get(name).cloned()
}

/// `continue: X` is how a condition that was re-set by a continue looks
/// (mxp-gs12, 10-09); the keeper quotes the goal itself.
fn bare_condition(c: &str) -> &str {
    let t = c.trim();
    t.strip_prefix("continue:").map(str::trim).unwrap_or(t)
}

/// Where the worker's own last turn stands against a usage limit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LimitGate {
    /// The last turn did not end on a usage limit.
    Clear,
    /// It did, and neither the named reset nor an account switch has come.
    Holding { reset_at: i64 },
    /// It did, and the reset passed or the account changed after it.
    Over,
}

/// [`LimitGate`] for a transcript tail, from the provider's structured 429
/// record (`transcript_rate_limit`) and the machine's last account switch.
pub fn limit_gate(records: &[Value], now: i64, account_changed_at: i64) -> LimitGate {
    let Some(reset_at) = crate::api::session_verbs::transcript_rate_limit(records) else {
        return LimitGate::Clear;
    };
    let limited_at = records
        .iter()
        .rev()
        .find(|r| r["type"] == "assistant" && r["error"] == "rate_limit" && r["isSidechain"] != true)
        .map(|r| ts_of(r) as i64)
        .unwrap_or(0);
    let reset_passed = reset_at > 0 && now >= reset_at + crate::api::agent_limit_resume::RESET_GRACE_S;
    let switched = account_changed_at > 0 && limited_at > 0 && account_changed_at >= limited_at;
    if reset_passed || switched {
        LimitGate::Over
    } else {
        LimitGate::Holding { reset_at }
    }
}

/// Did a turn after `since` end on a usage limit? A continue answered by a
/// 429 made no progress because it could not, so it must not count toward
/// exhaustion (gs12 review finding 1: the keeper spent its two continues into
/// a limit, then stayed exhausted through the reset).
pub fn limit_hit_since(records: &[Value], since: f64) -> bool {
    records
        .iter()
        .any(|r| r["type"] == "assistant" && r["error"] == "rate_limit" && r["isSidechain"] != true && ts_of(r) > since)
}

#[cfg(test)]
fn decide(k: &mut Keep, goal: &Goal, res: &Resolved, records: &[Value], now: f64) -> Decision {
    decide_with(k, goal, res, records, now, LimitGate::Clear)
}

fn decide_with(k: &mut Keep, goal: &Goal, res: &Resolved, records: &[Value], now: f64, limit: LimitGate) -> Decision {
    if res.state == "met" {
        return Decision::Skip("goal met");
    }
    if !res.active {
        return Decision::Skip("goal not active (cleared, or the worker is not pursuing it)");
    }
    if k.condition != goal.condition {
        *k = Keep { condition: goal.condition.clone(), ..Default::default() };
    }
    let cleared_by_error = goal.cleared.as_ref().is_some_and(|c| c.by_error);
    if cleared_by_error && k.cleared_told > 0.0 && k.cleared_told == goal.ts {
        return Decision::Skip("goal cleared by an error; told once for this clear");
    }
    match limit {
        // A continue into an unexpired limit fails at once and only spends
        // the no-progress budget the reset will need.
        LimitGate::Holding { .. } => return Decision::Skip("usage limit not reset"),
        // The stop is over: whatever exhaustion the limit caused is void.
        LimitGate::Over if k.no_progress > 0 || k.exhausted_logged => {
            k.no_progress = 0;
            k.exhausted_logged = false;
            k.rearmed_after_limit = true;
        }
        _ => {}
    }
    // The interval ALWAYS holds, whatever else happened since the last send.
    if k.last_sent > 0.0 && now - k.last_sent < interval_s() {
        return Decision::Skip("interval");
    }
    // WAITING ON ITS OWN BACKGROUND WORK: no continue. Claude Code wakes the
    // worker when the job ends, so a continue while it runs only buys a turn
    // that says "still waiting" (token audit, 12-15: amux-app answered 14
    // continues 10 minutes apart with one line each while its land gate waited
    // hours for a slot; amux-cloud 15 of 27). Bounded: after
    // AMUX_GOAL_BACKGROUND_WAIT_S (3600 s) since the last continue one is sent
    // anyway, so a job that never ends (a dev server) cannot hold a goal.
    if k.background_live && k.last_sent > 0.0 && now - k.last_sent < background_wait_s() {
        return Decision::Skip("waiting on its own background work");
    }
    // Someone else writing to the worker resets the no-progress count only.
    if k.last_sent > 0.0 && foreign_input_since(records, k.last_sent) {
        k.no_progress = 0;
        k.exhausted_logged = false;
    } else if k.last_sent > 0.0 && limit != LimitGate::Over && !k.background_live && !limit_hit_since(records, k.last_sent) {
        // A goal with a checker progresses when the checker moves or a commit
        // lands. A status message, a note or a relay answering the continue
        // is not progress toward it: mongo-migrate, 12-13, answered eight
        // continues in a row with messages saying every step left was dated
        // or the owner's, each counted as work, and the two-strike stop never
        // came while its checker sat at 106 of 322.
        let progressed = match k.checker_moved_at {
            Some(moved) => moved > k.last_sent || commits_since(records, k.last_sent) > 0,
            None => work_since(records, k.last_sent) > 0,
        };
        if progressed {
            k.no_progress = 0;
        } else {
            k.no_progress += 1;
        }
    }
    if k.no_progress >= 2 {
        return Decision::Exhausted;
    }
    // A stall (three near-identical turn endings, no work since the first) is
    // a loop a continue only extends; see the module docs.
    if crate::api::goal_loop::stall_detected(&crate::api::goal_loop::turn_ends(records), records).is_some() {
        return Decision::Stalled;
    }
    let cond = bare_condition(&goal.condition).chars().take(400).collect::<String>();
    let lead = if cleared_by_error {
        k.cleared_told = goal.ts;
        format!("Your /goal was cleared by an error, not met (amux keeps it): \"{cond}\". Re-arm it with /goal if you want Claude Code's own check back.")
    } else if goal.met {
        format!("Claude Code's evaluator said your /goal is met, but your goal checker says not: \"{cond}\". The checker decides.")
    } else {
        format!("Your /goal is not met yet: \"{cond}\".")
    };
    Decision::Send(format!(
        "{MARK} {lead} Keep going on everything you can do without the owner. \
         If every remaining step needs the owner, list those in one line and stop."
    ))
}

/// A continue with the lane's top card named. An owner-ranked card (pinned, p0
/// or p1) comes before everything else, including the work in hand.
fn with_top_card(text: String, top: Option<&(String, String, bool)>) -> String {
    match top {
        Some((id, title, true)) => format!("{text} Your top priority is {id}, \"{title}\": do it before anything else, parking what you hold if you must."),
        Some((id, title, false)) => format!("{text} Next on your board: {id}, \"{title}\"."),
        None => text,
    }
}

/// The dedupe key for "this goal was reported met": one notice per goal
/// condition, so a worker re-evaluated as met every tick is told once, and a
/// new /goal on the same worker is told again.
pub fn met_notice_key(condition: &str) -> String {
    use sha2::Digest;
    hex::encode(&sha2::Sha256::digest(condition.trim().as_bytes())[..8])
}

/// Tell the owner a worker's goal is met, once per goal. "Describe what you
/// want" starts a worker on a /goal and promises to say when it finishes
/// (owner, 2026-10-18); the dashboard says so live, this reaches a closed one
/// by web push. Recorded in lane meta (`goal_met_notified`) so a restart does
/// not repeat it. Log: verdict=goal_met_notified with the delivery count, so
/// "no subscriptions" reads as 0 delivered, not as silence.
async fn notify_met_once(app: &crate::api::AppState, name: &str, condition: &str) {
    let key = met_notice_key(condition);
    let meta = crate::api::session_verbs::load_meta(name);
    if crate::api::session_verbs::meta_str(&meta, "goal_met_notified") == key {
        return;
    }
    crate::api::session_verbs::update_meta(name, &[("goal_met_notified", Value::String(key))]);
    let body: String = condition.chars().take(180).collect();
    let results = crate::push::send_all(app, &format!("{name} finished its goal"), &body, name,
        &format!("goal-met:{name}"), &format!("/#peek={name}")).await;
    let delivered = results.iter().filter(|r| r["status"].as_u64().is_some_and(|c| (200..300).contains(&c))).count();
    tracing::info!(target: "amux::goal_keeper", session = %name, verdict = "goal_met_notified",
        delivered, measured = true, n_considered = results.len(),
        "the /goal is met; told the owner by web push ({delivered} of {} subscription(s) delivered)", results.len());
}

/// The worker's turn is over, so a continue lands between turns. A finished
/// turn with a background shell or subagents still running (`agent_state:
/// active`) counts: Claude Code queues a paste whatever runs behind it, the
/// rule board-drive and steering already use. A worker waiting on a prompt,
/// an approval or a limit does not.
fn turn_ended_for_goal(s: &Value) -> bool {
    s["turn_state"] == "completed" && (s["agent_state"] == "idle" || (s["agent_state"] == "active" && background_live(s)))
}

fn background_live(s: &Value) -> bool {
    s["activity"] == "background_shell" || s["activity"] == "subagents"
}

/// How long the worker must be quiet before a continue. Working subagents
/// report progress and one finishing wakes the parent, so silence this long
/// means one is stuck; the wait keeps a healthy fan-out from being nagged.
fn quiet_needed(s: &Value, idle_s: f64) -> f64 {
    if s["activity"] == "subagents" {
        idle_s.max(env_f64("AMUX_GOAL_CONTINUE_SUBAGENT_IDLE_S", 1800.0))
    } else {
        idle_s
    }
}

/// A worker with an open goal cannot continue past a permission prompt, and
/// the keeper cannot answer one (D2). Say so once per prompt: a lane sat on
/// one for 24 minutes with nothing telling anybody (mixpeek-dev, 2026-11-01).
async fn report_goal_prompt(app: &crate::api::AppState, name: &str, line: &str, since: f64, now: f64) {
    if now - since < env_f64("AMUX_GOAL_PROMPT_REPORT_S", 120.0) {
        return;
    }
    if state().lock().map_or(true, |map| map.get(name).is_some_and(|k| k.prompt_reported == since)) {
        return;
    }
    let n = name.to_string();
    let goal = tokio::task::spawn_blocking(move || goal_payload(&n)).await.unwrap_or_default();
    if !matches!(goal["state"].as_str(), Some("unmet" | "unknown")) {
        return;
    }
    // Marked only once there is something to report: a goal set while the
    // prompt is up still gets its report.
    if let Ok(mut map) = state().lock() {
        map.entry(name.to_string()).or_default().prompt_reported = since;
    }
    tracing::warn!(target: "amux::goal_keeper", session = %name, prompt = %line, age_s = (now - since) as i64,
        verdict = "goal_blocked_on_permission_prompt", measured = true, n_considered = 1,
        "a worker with an unmet /goal is stopped on a permission prompt; the keeper cannot answer it");
    crate::push::send_all(app, &format!("{name} is stopped on a permission prompt"), line, name,
        &format!("goal-prompt:{name}"), &format!("/#peek={name}")).await;
}

/// Where a worker's goal check runs: its worktree when it has one. The base
/// directory holds a different checkout, so a check could read "not met" forever.
pub(crate) fn goal_check_dir(s: &Value) -> &str {
    s["worktree_path"].as_str().filter(|p| s["worktree_active"] == true && !p.is_empty())
        .or(s["dir"].as_str())
        .unwrap_or("")
}

async fn tick(app: crate::api::AppState) {
    let Ok(sessions) = crate::api::sessions_legacy::legacy_sessions_values(app.store.clone()).await else {
        return;
    };
    let now = crate::config::now_f64();
    let idle_s = env_f64("AMUX_GOAL_CONTINUE_IDLE_S", 120.0);
    let mut considered = 0usize;
    // AMUX-5277: release answered owner blocks and restore parked goals first.
    let stamped: Vec<String> = sessions
        .iter()
        .filter_map(|s| s["name"].as_str())
        .filter(|n| crate::api::goal_loop::stamped(&crate::api::session_verbs::load_meta(n)))
        .map(str::to_string)
        .collect();
    if !stamped.is_empty() {
        crate::api::goal_loop::restore_tick(&app, &stamped).await;
    }
    // The worker's own checker is a shell schedule (goal_check.rs): keep each
    // one in step with AMUX_GOAL_CHECK and read its newest run. It runs
    // whatever the worker is doing, costs no turn, and drives the goal tile
    // and the stall alert.
    super::goal_check::sync(&app, &sessions, now).await;
    for s in &sessions {
        let name = s["name"].as_str().unwrap_or("").to_string();
        if !name.is_empty() && s["archived"] != true && s["provider"] == "claude" {
            loop_tick(&app, &name, s["running"] == true, now).await;
        }
        if name.is_empty() || s["running"] != true || s["archived"] == true || s["provider"] != "claude" {
            continue;
        }
        // A lane the goal-loop guard parked on the owner is not continued:
        // continuing it is the loop (AMUX-5277).
        if stamped.contains(&name) {
            continue;
        }
        // Auto-continue lanes used to be skipped here as "board-drive continues
        // these". Board-drive continues only a lane it has a card for, and it
        // read tubescience-parity as `mid-turn` while a background shell ran:
        // on 2026-10-31 neither continued it for 18 min with its checker at
        // 4/10. Board-drive now records each delivery as a wake, so the
        // recent-wake check below is the deferral, and only when it acted.
        if let Some((line, since)) = crate::api::prompt_block::current(&name) {
            report_goal_prompt(&app, &name, &line, since, now).await;
        }
        if !turn_ended_for_goal(s) {
            continue;
        }
        let Some(progress_at) = s["last_progress_at"].as_f64() else { continue };
        if now - progress_at < quiet_needed(s, idle_s) || !enabled(&name) {
            continue;
        }
        let Some(path) = crate::api::session_verbs::session_jsonl_path(&name) else { continue };
        let n2 = name.clone();
        // The goal first, from the incremental cache; the transcript tail is
        // parsed only for a worker that has one. Parsing 6 MB of every idle
        // worker's JSONL each tick, goal or not, was the server's largest CPU
        // cost (Mac cpu RCA 20261211-021148: 1382 of ~4000 samples, server at
        // 286-309%, about 60 idle workers and almost none with a goal).
        let tail_path = path.clone();
        let (footer, goal) = tokio::task::spawn_blocking(move || {
            let goal = cached_goal(&path).ok().flatten();
            let footer = footer_goal_active(&n2).unwrap_or(false);
            (footer, goal)
        })
        .await
        .unwrap_or_default();
        let Some(goal) = goal else {
            // The footer says a goal is active but no record of one was
            // found: the keeper cannot continue it, so say so once.
            if footer {
                let Ok(mut map) = state().lock() else { return };
                let k = map.entry(name.clone()).or_default();
                if !k.no_record_logged {
                    k.no_record_logged = true;
                    tracing::warn!(target: "amux::goal_keeper", session = %name, verdict = "goal_footer_without_record",
                        measured = true, n_considered = 1,
                        "footer shows /goal active but the transcript has no goal_status record; the keeper cannot continue this worker");
                }
            }
            continue;
        };
        considered += 1;
        let checker = super::goal_check::view(&crate::api::session_verbs::home(), &name, now);
        let res = resolve(Some(&goal), || Some(footer), &checker);
        if res.state == "met" {
            notify_met_once(&app, &name, &goal.condition).await;
        }
        // A goal-continuation schedule already woke this worker recently.
        if let Some((at, by)) = last_wake(&name) {
            if by != "goal keeper" && now - at < interval_s() {
                tracing::debug!(target: "amux::goal_keeper", session = %name, verdict = "goal_continue_skipped_recent_wake",
                    by = %by, measured = true, n_considered = 1, "another continuation woke this worker {:.0}s ago", now - at);
                continue;
            }
        }
        // The tail is parsed only when the decision can use it: a met or
        // inactive goal is skipped by decide_with before it reads a record.
        // Most idle workers carry an old met or cleared goal, so gating on
        // "has a goal" alone still parsed nearly all of them (re-measured
        // after b1c14e8f3: 1239 samples against 1382).
        let records = if wants_tail(&res) {
            TAILS_PARSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tokio::task::spawn_blocking(move || crate::api::session_verbs::iter_jsonl_tail(&tail_path, 6_000_000)).await.unwrap_or_default()
        } else {
            TAILS_SKIPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Vec::new()
        };
        let now_s = now as i64;
        let account_changed_at = crate::api::session_verbs::observe_claude_account_change(now_s);
        let gate = limit_gate(&records, now_s, account_changed_at);
        let (decision, listed_until, rearmed) = {
            let Ok(mut map) = state().lock() else { return };
            let k = map.entry(name.clone()).or_default();
            k.background_live = background_live(s);
            k.checker_moved_at = (checker["configured"] == true)
                .then(|| checker["progress_changed_at"].as_f64().unwrap_or(0.0));
            let d = decide_with(k, &goal, &res, &records, now, gate);
            if let LimitGate::Holding { reset_at } = gate {
                if k.held_for_reset != reset_at {
                    k.held_for_reset = reset_at;
                    tracing::info!(target: "amux::goal_keeper", session = %name, verdict = "goal_continue_held_for_limit",
                        reset_at, account_changed_at, measured = true, n_considered = 1,
                        "the worker's last turn ended on a usage limit; the keeper waits for its reset or an account switch");
                }
            }
            if matches!(d, Decision::Send(_)) && !k.override_logged && (goal.met || goal.cleared.is_some()) {
                k.override_logged = true;
                let verdict = if goal.met { "goal_met_overruled_by_checker" } else { "goal_continue_after_error_clear" };
                tracing::warn!(target: "amux::goal_keeper", session = %name, verdict, state = res.state,
                    measured = true, n_considered = 1, "continuing a goal Claude Code no longer pursues: {}", res.why);
            }
            if d == Decision::Exhausted || d == Decision::Stalled {
                if k.exhausted_logged {
                    continue;
                }
                k.exhausted_logged = true;
            }
            let rearmed = std::mem::take(&mut k.rearmed_after_limit);
            (d, k.listed_until, rearmed)
        };
        if rearmed {
            tracing::warn!(target: "amux::goal_keeper", session = %name, verdict = "goal_continue_rearmed_after_limit",
                measured = true, n_considered = 1,
                "a usage limit is over; the no-progress count it caused is cleared and the keeper continues the goal");
        }
        match decision {
            Decision::Skip(_) => {}
            Decision::Exhausted => {
                tracing::warn!(target: "amux::goal_keeper", session = %name, verdict = "goal_continue_exhausted",
                    measured = true, n_considered = 1,
                    "two continues produced no work (no edit, commit, land, send or API write); the keeper stops for this goal until it changes or the owner writes");
            }
            Decision::Stalled => {
                tracing::warn!(target: "amux::goal_keeper", session = %name, verdict = "goal_continue_stalled",
                    measured = true, n_considered = 1,
                    "the lane's last three turns ended on the same text with no work; a continue would only extend the loop, so none is sent");
            }
            Decision::Send(text) => {
                // Background agents a limit or logout killed, whose stop is
                // over, ride along (gs12 review finding 1): the owner typed
                // these resumes by hand.
                use crate::api::agent_limit_resume as alr;
                let (killed, notes_considered) = alr::limit_killed_agents(&records, listed_until);
                let over: Vec<_> =
                    killed.into_iter().filter(|k| alr::kill_is_over(k, now_s, account_changed_at)).collect();
                let window_pct = alr::fresh_window_pct();
                let text = alr::resume_text(&text, &over, window_pct, &name);
                // "Keep going" left the lane to pick its own next step, and
                // lanes drifted off direct orders. Name dispatch's top card.
                let top = (!crate::api::session_verbs::session_is_isolated(&name))
                    .then(|| app.store.read().ok().and_then(|c| super::board_drive::top_card(&c, &name, now)))
                    .flatten();
                let top_id = top.as_ref().map(|t| t.0.clone()).unwrap_or_default();
                let text = with_top_card(text, top.as_ref());
                let home = crate::api::session_verbs::home();
                let (text, carried) = super::receipts::attach(&home, &name, &text);
                let out = crate::api::session_verbs::deliver_automated(&app, &name, &text, &format!("goal:{name}")).await;
                if !out.refused {
                    super::receipts::consume(&home, &name, carried);
                    note_wake(&name, now, "goal keeper");
                }
                // IN MESSAGES, LIKE A SCHEDULE FIRE (gs12 review, 2026-10-18):
                // 357 delivered continues into mxp-gs12 were in no history the
                // owner reads. Recorded only once delivery is confirmed, the
                // scheduler's rule, so the tab never shows a send that did not land.
                let recorded = goal_continue_recordable(&out);
                if recorded {
                    crate::api::session_verbs::cmd_hist_record_full(
                        &app,
                        &name,
                        &text,
                        "system",
                        GOAL_KEEPER_ORIGIN,
                        true,
                        crate::api::session_verbs::DeliveryMeta::direct(),
                    )
                    .await;
                }
                tracing::info!(target: "amux::goal_keeper", session = %name, recorded, measured = true, n_considered = 1,
                    verdict = if recorded { "goal_continue_recorded" } else { "goal_continue_not_recorded" },
                    "goal keeper continue and its Messages record");
                if let Ok(mut map) = state().lock() {
                    if let Some(k) = map.get_mut(&name) {
                        k.last_sent = now;
                        if !out.refused {
                            if let Some(newest) = over.iter().map(|a| a.at).max() {
                                k.listed_until = newest;
                            }
                        }
                    }
                }
                tracing::info!(target: "amux::goal_keeper", session = %name, verdict = "goal_continue_sent",
                    submitted = ?out.submitted, refused = out.refused, measured = true, n_considered = 1,
                    killed_agents_listed = over.len(), agent_notifications_considered = notes_considered,
                    window_pct = ?window_pct, limit_gate = ?gate,
                    top_card = %top_id, auto_continue = s["auto_continue"] == true, activity = %s["activity"].as_str().unwrap_or(""),
                    "continued a worker whose /goal is not met: {}", out.message);
            }
        }
    }
    if let Ok(map) = state().lock() {
        save_state(&state_path(), &map);
    }
    tracing::debug!(target: "amux::goal_keeper", measured = true, n_considered = considered,
        tails_parsed = TAILS_PARSED.load(std::sync::atomic::Ordering::Relaxed),
        tails_skipped = TAILS_SKIPPED.load(std::sync::atomic::Ordering::Relaxed),
        verdict = "goal_keeper_tails", "goal keeper tick (transcript tails parsed only for workers with a goal)");
}

/// The Messages `origin` of a goal-keeper continue.
pub const GOAL_KEEPER_ORIGIN: &str = "goal-keeper";

/// A continue goes into Messages only when it landed now: not refused, not
/// parked on the steering queue, and not read back as unsubmitted.
pub(crate) fn goal_continue_recordable(out: &crate::api::session_verbs::AutoDelivery) -> bool {
    !out.refused && out.queue_id.is_none() && out.submitted != Some(false)
}

pub fn spawn(app: crate::api::AppState) -> super::PeriodicTask {
    super::spawn_periodic(JOB, 60, move || {
        let app = app.clone();
        async move { tick(app).await }
    })
}

#[cfg(test)]
mod loop_tests {
    use super::*;

    fn evals(n: usize, now: f64) -> Vec<f64> {
        (0..n).map(|i| now - 300.0 + i as f64).collect()
    }

    // mixpeek-meta-worker, 2026-12-02: 943 evaluations in an hour, checker flat.
    #[test]
    fn a_failed_resume_keeps_the_pause_and_tries_again_after_a_doubling_wait() {
        // backend, 2026-12-02: the resume failed (its relaunch outran the
        // receipt) and the keeper, having cleared its pause, never tried again.
        let mut k = Keep::default();
        let now = 1_000_000.0;
        assert_eq!(resume_outcome(&mut k, false, now), Some((1, 120.0)));
        assert_eq!(k.loop_paused_until, now + 120.0, "the pause is kept, so the next due tick resumes again");
        assert_eq!(loop_decide(&mut k, &[], false, true, 0.0, now + 60.0), LoopAction::None, "not before the wait");
        assert_eq!(loop_decide(&mut k, &[], false, true, 0.0, now + 121.0), LoopAction::Resume, "after it");
        assert_eq!(resume_outcome(&mut k, false, now + 121.0), Some((2, 240.0)));
        for _ in 0..10 {
            resume_outcome(&mut k, false, now);
        }
        assert_eq!(resume_outcome(&mut k, false, now).map(|x| x.1), Some(1800.0), "capped at 30 minutes");
        assert_eq!(resume_outcome(&mut k, true, now), None);
        assert_eq!(k.loop_resume_failures, 0, "a success clears the count");
    }

    #[test]
    fn a_looping_goal_with_a_flat_checker_is_paused_for_a_doubling_wait() {
        let mut k = Keep::default();
        let now = 10_000.0;
        assert_eq!(loop_decide(&mut k, &evals(20, now), false, true, 0.0, now), LoopAction::None, "20 is not over the bound");
        assert_eq!(loop_decide(&mut k, &evals(5, now), false, true, 0.0, now), LoopAction::Pause(600.0));
        assert_eq!(loop_decide(&mut k, &[], false, true, 0.0, now + 300.0), LoopAction::None, "still paused");
        assert_eq!(loop_decide(&mut k, &[], false, true, 0.0, now + 600.0), LoopAction::Resume);
        let later = now + 1_000.0;
        assert_eq!(loop_decide(&mut k, &evals(30, later), false, true, 0.0, later), LoopAction::Pause(1_200.0), "the second strike doubles");
        k.loop_strikes = 20;
        k.loop_paused_until = 0.0;
        assert_eq!(loop_decide(&mut k, &evals(30, later), false, true, 0.0, later), LoopAction::Pause(14_400.0), "capped at 4 h");
    }

    #[test]
    fn a_checker_that_moves_during_the_pause_resumes_the_lane_early() {
        let now = 10_000.0;
        let mut k = Keep::default();
        assert_eq!(loop_decide(&mut k, &evals(30, now), false, true, 0.0, now), LoopAction::Pause(600.0));
        assert_eq!(loop_decide(&mut k, &[], false, true, 0.0, now + 30.0), LoopAction::None);
        assert_eq!(loop_decide(&mut k, &[], false, true, now + 40.0, now + 60.0), LoopAction::Resume, "the checker moved after the pause");
        assert_eq!(k.loop_strikes, 0);
    }

    #[test]
    fn a_commit_or_a_moving_checker_resets_and_no_checker_never_pauses() {
        let now = 10_000.0;
        let mut k = Keep { loop_strikes: 3, ..Default::default() };
        assert_eq!(loop_decide(&mut k, &evals(40, now), true, true, 0.0, now), LoopAction::None);
        assert_eq!(k.loop_strikes, 0, "a commit clears the strikes");
        let mut k = Keep::default();
        assert_eq!(loop_decide(&mut k, &evals(40, now), false, true, now - 60.0, now), LoopAction::None, "the checker moved in the window");
        let mut k = Keep::default();
        assert_eq!(loop_decide(&mut k, &evals(40, now), false, false, 0.0, now), LoopAction::None, "no checker: nothing to say it is stuck");
    }

    #[test]
    fn work_is_an_edit_or_a_write_and_a_read_is_not() {
        let tool = |name: &str, input: &str| format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"{name}","input":{{"command":"{input}"}}}}]}}}}"#);
        assert!(did_work(&tool("Edit", "")));
        assert!(did_work(&tool("Bash", "amux send backend hi")));
        assert!(did_work(&tool("Bash", "curl -sk -X POST https://x")));
        assert!(!did_work(&tool("Read", "")));
        assert!(!did_work(&tool("Bash", "cat ORDER.md")), "re-reading an order is not work");
        let (_, c) = loop_scan(&[&tool("Bash", "amux send backend hi")]);
        assert!(c, "a lane sending messages is working");
    }

    #[test]
    fn the_scan_counts_unmet_evaluations_and_sees_a_commit() {
        let unmet = r#"{"timestamp":"2026-12-02T01:10:00.765Z","attachment":{"type":"goal_status","met":false,"reason":"not yet"}}"#;
        let met = r#"{"timestamp":"2026-12-02T01:11:00Z","attachment":{"type":"goal_status","met":true,"reason":"done"}}"#;
        let commit = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"git commit -m x"}}]}}"#;
        let (e, c) = loop_scan(&[unmet, unmet, met]);
        assert_eq!((e.len(), c), (2, false));
        assert!(e[0] > 1.7e9);
        let (_, c) = loop_scan(&[unmet, commit]);
        assert!(c);
    }
}

#[cfg(test)]
mod tests {
    // Mac cpu RCA 20261211-021148: a met or inactive goal costs no tail parse.
    #[test]
    fn only_an_active_unmet_goal_reads_the_tail() {
        let r = |state: &'static str, active: bool| super::Resolved { state, why: String::new(), active, footer: Some(active) };
        assert!(wants_tail(&r("unmet", true)));
        assert!(!wants_tail(&r("met", true)));
        assert!(!wants_tail(&r("cleared", false)));
        assert!(!wants_tail(&r("unmet", false)));
    }

    /// mixpeek-dev 2026-10-31 21:43-22:01Z: tubescience-parity's turn had
    /// ended with one background shell open, its checker at 4/10, and the
    /// keeper skipped it for 18 min as not idle.
    #[test]
    fn a_turn_ended_with_a_background_shell_is_continued() {
        use serde_json::json;
        let f = super::turn_ended_for_goal;
        let shell = json!({"turn_state": "completed", "agent_state": "active", "activity": "background_shell", "auto_continue": true});
        assert!(f(&shell), "the repro shape");
        assert!(f(&json!({"turn_state": "completed", "agent_state": "idle", "activity": "none"})));
        assert!(!f(&json!({"turn_state": "running", "agent_state": "active", "activity": "tool"})), "mid-turn");
        let subagents = json!({"turn_state": "completed", "agent_state": "active", "activity": "subagents"});
        assert!(f(&subagents), "a stuck subagent must not stall the goal");
        assert_eq!(super::quiet_needed(&subagents, 120.0), 1800.0, "a healthy fan-out is not nagged");
        assert_eq!(super::quiet_needed(&shell, 120.0), 120.0);
        assert!(!f(&json!({"turn_state": "completed", "agent_state": "waiting", "activity": "waiting_for_input"})));
        assert!(!f(&json!({"turn_state": "completed", "agent_state": "rate_limited", "activity": "rate_limited"})));
    }

    #[test]
    fn a_goal_check_runs_in_the_worktree_when_the_worker_has_one() {
        let on = serde_json::json!({"dir": "/repo", "worktree_active": true, "worktree_path": "/repo/.worktrees/w"});
        assert_eq!(super::goal_check_dir(&on), "/repo/.worktrees/w");
        let off = serde_json::json!({"dir": "/repo", "worktree_active": false, "worktree_path": "/repo/.worktrees/w"});
        assert_eq!(super::goal_check_dir(&off), "/repo");
    }

    /// #20: the keeper's record survives a restart (save, then a fresh load).
    #[test]
    fn the_keeper_record_survives_a_restart() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("goal-keeper.json");
        let mut map = HashMap::new();
        map.insert("w".to_string(), Keep { condition: "ship it".into(), no_progress: 3, exhausted_logged: true, ..Default::default() });
        save_state(&path, &map);
        let back = load_state(&path);
        let k = back.get("w").expect("saved");
        assert_eq!((k.condition.as_str(), k.no_progress, k.exhausted_logged), ("ship it", 3, true));
        std::fs::write(&path, "{not json").unwrap();
        assert!(load_state(&path).is_empty(), "a corrupt file starts fresh instead of failing");
    }

    /// Waiting on background work is a right answer to a continue. Counting
    /// it left the keeper exhausted for a job that was still running.
    #[test]
    fn a_continue_answered_by_waiting_on_background_work_is_not_no_progress() {
        let goal = super::Goal { met: false, condition: "ship".into(), ts: 1.0, cleared: None };
        let res = super::Resolved { state: "unmet", why: String::new(), active: true, footer: Some(true) };
        let run = |live| {
            let mut k = super::Keep { condition: "ship".into(), last_sent: 1000.0, background_live: live, ..Default::default() };
            let _ = super::decide(&mut k, &goal, &res, &[], 1000.0 + super::interval_s() + 1.0);
            k.no_progress
        };
        assert_eq!(run(true), 0);
        assert_eq!(run(false), 1, "with nothing running it still counts");
    }

    /// amux-app, 12-15: 14 continues, 10 minutes apart, each answered "the
    /// land gate is still waiting" while that gate ran in the background.
    /// While its own background work runs, a worker gets no continue, until
    /// the bound passes.
    #[test]
    fn a_worker_waiting_on_its_background_work_is_not_continued_until_the_bound() {
        let goal = super::Goal { met: false, condition: "ship".into(), ts: 1.0, cleared: None };
        let res = super::Resolved { state: "unmet", why: String::new(), active: true, footer: Some(true) };
        let at = |live, after| {
            let mut k = super::Keep { condition: "ship".into(), last_sent: 1000.0, background_live: live, ..Default::default() };
            super::decide(&mut k, &goal, &res, &[], 1000.0 + after)
        };
        let waiting = super::Decision::Skip("waiting on its own background work");
        assert_eq!(at(true, super::interval_s() + 1.0), waiting);
        assert_ne!(at(false, super::interval_s() + 1.0), waiting, "nothing running: the usual continue");
        assert_ne!(at(true, super::background_wait_s() + 1.0), waiting, "a job that never ends cannot hold the goal");
    }

    /// mongo-migrate, 12-13: eight continues in a row, each answered by a
    /// message saying every step left was dated or the owner's. A message is
    /// work by `did_work`, so the two-strike stop never came. With a checker
    /// configured, only the checker moving or a commit counts.
    #[test]
    fn a_checker_backed_goal_counts_only_the_checker_or_a_commit_as_progress() {
        use serde_json::json;
        let goal = super::Goal { met: false, condition: "ship".into(), ts: 1.0, cleared: None };
        let res = super::Resolved { state: "unmet", why: String::new(), active: true, footer: Some(true) };
        let bash = |cmd: &str| vec![json!({"type": "assistant", "timestamp": "1970-01-01T00:20:00Z",
            "message": {"content": [{"type": "tool_use", "name": "Bash", "input": {"command": cmd}}]}})];
        let run = |moved: Option<f64>, recs: Vec<serde_json::Value>| {
            let mut k = super::Keep { condition: "ship".into(), last_sent: 1000.0, checker_moved_at: moved, ..Default::default() };
            let _ = super::decide(&mut k, &goal, &res, &recs, 1000.0 + super::interval_s() + 1.0);
            k.no_progress
        };
        let send = || bash("amux send meta --file /tmp/status.txt");
        assert_eq!(run(Some(500.0), send()), 1, "a status message does not move a checker-backed goal");
        assert_eq!(run(Some(1100.0), send()), 0, "the checker moved after the continue");
        assert_eq!(run(Some(500.0), bash("git commit -m fix && amux land")), 0, "a commit is progress before the checker reruns");
        assert_eq!(run(None, send()), 0, "without a checker, any work still counts");
    }

    #[test]
    fn a_permission_prompt_hiding_the_footer_does_not_read_as_cleared() {
        let prompt = "This shell -c script runs rm and could not be checked\nDo you want to proceed?\n\u{276f} 1. Yes\n  2. No\nEsc to cancel";
        assert!(super::footer_shows_goal(prompt));
        assert!(super::footer_shows_goal("x\n/goal active (10m)"));
        assert!(!super::footer_shows_goal("\u{276f} \n\u{23f5}\u{23f5} bypass permissions on"), "a real clear still reads cleared");
    }

    #[test]
    fn a_continue_names_the_lanes_top_card() {
        let ranked = ("MG-1".to_string(), "ship".to_string(), true);
        let plain = ("MG-2".to_string(), "tidy".to_string(), false);
        let t = |c| super::with_top_card("go.".into(), c);
        assert!(t(Some(&ranked)).contains("top priority is MG-1"), "{}", t(Some(&ranked)));
        assert!(t(Some(&plain)).contains("Next on your board: MG-2"));
        assert!(!t(Some(&plain)).contains("before anything else"), "only an owner-ranked card overrides");
        assert_eq!(t(None), "go.");
    }

    #[test]
    fn a_met_goal_is_noticed_once_per_condition() {
        let a = super::met_notice_key("ship dark mode");
        assert_eq!(a, super::met_notice_key("  ship dark mode \n"), "whitespace is not a new goal");
        assert_ne!(a, super::met_notice_key("ship light mode"), "a new goal is noticed again");
        assert_eq!(a.len(), 16);
    }

    /// Only a continue that landed now is written to Messages.
    #[test]
    fn only_a_landed_continue_is_recorded_in_messages() {
        use crate::api::session_verbs::AutoDelivery;
        let d = |submitted: Option<bool>, queue: Option<&str>, refused: bool| AutoDelivery {
            message: String::new(),
            submitted,
            submission: "",
            queue_id: queue.map(str::to_string),
            refused,
        };
        assert!(super::goal_continue_recordable(&d(Some(true), None, false)));
        assert!(super::goal_continue_recordable(&d(None, None, false)), "unread composer: delivered, as the scheduler counts it");
        assert!(!super::goal_continue_recordable(&d(Some(false), None, false)), "not submitted");
        assert!(!super::goal_continue_recordable(&d(None, Some("q1"), false)), "queued, not landed");
        assert!(!super::goal_continue_recordable(&d(Some(false), None, true)), "refused");
    }

    /// A worker whose transcript cannot be found says so: an absent field was
    /// read as "no goal" (amux-helper, mxp-gs12, 2026-10-08).
    /// The `random` case: the transcript's last goal_status is unmet, but
    /// the goal was cleared, so the footer no longer shows it. The badge must
    /// read inactive and say why; an unmet goal WITH the footer stays active;
    /// a met goal never consults the footer.
    #[test]
    fn a_goal_cleared_by_an_error_reads_inactive_while_the_keeper_still_pursues_it() {
        let g = Some(super::Goal { met: false, condition: "ship it".into(), ts: 2.0,
            cleared: Some(super::Cleared { by_error: true, why: "Goal cleared after an unrecoverable error (authentication failed)".into() }) });
        let v = super::goal_view(g, || None, &serde_json::json!({"configured": false}));
        assert_eq!(v["active"], false, "a re-arm loop must see the /goal is gone: {v}");
        assert_eq!(v["cleared_by_error"], true, "{v}");
        assert_eq!(v["keeper_pursuing"], true, "the keeper still keeps it: {v}");
    }

    #[test]
    fn a_cleared_goal_reads_inactive_and_the_footer_is_only_read_for_an_unmet_one() {
        let unmet = || Some(super::Goal { met: false, condition: "use the bumble app".into(), ts: 1.0, cleared: None });
        let v = super::goal_view(unmet(), || Some(false), &serde_json::json!({"configured": false}));
        assert_eq!(v["active"], false, "{v}");
        assert_eq!(v["cleared"], true, "{v}");
        let v = super::goal_view(unmet(), || Some(true), &serde_json::json!({"configured": false}));
        assert_eq!(v["active"], true, "{v}");
        assert_eq!(v["cleared"], false, "{v}");
        let v = super::goal_view(unmet(), || None, &serde_json::json!({"configured": false}));
        assert_eq!(v["active"], false, "no pane to read: nothing is pursuing it: {v}");
        let met = Some(super::Goal { met: true, condition: "x".into(), ts: 1.0, cleared: None });
        let v = super::goal_view(met, || panic!("a met goal must not read the footer"), &serde_json::json!({"configured": false}));
        assert_eq!(v["active"], false, "{v}");
        let v = super::goal_view(None, || panic!("no goal must not read the footer"), &serde_json::json!({"configured": false}));
        assert_eq!(v["active"], false, "{v}");
    }
    #[test]
    fn goal_payload_without_a_transcript_is_unmeasured_not_absent() {
        let v = super::goal_payload("no-such-worker-for-goal-test");
        assert_eq!(v["measured"], false, "{v}");
        assert!(v["why_unmeasured"].as_str().unwrap_or("").len() > 3, "{v}");
        assert_eq!(v["active"], false);
    }

    use super::*;
    use serde_json::json;

    fn goal_rec(ts: &str, met: bool, cond: &str) -> Value {
        json!({"type":"attachment","timestamp":ts,"attachment":{"type":"goal_status","met":met,"condition":cond}})
    }
    /// A tool call that did work (an edit): progress.
    fn tool(ts: &str) -> Value {
        json!({"type":"assistant","timestamp":ts,"message":{"content":[{"type":"tool_use","name":"Edit"}]}})
    }
    /// A read-only check: not progress.
    fn read_only(ts: &str) -> Value {
        json!({"type":"assistant","timestamp":ts,"message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"curl -sk $AMUX_URL/health"}}]}})
    }
    fn user(ts: &str, text: &str) -> Value {
        json!({"type":"user","timestamp":ts,"message":{"content":text}})
    }
    fn t(s: &str) -> f64 { chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp() as f64 }

    /// mxp-gs12, 2026-10-09: the goal record sat 7.1 MB before the end and a
    /// 6 MB tail never saw it. The backward scan finds it at any distance,
    /// including when a chunk boundary cuts the record in half.
    #[test]
    fn a_goal_far_before_the_tail_is_still_found() {
        let dir = std::env::temp_dir().join(format!("goal-far-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.jsonl");
        let mut body = String::new();
        body.push_str(&format!("{}\n", goal_rec("2026-10-08T21:00:00Z", false, "older goal")));
        body.push_str(&format!("{}\n", goal_rec("2026-10-09T01:27:40Z", false, "every proof row passes")));
        for i in 0..2000 {
            body.push_str(&format!("{}\n", json!({"type":"assistant","timestamp":"2026-10-09T02:00:00Z","n":i,"pad":"x".repeat(200)})));
        }
        std::fs::write(&p, &body).unwrap();
        let len = body.len() as u64;
        // Tail reading misses it, as it did live.
        assert!(latest_goal(&crate::api::session_verbs::iter_jsonl_tail(&p, 100_000)).is_none());
        // Every chunk size finds the NEWER goal, whether or not a boundary cuts it.
        for chunk in [97u64, 1000, 4096, 100_000, len + 1] {
            let mut f = std::fs::File::open(&p).unwrap();
            let g = last_goal_before(&mut f, len, chunk).goal.unwrap_or_else(|| panic!("chunk {chunk}: not found"));
            assert_eq!(g.condition, "every proof row passes", "chunk {chunk}");
        }
        let g = cached_goal(&p).unwrap().unwrap();
        assert_eq!(g.condition, "every proof row passes");
        // An appended goal is picked up incrementally.
        let mut more = body.clone();
        more.push_str(&format!("{}\n", goal_rec("2026-10-09T03:00:00Z", true, "every proof row passes")));
        std::fs::write(&p, &more).unwrap();
        assert!(cached_goal(&p).unwrap().unwrap().met);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_the_newest_goal_and_counts_progress_as_tool_calls() {
        let recs = vec![goal_rec("2026-09-26T13:14:37Z", true, "old"), goal_rec("2026-09-26T18:50:42Z", false, "finish cicd"),
                        tool("2026-09-26T19:00:00Z"), user("2026-09-26T19:05:00Z", &format!("{MARK} keep going"))];
        let g = latest_goal(&recs).unwrap();
        assert_eq!((g.met, g.condition.as_str()), (false, "finish cicd"));
        assert_eq!(tool_uses_since(&recs, t("2026-09-26T18:55:00Z")), 1);
        assert_eq!(tool_uses_since(&recs, t("2026-09-26T19:01:00Z")), 0);
        // The keeper's own message is not foreign input; the owner's is.
        assert!(!foreign_input_since(&recs, t("2026-09-26T19:00:00Z")));
        let mut with_owner = recs.clone();
        with_owner.push(user("2026-09-26T19:10:00Z", "whats the status?"));
        assert!(foreign_input_since(&with_owner, t("2026-09-26T19:06:00Z")));
        // Machine records written as `user` are not someone writing.
        let machine = vec![
            user("2026-09-26T19:10:00Z", "<task-notification>\n<task-id>b1</task-id>"),
            user("2026-09-26T19:11:00Z", "<system-reminder>x</system-reminder>"),
            json!({"type":"user","isMeta":true,"timestamp":"2026-09-26T19:12:00Z","message":{"content":"Caveat"}}),
        ];
        assert!(!foreign_input_since(&machine, t("2026-09-26T19:06:00Z")));
    }

    // Owner, 2026-12-03 ("make sure amux capabilities dont introduce excess
    // tokens needlessly"): amux-app got 47 continues in a day while every
    // remaining step needed the owner, because each answer ran one read-only
    // status check and any tool call used to count as progress.
    #[test]
    fn a_read_only_check_is_not_progress_and_a_stall_sends_nothing() {
        let goal = Goal { met: false, condition: "replace instantly".into(), ts: 0.0, cleared: None };
        let base = t("2026-12-03T10:00:00Z");
        let mut k = Keep { condition: goal.condition.clone(), last_sent: base, ..Default::default() };
        // Read-only checks after each continue: two strikes and it stops.
        let recs = vec![read_only("2026-12-03T10:05:00Z")];
        assert!(matches!(dec(&mut k, &goal, &recs, true, base + 700.0), Decision::Send(_)));
        assert_eq!(k.no_progress, 1, "a read-only check is not progress");
        k.last_sent = base + 700.0;
        let recs = vec![read_only("2026-12-03T10:15:00Z")];
        assert_eq!(dec(&mut k, &goal, &recs, true, base + 1400.0), Decision::Exhausted);
        assert_eq!(work_since(&[read_only("2026-12-03T10:15:00Z")], base), 0);
        assert_eq!(work_since(&[tool("2026-12-03T10:15:00Z")], base), 1);
        // Three identical turn endings with no work: a stall, nothing sent,
        // even on a fresh record (an isolated lane the guard never sees).
        let end = |ts: &str| json!({"type":"assistant","timestamp":ts,"message":{"id":ts,"content":[
            {"type":"text","text":"Every remaining step needs you: connect the nine inboxes and add the bot tokens."}]}});
        let stop = |ts: &str| json!({"type":"system","subtype":"stop_hook_summary","timestamp":ts});
        let recs = vec![end("2026-12-03T11:00:00Z"), stop("2026-12-03T11:00:01Z"), read_only("2026-12-03T11:00:30Z"),
            end("2026-12-03T11:01:00Z"), stop("2026-12-03T11:01:01Z"), end("2026-12-03T11:02:00Z"), stop("2026-12-03T11:02:01Z")];
        let mut fresh = Keep { condition: goal.condition.clone(), ..Default::default() };
        assert_eq!(dec(&mut fresh, &goal, &recs, true, t("2026-12-03T11:10:00Z")), Decision::Stalled);
        // Work in the window is progress: continued.
        let mut worked = recs.clone();
        worked.push(tool("2026-12-03T11:01:30Z"));
        worked.sort_by(|a, b| a["timestamp"].as_str().cmp(&b["timestamp"].as_str()));
        let mut fresh = Keep { condition: goal.condition.clone(), ..Default::default() };
        assert!(matches!(dec(&mut fresh, &goal, &worked, true, t("2026-12-03T11:10:00Z")), Decision::Send(_)));
    }

    #[test]
    fn two_idle_continues_exhaust_and_owner_input_or_a_new_goal_resets() {
        let goal = Goal { met: false, condition: "finish cicd".into(), ts: 0.0, cleared: None };
        let mut k = Keep::default();
        let base = t("2026-09-26T20:00:00Z");
        // First continue.
        assert!(matches!(dec(&mut k, &goal, &[], true, base), Decision::Send(_)));
        k.last_sent = base;
        // Too soon.
        assert_eq!(dec(&mut k, &goal, &[], true, base + 60.0), Decision::Skip("interval"));
        // Two intervals with no tool call: second send, then exhausted.
        assert!(matches!(dec(&mut k, &goal, &[], true, base + 700.0), Decision::Send(_)));
        k.last_sent = base + 700.0;
        assert_eq!(dec(&mut k, &goal, &[], true, base + 1400.0), Decision::Exhausted);
        // Progress would have kept it going.
        let mut k2 = Keep { condition: "finish cicd".into(), last_sent: base, ..Default::default() };
        let recs = vec![tool("2026-09-26T20:05:00Z")];
        assert!(matches!(dec(&mut k2, &goal, &recs, true, base + 700.0), Decision::Send(_)));
        assert_eq!(k2.no_progress, 0);
        // The owner writing resets the count...
        let owner = vec![user("2026-09-26T20:30:00Z", "keep going")];
        assert!(matches!(dec(&mut k, &goal, &owner, true, base + 2000.0), Decision::Send(_)));
        // ...but never the interval: a task notification or an owner message
        // one minute after a send does not allow another send.
        let mut k4 = Keep { condition: "finish cicd".into(), last_sent: base, ..Default::default() };
        let noise = vec![user("2026-09-26T20:01:00Z", "<task-notification>done"), user("2026-09-26T20:02:00Z", "hi")];
        assert_eq!(dec(&mut k4, &goal, &noise, true, base + 300.0), Decision::Skip("interval"));
        // A new goal resets too.
        let mut k3 = Keep { condition: "old".into(), last_sent: base, no_progress: 5, ..Default::default() };
        assert!(matches!(dec(&mut k3, &goal, &[], true, base + 10.0), Decision::Send(_)));
        // Met or cleared: never.
        assert_eq!(dec(&mut Keep::default(), &Goal { met: true, ..goal.clone() }, &[], true, base), Decision::Skip("goal met"));
        assert!(matches!(dec(&mut Keep::default(), &goal, &[], false, base), Decision::Skip(_)));
    }

    fn dec(k: &mut Keep, g: &Goal, recs: &[Value], footer: bool, now: f64) -> Decision {
        let res = resolve(Some(g), || Some(footer), &json!({"configured": false}));
        decide(k, g, &res, recs, now)
    }

    fn dec_gate(k: &mut Keep, g: &Goal, recs: &[Value], now: f64, gate: LimitGate) -> Decision {
        let res = resolve(Some(g), || Some(true), &json!({"configured": false}));
        decide_with(k, g, &res, recs, now, gate)
    }

    fn limit_rec(ts: &str, reset: i64) -> Value {
        json!({"type":"assistant","timestamp":ts,"error":"rate_limit","isApiErrorMessage":true,
            "quotaLimits":{"status":"rejected","resetsAt":reset,"rateLimitType":"five_hour"},
            "message":{"role":"assistant","content":[{"type":"text","text":"You've hit your session limit"}]}})
    }

    /// gs12 review finding 1, the live sequence of 2026-10-12: a limit at
    /// 17:13Z resetting 18:50Z; the keeper continued at 17:23 (answered by a
    /// 429 two seconds later) and again at 18:20, which spent its whole
    /// no-progress budget inside the limit.
    #[test]
    fn a_usage_limit_holds_the_keeper_and_its_end_rearms_it() {
        let goal = Goal { met: false, condition: "finish gs12".into(), ts: 0.0, cleared: None };
        let hit = t("2026-10-12T17:13:14Z");
        let reset = t("2026-10-12T18:50:00Z") as i64;
        let recs = vec![limit_rec("2026-10-12T17:13:14Z", reset)];
        assert_eq!(limit_gate(&recs, hit as i64 + 600, 0), LimitGate::Holding { reset_at: reset });
        let mut k = Keep::default();
        let held = dec_gate(&mut k, &goal, &recs, hit + 600.0, LimitGate::Holding { reset_at: reset });
        assert_eq!(held, Decision::Skip("usage limit not reset"));
        assert_eq!((k.no_progress, k.last_sent), (0, 0.0), "a hold spends nothing");
        // Over at the reset, or at an account switch after the limit; a
        // switch before it is the account that hit it.
        assert_eq!(limit_gate(&recs, reset + 61, 0), LimitGate::Over);
        assert_eq!(limit_gate(&recs, hit as i64 + 900, hit as i64 + 300), LimitGate::Over);
        assert_eq!(limit_gate(&recs, hit as i64 + 900, hit as i64 - 300), LimitGate::Holding { reset_at: reset });
        // A later turn ends the limit entirely.
        let mut after = recs.clone();
        after.push(user("2026-10-12T19:00:00Z", "continue"));
        assert_eq!(limit_gate(&after, reset + 600, 0), LimitGate::Clear);
        // An exhausted keeper (the pre-fix state) is re-armed by the reset.
        let mut spent = Keep { condition: "finish gs12".into(), last_sent: hit, no_progress: 2, exhausted_logged: true, ..Default::default() };
        let d = dec_gate(&mut spent, &goal, &recs, reset as f64 + 700.0, LimitGate::Over);
        assert!(matches!(d, Decision::Send(_)), "{d:?}");
        assert!(spent.rearmed_after_limit && !spent.exhausted_logged);
        // CONTROL: the same keeper with no limit in play stays exhausted.
        let mut spent2 = Keep { condition: "finish gs12".into(), last_sent: hit, no_progress: 2, exhausted_logged: true, ..Default::default() };
        assert_eq!(dec_gate(&mut spent2, &goal, &[], reset as f64 + 700.0, LimitGate::Clear), Decision::Exhausted);
    }

    #[test]
    fn a_continue_answered_by_a_429_is_not_counted_as_no_progress() {
        let goal = Goal { met: false, condition: "finish gs12".into(), ts: 0.0, cleared: None };
        let sent = t("2026-10-12T17:23:34Z");
        let answered = vec![user("2026-10-12T17:23:34Z", &format!("{MARK} keep going")), limit_rec("2026-10-12T17:23:36Z", 0)];
        assert!(limit_hit_since(&answered, sent - 1.0));
        let mut k = Keep { condition: "finish gs12".into(), last_sent: sent, no_progress: 1, ..Default::default() };
        let d = dec_gate(&mut k, &goal, &answered, sent + 700.0, LimitGate::Clear);
        assert!(matches!(d, Decision::Send(_)), "{d:?}");
        assert_eq!(k.no_progress, 1, "the 429 neither counts nor clears");
        // CONTROL: the same silence without a 429 does count.
        let silent = vec![user("2026-10-12T17:23:34Z", &format!("{MARK} keep going"))];
        let mut k2 = Keep { condition: "finish gs12".into(), last_sent: sent, no_progress: 1, ..Default::default() };
        assert_eq!(dec_gate(&mut k2, &goal, &silent, sent + 700.0, LimitGate::Clear), Decision::Exhausted);
    }

    fn sentinel(ts: &str, met: bool, cond: &str) -> Value {
        json!({"type":"attachment","timestamp":ts,"attachment":{"type":"goal_status","met":met,"sentinel":true,"condition":cond}})
    }

    /// The mxp-gs12 specimen, 2026-10-17 22:54:45.929Z: a sentinel `met: true`
    /// and the error informational in the same millisecond. That is a goal an
    /// error cleared, so it reads UNKNOWN (never met) and the keeper keeps
    /// going without the footer; a `/goal clear` reads cleared and is left
    /// alone; an evaluator's verdict (no sentinel) is met.
    #[test]
    fn an_error_clear_is_unknown_and_continued_and_a_command_clear_is_left_alone() {
        let cond = "continue: Every section 6 completion-proof row passes";
        let err = json!({"type":"system","subtype":"informational","timestamp":"2026-10-17T22:54:45.929Z",
            "content":"Goal cleared after an unrecoverable error (authentication failed): \"continue: Every\u{2026}\". Run /goal"});
        let no = json!({"configured": false});
        for recs in [
            vec![goal_rec("2026-10-17T21:43:04Z", false, cond), sentinel("2026-10-17T22:54:45.929Z", true, cond), err.clone()],
            vec![err.clone(), sentinel("2026-10-17T22:54:45.929Z", true, cond)],
        ] {
            let g = latest_goal(&recs).unwrap();
            assert!(!g.met, "a sentinel met is not the evaluator's verdict: {g:?}");
            assert!(g.cleared.as_ref().unwrap().by_error, "{g:?}");
            let r = resolve(Some(&g), || panic!("an error clear has no footer to read"), &no);
            assert_eq!((r.state, r.active), ("unknown", true), "{r:?}");
            assert!(r.why.contains("authentication failed"), "{r:?}");
            let v = goal_view(Some(g.clone()), || None, &no);
            // The /goal itself is gone (active false); the keeper still continues it.
            assert_eq!((v["met"].clone(), v["state"].clone(), v["active"].clone(), v["keeper_pursuing"].clone()),
                (json!(false), json!("unknown"), json!(false), json!(true)), "{v}");
            // The keeper continues it, quoting the goal without the `continue:` prefix.
            let mut k = Keep::default();
            match decide(&mut k, &g, &r, &[], 1e9) {
                Decision::Send(t) => {
                    assert!(t.contains("cleared by an error") && t.contains("\"Every section 6"), "{t}");
                }
                d => panic!("{d:?}"),
            }
            // Told ONCE per clear (2026-11-06: mixpeek-cicd-lag, idle on
            // purpose, was told 49 times and paid a model turn for each).
            let later = 1e9 + interval_s() * 5.0;
            assert!(matches!(decide(&mut k, &g, &r, &[], later), Decision::Skip(w) if w.contains("told once")),
                "the same clear is not told again");
            // A new clear of the goal is a new event, told again.
            let again = Goal { ts: g.ts + 3600.0, ..g.clone() };
            assert!(matches!(decide(&mut k, &again, &r, &[], later + interval_s() * 2.0), Decision::Send(_)), "a new clear is told");
        }
        // `/goal clear`: a sentinel met with no error nearby.
        let g = latest_goal(&[sentinel("2026-10-15T17:06:53Z", true, "execute the plan")]).unwrap();
        let r = resolve(Some(&g), || panic!("no footer"), &no);
        assert_eq!((r.state, r.active), ("cleared", false), "{r:?}");
        // An error informational for a different, older clear does not attach.
        let recs = vec![err.clone(), sentinel("2026-10-18T09:00:00Z", true, cond)];
        assert!(!latest_goal(&recs).unwrap().cleared.unwrap().by_error);
        // The evaluator's verdict.
        let real = json!({"type":"attachment","timestamp":"2026-10-15T17:00:00Z","attachment":{"type":"goal_status","met":true,
            "condition":"x","reason":"done","iterations":3,"durationMs":10}});
        let g = latest_goal(&[real]).unwrap();
        assert!(g.met && g.cleared.is_none());
        assert_eq!(resolve(Some(&g), || None, &no).state, "met");
    }

    /// The checker decides "met", and a checker that cannot run makes it
    /// unknown, never met.
    #[test]
    fn the_checker_outranks_the_evaluator_and_an_unreadable_checker_is_unknown() {
        let evaluator_met = Goal { met: true, condition: "rows pass".into(), ts: 1.0, cleared: None };
        let unmet_ck = json!({"configured": true, "measured": true, "met": false, "done": 44, "total": 56});
        let r = resolve(Some(&evaluator_met), || None, &unmet_ck);
        assert_eq!((r.state, r.active), ("unmet", true), "{r:?}");
        assert!(r.why.contains("44 of 56"), "{r:?}");
        let broken = json!({"configured": true, "measured": false, "why_unmeasured": "checker exited 2"});
        let r = resolve(Some(&evaluator_met), || None, &broken);
        assert_eq!(r.state, "unknown", "{r:?}");
        // An unmet goal whose checker says met: met, and the keeper stops.
        let unmet = Goal { met: false, ..evaluator_met.clone() };
        let met_ck = json!({"configured": true, "measured": true, "met": true, "done": 56, "total": 56});
        let r = resolve(Some(&unmet), || panic!("met by the checker needs no footer"), &met_ck);
        assert_eq!((r.state, r.active), ("met", false));
        assert_eq!(decide(&mut Keep::default(), &unmet, &r, &[], 1e9), Decision::Skip("goal met"));
        // No /goal at all: the checker alone drives the tile.
        assert_eq!(resolve(None, || None, &unmet_ck).state, "unmet");
        assert_eq!(resolve(None, || None, &json!({"configured": false})).state, "none");
        // An unreadable transcript is unknown, with why.
        let v = goal_view_unread("transcript unreadable: permission denied", &json!({"configured": false}));
        assert_eq!((v["state"].clone(), v["met"].clone()), (json!("unknown"), json!(false)), "{v}");
        assert!(v["state_why"].as_str().unwrap().contains("permission denied"));
    }

    #[test]
    fn the_cached_reader_sees_an_error_clear_appended_after_the_goal() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jsonl");
        let cond = "rows pass";
        std::fs::write(&p, format!("{}\n", goal_rec("2026-10-17T21:43:04Z", false, cond))).unwrap();
        assert!(cached_goal(&p).unwrap().unwrap().cleared.is_none());
        let mut body = std::fs::read_to_string(&p).unwrap();
        body.push_str(&format!("{}\n", sentinel("2026-10-17T22:54:45.929Z", true, cond)));
        body.push_str(&format!("{}\n", json!({"type":"system","subtype":"informational","timestamp":"2026-10-17T22:54:45.929Z",
            "content":"Goal cleared after an unrecoverable error (authentication failed)"})));
        std::fs::write(&p, &body).unwrap();
        let g = cached_goal(&p).unwrap().unwrap();
        assert!(g.cleared.unwrap().by_error && !g.met);
        // A fresh backward scan reaches the same answer.
        let mut f = std::fs::File::open(&p).unwrap();
        let s = last_goal_before(&mut f, body.len() as u64, 64);
        assert!(s.goal.unwrap().cleared.unwrap().by_error);
    }

    #[test]
    fn one_continuation_mechanism_suppresses_the_other() {
        note_wake("wake-test-w", 1000.0, "sched:SCHED-656");
        assert_eq!(last_wake("wake-test-w"), Some((1000.0, "sched:SCHED-656".to_string())));
    }
}
