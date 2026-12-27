//! Sees each stage of open work happen, and tells the worker when there is something for it to do
//! (docs/design/pipeline-placement.md, "Stages and events"; VISION.md A25).
//!
//! A worker's own word does not close a stage it did not judge (`amux_core::pipeline::Check::may_pass`), so
//! somebody has to look. This pass looks, for the stages whose turn has come:
//!
//! - **file**: it is there and holds the text asked for. Its hash is its version, and a passed one is read
//!   again, so a workbook that changes after the boss said yes opens that yes again.
//! - **command**: exits 0, run in the worker's folder with none of this server's settings or keys.
//! - **event**: something of that type happened since the stage's turn came (`session_events`).
//! - **time**: it has passed.
//! - **runner**, for work that is code: the worker's commit, the land gate's receipt, `land.log`, the builder's
//!   record. These are the records the parts themselves write; when a part sends its own event, that is
//!   dropped here for that stage.
//!
//! IT STARTS A TURN ONLY WHEN THERE IS SOMETHING TO DECIDE (ethos rule 9): when the stage the work is at is the
//! worker's to do and was not before. One message for each stage and try. A pass reads one table when nothing is
//! open. `AMUX_PIPELINE_WATCH_SECS=0` turns it off.

use super::registry::ids;
use super::{spawn_periodic, PeriodicTask};
use crate::api::pipeline_runs::{self as runs, event, Run};
use crate::api::{pipelines_data, session_verbs as sv, AppState};
use amux_core::pipeline::{self as pl, Check, Event, Kind, Role, Source, StageNow, State as St, Wait};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

const JOB: &str = ids::PIPELINE_WATCH;
const COMMAND_LIMIT: Duration = Duration::from_secs(120);
/// A command that said no is asked again after this, longer each time up to the second. Somebody may be watching for
/// it, so never longer than a minute; `POST .../check` asks at once.
const AGAIN_S: (i64, i64) = (15, 60);
/// Commands that said "not yet": when each was asked, and how long to leave it.
static ASKED: LazyLock<Mutex<HashMap<String, (i64, i64)>>> = LazyLock::new(Default::default);
const FILE_MAX: u64 = 200 * 1024 * 1024;

pub fn spawn(app: AppState) -> PeriodicTask {
    let every = crate::config::env_i64("AMUX_PIPELINE_WATCH_SECS", 10);
    spawn_periodic(JOB, every.max(2) as u64, move || {
        let app = app.clone();
        async move {
            if every > 0 {
                pass(&app, &crate::config::amux_home()).await;
            }
        }
    })
}

pub(crate) async fn pass(app: &AppState, home: &Path) {
    // First, so a stage that waits for an email sees it on this pass.
    super::email_ledger_events::tick(app, home).await;
    let read = app.store.read_async(|c| Ok(runs::open_runs(c)?)).await;
    let Ok(open) = read else { return };   // `refresh` says so
    runs::refresh(&app.store).await;
    for run in open {
        let run = advance(app, home, run).await;
        if run.kind == "auto" {
            // The land and the deploy tell the worker themselves (`amux land`, deploy_wake).
            runs::close_quiet(&app.store, &run, 3).await;
        } else {
            tell(app, &run).await;
        }
    }
}

/// Everything there is to see about one run now.
async fn advance(app: &AppState, home: &Path, mut run: Run) -> Run {
    // One look can close several stages in a row: a file that was there all along, then its check.
    for _ in 0..run.plan.stages.len() {
        let seen = look(app, home, &run).await;
        let mut moved = false;
        for e in seen {
            if let Ok((next, _)) = runs::take(&app.store, &run.id, e).await {
                moved = true;
                run = next;
            }
        }
        if !moved || run.closed.is_some() {
            break;
        }
    }
    run
}

/// Look at one run at once: something it waits for has just happened. Every second at most, whoever asks.
pub(crate) async fn check_now(app: &AppState, run: Run) -> Run {
    static LAST: LazyLock<Mutex<HashMap<String, i64>>> = LazyLock::new(Default::default);
    let t = runs::now();
    let fresh = LAST.lock().map(|mut l| { l.retain(|_, at| t - *at < 60); l.insert(run.id.clone(), t) != Some(t) }).unwrap_or(false);
    if !fresh {
        return run;
    }
    if let Ok(mut a) = ASKED.lock() {
        a.retain(|k, _| !k.starts_with(&run.id));
    }
    advance(app, &crate::config::amux_home(), run).await
}

fn folder(worker: &str) -> PathBuf {
    PathBuf::from(sv::parse_env(worker).get("CC_DIR").unwrap_or_default())
}

fn at_path(dir: &Path, p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None => dir.join(p),
    }
}

/// A file as its worker may see it. One inside a customer boundary has it opened as `take_copy` opens one, never through a
/// link, and what is read is what was opened, so a file swapped after the look says nothing.
fn opened(home: &Path, worker: &str, sealed: bool, p: &Path) -> Option<std::fs::File> {
    if sealed {
        return crate::api::customer_isolation::open_named(home, worker, &p.to_string_lossy()).ok();
    }
    // Asked first: opening a pipe nobody writes to would wait for ever.
    std::fs::metadata(p).ok().filter(|m| m.is_file())?;
    std::fs::File::open(p).ok()
}

/// A file's version: a hash of its bytes, read again only when its time or size changed.
fn version_of(p: &Path, f: &mut std::fs::File) -> Option<String> {
    type Seen = HashMap<PathBuf, (std::time::SystemTime, u64, String)>;
    static SEEN: LazyLock<Mutex<Seen>> = LazyLock::new(Default::default);
    let m = f.metadata().ok().filter(|m| m.is_file() && m.len() > 0 && m.len() <= FILE_MAX)?;
    let (t, n) = (m.modified().ok()?, m.len());
    if let Some((_, _, v)) = SEEN.lock().ok()?.get(p).filter(|(st, sn, _)| (*st, *sn) == (t, n)) {
        return Some(v.clone());
    }
    let v = hex::encode(Sha256::digest(all_of(f)?))[..16].to_string();
    SEEN.lock().ok()?.insert(p.to_path_buf(), (t, n, v.clone()));
    Some(v)
}

fn all_of(f: &mut std::fs::File) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut b = vec![];
    f.seek(SeekFrom::Start(0)).ok()?;
    f.take(FILE_MAX + 1).read_to_end(&mut b).ok()?;
    (b.len() as u64 <= FILE_MAX).then_some(b)
}

fn holds(f: &mut std::fs::File, text: &str) -> bool {
    text.is_empty() || all_of(f).is_some_and(|b| b.windows(text.len()).any(|w| w == text.as_bytes()))
}

/// What there is to say about this run now.
async fn look(app: &AppState, home: &Path, run: &Run) -> Vec<Event> {
    let (now, t, dir) = (run.standing(), runs::now(), folder(&run.worker));
    let amux = |stage: &str, kind| event(stage, kind, Source::Amux, "amux");
    let mut out = vec![];
    let mut code: Option<Vec<Event>> = None;
    // A worker inside a customer boundary learns nothing here of a file it cannot see from there.
    let sealed = crate::api::customer_isolation::sealed(home, &run.worker);
    let open = |p: &Path| opened(home, &run.worker, sealed, p);
    for (stage, s) in run.plan.stages.iter().zip(&now.stages) {
        if s.state == St::Todo || s.state == St::Skipped {
            continue;
        }
        if s.state == St::Passed {
            if let Check::File { path, .. } = &stage.check {
                let p = at_path(&dir, path);
                if let Some(v) = open(&p).and_then(|mut f| version_of(&p, &mut f)).filter(|v| Some(v) != s.version.as_ref()) {
                    out.push(Event { version: Some(v), say: "the file changed".into(), ..amux(&stage.id, Kind::Changed) });
                }
            }
            continue;
        }
        let ready = s.ready_at.unwrap_or(run.began);
        match &stage.check {
            Check::File { path, has } => {
                let p = at_path(&dir, path);
                if let Some(v) = open(&p).and_then(|mut f| version_of(&p, &mut f).filter(|_| holds(&mut f, has.as_deref().unwrap_or("")))) {
                    out.push(Event { version: Some(v), ..amux(&stage.id, Kind::Passed) });
                }
            }
            Check::Rollout { .. } => {
                let (id, w, stage, s) = (run.id.clone(), run.worker.clone(), stage.clone(), s.clone());
                let on = super::pipeline_rollout::enabled();
                out.extend(tokio::task::spawn_blocking(move || super::pipeline_rollout::look(crate::api::analytics::shared(), &id, &w, &stage, &s, on)).await.ok().flatten());
            }
            Check::Time { secs } if t - ready >= *secs => out.push(Event { at: ready + secs, ..amux(&stage.id, Kind::Passed) }),
            // It names a place, so it runs in a sandbox and its receipt is the answer. A failed one waits for its worker.
            Check::Command { run: cmd } if super::pipeline_box::is_box(stage) => {
                if s.state != St::Failed {
                    let (h, r, w, stage, s, cmd, d) = (home.to_path_buf(), run.id.clone(), run.worker.clone(), stage.clone(), s.clone(), cmd.clone(), dir.clone());
                    out.extend(tokio::task::spawn_blocking(move || super::pipeline_box::look(&h, &r, &w, &stage, &s, &cmd, &d)).await.ok().flatten());
                }
            }
            Check::Command { run: cmd } => {
                // Asked at once when anything before it was made again: the pause is for asking the same thing twice.
                let made: Vec<&str> = now.stages.iter().filter_map(|x| x.version.as_deref()).collect();
                if let Some(e) = command(&format!("{}/{}", run.id, made.join(",")), &run.worker, &stage.id, s, cmd, &dir, t).await {
                    out.push(e);
                }
            }
            Check::Event { event: kind, fields } => {
                if let Some((id, at, say)) = happened(app, &run.worker, kind, fields, ready).await {
                    out.push(Event { id: format!("ledger:{id}"), at, say, ..amux(&stage.id, Kind::Passed) });
                }
            }
            Check::Runner if matches!(run.kind.as_str(), "code" | "site" | "auto") => {
                if code.is_none() {
                    let (h, w, b) = (home.to_path_buf(), run.worker.clone(), run.began);
                    // Where the commit was made, while that checkout is still there.
                    let d = if Path::new(&run.dir).is_dir() { PathBuf::from(&run.dir) } else { dir.clone() };
                    code = Some(tokio::task::spawn_blocking(move || code_facts(&h, &w, &d, b)).await.unwrap_or_default());
                }
                let role = role_key(stage.role);
                out.extend(code.iter().flatten().filter(|e| e.stage == role && worth(s, e)).cloned().map(|mut e| { e.stage = stage.id.clone(); e }));
            }
            _ => {}
        }
    }
    out
}

/// Only what is news: an answer newer than the one the stage has, or a wait or start it does not show.
fn worth(s: &StageNow, e: &Event) -> bool {
    match e.kind {
        Kind::Passed | Kind::Failed => s.ended_at.is_none_or(|t| e.at > t),
        Kind::Waiting => s.state != St::Failed && s.wait != e.wait,
        _ => s.state == St::Ready,
    }
}

async fn command(run: &str, worker: &str, stage: &str, s: &StageNow, cmd: &str, dir: &Path, t: i64) -> Option<Event> {
    let key = format!("{run}/{stage}/{}", s.attempt);
    let (last, gap) = ASKED.lock().ok()?.get(&key).copied().unwrap_or((0, 0));
    if t - last < gap {
        return None;
    }
    // This server runs it, so a worker inside a customer boundary would leave it by asking: it runs inside too, or not at all.
    let inside = match crate::api::customer_isolation::server_command(worker, cmd, None) {
        Ok(i) => i,
        Err(why) => {
            let (say, wait) = (format!("its check may not run: {why}"), Some(Wait::Person { who: "the owner".into() }));
            return (s.say != say).then(|| Event { say, wait, ..event(stage, Kind::Waiting, Source::Amux, "amux") });
        }
    };
    let mut c = tokio::process::Command::new("bash");
    // None of this server's environment: its keys and settings are not the work's.
    c.arg("-c").arg(inside).env_clear().env("HOME", std::env::var("HOME").unwrap_or_default()).env("AMUX_SESSION", worker)
        .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
        .stdin(std::process::Stdio::null()).kill_on_drop(true);
    if dir.is_dir() {
        c.current_dir(dir);
    }
    let got = tokio::time::timeout(COMMAND_LIMIT, c.output()).await;
    let next = (gap * 2).clamp(AGAIN_S.0, AGAIN_S.1);
    if let Ok(mut a) = ASKED.lock() {
        a.retain(|_, (at, _)| t - *at < 86_400);
        a.insert(key, (t, next));
    }
    let (ok, say) = match got {
        Err(_) => (false, format!("its check did not finish in {} s", COMMAND_LIMIT.as_secs())),
        Ok(Err(e)) => (false, format!("its check could not start: {e}")),
        Ok(Ok(o)) => {
            let all = [o.stdout.as_slice(), o.stderr.as_slice()].concat();
            let line = String::from_utf8_lossy(&all).lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(300).collect::<String>();
            (o.status.success(), if line.is_empty() && !o.status.success() { format!("its check ended with {}", o.status.code().unwrap_or(-1)) } else { line })
        }
    };
    if ok {
        return Some(Event { say, ..event(stage, Kind::Passed, Source::Amux, "amux") });
    }
    // Not yet: the worker sees what is missing. Said again only when that changes.
    let wait = Some(Wait::Worker { who: worker.into() });
    (s.say != say || s.wait != wait).then(|| Event { say, wait, ..event(stage, Kind::Waiting, Source::Amux, "amux") })
}

/// The first event of this type since the stage's turn came whose fields match.
async fn happened(app: &AppState, worker: &str, kind: &str, fields: &BTreeMap<String, String>, since: i64) -> Option<(i64, i64, String)> {
    let (kind, fields, worker) = (kind.to_string(), fields.clone(), worker.to_string());
    app.store.read_async(move |c| {
        let mut st = c.prepare_cached("SELECT id, ts, session, data FROM session_events WHERE type=?1 AND ts>=?2 ORDER BY id LIMIT 500")?;
        let rows = st.query_map(rusqlite::params![kind, since as f64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?)))?;
        for (id, ts, session, data) in rows.flatten() {
            let data: Value = data.and_then(|d| serde_json::from_str(&d).ok()).unwrap_or(Value::Null);
            if matches(&data, &session, &worker, &fields) {
                return Ok(Some((id, ts as i64, format!("{kind} at {}", chrono::DateTime::from_timestamp(ts as i64, 0).map(|d| d.format("%H:%M").to_string()).unwrap_or_default()))));
            }
        }
        Ok(None)
    }).await.ok().flatten()
}

/// Every field named must be there and hold the words given, whatever their case. `worker` asks whose event it is.
pub(crate) fn matches(data: &Value, session: &str, worker: &str, fields: &BTreeMap<String, String>) -> bool {
    fields.iter().all(|(k, want)| {
        if k == "worker" {
            return session == if want == "me" { worker } else { want };
        }
        let have = match &data[k.as_str()] {
            Value::Null => return false,
            Value::String(s) => s.to_lowercase(),
            other => other.to_string().to_lowercase(),
        };
        have.contains(&want.to_lowercase())
    })
}

fn role_key(r: Role) -> &'static str {
    match r {
        Role::Make => "make",
        Role::Check => "check",
        Role::Review => "review",
        Role::Land => "land",
        Role::Deploy => "deploy",
        _ => "",
    }
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let o = std::process::Command::new("git").arg("-C").arg(dir).args(args).stdin(std::process::Stdio::null()).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// The worker's folder when it is a checkout, else the checkouts directly inside it.
fn checkouts(dir: &Path) -> Vec<PathBuf> {
    if dir.join(".git").exists() {
        return vec![dir.to_path_buf()];
    }
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.join(".git").exists()).take(8).collect();
    v.sort();
    v
}

/// What the records of a code change say, each under the role of the stage it is about. Blocking.
pub(crate) fn code_facts(home: &Path, worker: &str, dir: &Path, began: i64) -> Vec<Event> {
    let say = |role: &str, kind, id: String, at, words: String| Event { id, at, say: words, ..event(role, kind, Source::Amux, "amux") };
    let mut out = vec![];
    let trailer = format!("--grep=^Amux-Session: {worker}$");
    let since = format!("--since=@{}", began - 1);
    let log = |d: &Path, range: &[&str]| -> Vec<(String, i64)> {
        let args = [&["log", "--format=%H %ct", "-n", "50", trailer.as_str(), since.as_str()], range].concat();
        git(d, &args).unwrap_or_default().lines().filter_map(|l| { let (h, t) = l.split_once(' ')?; Some((h.to_string(), t.parse().ok()?)) }).filter(|(_, t)| *t >= began).collect()
    };
    let dirs = checkouts(dir);
    let mine: Vec<(String, i64)> = dirs.iter().flat_map(|d| log(d, &["HEAD", "origin/main"])).collect();
    let Some((first, at)) = mine.iter().min_by_key(|(_, t)| *t) else { return out };
    out.push(say("make", Kind::Passed, format!("commit:{first}"), *at, format!("commit {}", &first[..first.len().min(9)])));

    // The land gate's own answer. The newest is the one that counts.
    let receipt = pipelines_data::read_receipts(home, 14).unwrap_or_default().into_iter().filter(|r| r.worker == worker && r.at >= *at).max_by_key(|r| r.at);
    if let Some(r) = &receipt {
        let blocked: Vec<&str> = r.blocked_by.iter().map(String::as_str).filter(|b| *b != "review").collect();
        let checks = if blocked.is_empty() { (Kind::Passed, String::new()) } else { (Kind::Failed, format!("stopped by {}", if r.failing.is_empty() { blocked.join(" and ") } else { r.failing.join("; ") })) };
        out.push(say("check", checks.0, format!("receipt:{}:{}:check", r.id, r.at), r.at, checks.1));
        if let Some(ok) = r.review {
            let words = if ok { String::new() } else { format!("{} findings to answer", r.review_findings) };
            out.push(say("review", if ok { Kind::Passed } else { Kind::Failed }, format!("receipt:{}:{}:review", r.id, r.at), r.at, words));
        }
    }
    // On main: git says that it is there; the land log says when, where it has a line for it.
    let landed: Vec<(PathBuf, String, i64)> = dirs.iter().flat_map(|d| log(d, &["origin/main"]).into_iter().map(|(h, t)| (d.clone(), h, t))).collect();
    if let Some((d, sha, ct)) = landed.iter().max_by_key(|(_, _, t)| *t) {
        let when = std::fs::read_to_string(home.join("logs/land.log")).ok().and_then(|t| t.lines().rev().take(4000)
            .find(|l| l.contains(&format!(" {worker} ")) && l.contains("outcome=landed") && l.contains(&format!("sha={}", &sha[..9])))
            .and_then(|l| chrono::DateTime::parse_from_rfc3339(l.split(' ').next()?).ok()).map(|x| x.timestamp()));
        let at = when.unwrap_or(*ct);
        // A land that this worker's receipt does not show (another holder's batch) was still checked to get there.
        if receipt.as_ref().is_none_or(|r| !r.pass) {
            out.retain(|e| !(matches!(e.stage.as_str(), "check" | "review") && e.kind == Kind::Failed));
            for role in ["check", "review"] {
                if !out.iter().any(|e| e.stage == role) {
                    out.push(say(role, Kind::Passed, format!("landed:{sha}:{role}"), at, "it is on main, which it reaches only when this passed".into()));
                }
            }
        }
        out.push(say("land", Kind::Passed, format!("landed:{sha}"), at, format!("on main as {}", &sha[..9])));
        let live = pipelines_data::read_deploys(home).unwrap_or_default().into_iter().filter(|x| x.at >= *ct)
            .find(|x| git(d, &["merge-base", "--is-ancestor", sha, &x.sha]).is_some());
        if let Some(x) = live {
            out.push(say("deploy", Kind::Passed, format!("live:{sha}"), x.at.max(at), format!("running {}", &x.sha[..x.sha.len().min(9)])));
        }
    } else if crate::api::work::landing_count(home, worker) > 0 {
        let step = crate::api::work::landing_step(home, worker);
        match step["step"].as_str() {
            Some("checking") => out.push(say("check", Kind::Started, format!("checking:{first}"), runs::now(), String::new())),
            Some("in_line") => {
                let place = step["place"].as_u64().unwrap_or(1) as u32;
                out.push(Event { wait: Some(Wait::Line { line: "merge".into(), place }), ..say("land", Kind::Waiting, format!("line:{first}:{place}"), runs::now(), String::new()) });
            }
            Some("merging") => out.push(say("land", Kind::Started, format!("merging:{first}"), runs::now(), String::new())),
            _ => {}
        }
    }
    out
}

/// One message when a stage becomes the worker's to do. Everything else it can read when it likes.
async fn tell(app: &AppState, run: &Run) {
    let s = run.standing();
    let over = run.closed.is_some() && s.done;
    if !over && !(run.closed.is_none() && pl::needs_worker(&run.plan, &s)) {
        return;
    }
    // Where the work began, the worker is already at it.
    let heard: Vec<&Event> = run.events.iter().filter(|e| e.by != Source::Worker && e.kind != Kind::Progress).collect();
    let Some(last) = heard.last() else { return };
    let (stage, state, attempt, words) = match s.at {
        Some(i) => (run.plan.stages[i].name.clone(), s.stages[i].state, s.stages[i].attempt, s.stages[i].say.clone()),
        None => ("the end".into(), St::Passed, 1, String::new()),
    };
    let idem = format!("pipeline-tell:{}:{}:{attempt}:{state:?}:{}", run.id, s.at.unwrap_or(999), hex::encode(&Sha256::digest(words.as_bytes())[..4]));
    let (key, w) = (idem.clone(), run.worker.clone());
    let known = app.store.read_async(move |c| Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM session_events WHERE idem=?1)", [&key], |r| r.get::<_, bool>(0))?)).await;
    if !matches!(known, Ok(false)) {
        return;
    }
    let text = if over {
        format!("Your work \"{}\" passed its last stage. Nothing is left to do for it.", run.plan.title)
    } else {
        format!("Your work \"{}\" is at stage {} of {}, {stage}: {}. `amux plan` shows all of it.", run.plan.title, s.at.map_or(0, |i| i + 1), run.plan.stages.len(),
            if state == St::Failed { format!("it failed, {words}") } else if words.is_empty() { "yours to do now".into() } else { words.clone() })
    };
    // A Home terminal is isolated; this is the end of its owner's own request, as in deploy_wake.
    let guard = if crate::api::work::is_work(&w) { format!("auto-resume:pipeline:{}", &idem[idem.len() - 8..]) } else { "pipeline".to_string() };
    let sent = sv::steer_enqueue(app, &w, &text, &guard, "").await;
    tracing::info!(session = %w, run = %run.id, stage, after = %last.stage, sent = sent.is_ok(), why = sent.as_ref().err().copied().unwrap_or(""), measured = true, n_considered = 1,
        verdict = "pipeline_worker_told", "a stage became the worker's to do");
    // Written either way: a refusal (paused, isolated) is not retried every ten seconds.
    sv::emit_event_store(&app.store, &w, "pipeline.told", Some(serde_json::json!({"run": run.id, "stage": stage, "sent": sent.is_ok()})), Some(idem), "amux").await;
}
