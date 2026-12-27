//! A stage's command in a sandbox (docs/design/pipeline-placement.md, "A sandbox, whoever runs it"; VISION.md A6, A10).
//!
//! A stage that names a `place` runs its command there through `amux box job`, and never on this server. Which provider
//! is behind the place, what it costs and the day's limit are Amux Box's to know: this file only asks. The answer is the
//! box's own receipt, found by a name made of the run, the stage and the attempt, so a restart of amux loses nothing and
//! there is one record of what ran.

use crate::api::pipeline_runs::{self as runs, event};
use amux_core::pipeline::{Event, Kind, Source, Stage, StageNow, State as St, Wait};
use serde_json::Value;
use std::path::Path;

/// This many machines that never answered, and the stage fails: each one costs money.
const NO_ANSWER_MAX: u32 = 3;
/// How long a box may take to write its first record before it counts as refused.
const RECORD_S: i64 = 45;
/// A place that says "run it on this server", as a stage with no place does.
pub(crate) fn is_box(stage: &Stage) -> bool {
    stage.place.as_deref().is_some_and(|p| !p.is_empty() && p != "local")
}

fn name(run: &str, stage: &str, attempt: u32) -> String {
    format!("{run}.{stage}.{attempt}")
}

/// The end of a file that only grows.
fn tail(p: &Path, max: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let read = || -> std::io::Result<Vec<u8>> {
        let mut f = std::fs::File::open(p)?;
        let n = f.metadata()?.len();
        f.seek(SeekFrom::Start(n.saturating_sub(max)))?;
        let mut b = vec![];
        f.take(max).read_to_end(&mut b)?;
        Ok(b)
    };
    String::from_utf8_lossy(&read().unwrap_or_default()).into_owned()
}

fn last_line(s: &str) -> String {
    s.lines().rev().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('{')).unwrap_or("").chars().take(300).collect()
}

/// The box that ran, or runs, this attempt: its receipt when it ended, else its record.
fn found(boxes: &Path, key: &str) -> Option<(bool, Value)> {
    let is = |v: &Value| v["job"]["stage"].as_str() == Some(key);
    let ended = tail(&boxes.join("receipts.jsonl"), 1 << 20).lines().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(is);
    if let Some(r) = ended {
        return Some((true, r));
    }
    let live = std::fs::read_dir(boxes).ok()?.flatten().filter(|f| f.file_name().to_string_lossy().starts_with("box-job-"))
        .filter_map(|f| serde_json::from_slice::<Value>(&std::fs::read(f.path()).ok()?).ok()).find(|v| is(v) && v["state"] != "ended")?;
    Some((false, live))
}

/// What a stage in a sandbox has to say now. Starts it when nothing has.
pub(crate) fn look(home: &Path, run: &str, worker: &str, stage: &Stage, s: &StageNow, cmd: &str, dir: &Path) -> Option<Event> {
    let t = runs::now();
    let boxes = std::env::var("AMUX_BOX_DIR").ok().filter(|d| !d.is_empty()).map_or_else(|| home.join("boxes"), Into::into);
    let key = name(run, &stage.id, s.attempt);
    let place = stage.place.clone().unwrap_or_default();
    let say = |kind, say: String, place: Option<String>| Event { say, place, ..event(&stage.id, kind, Source::Amux, "amux box") };
    let started = boxes.join("job-logs").join(format!("{key}.start"));
    if let Some((ended, v)) = found(&boxes, &key) {
        let at = v["job"]["place"].as_str().map(String::from).or(Some(place));
        if !ended {
            // Heard again now and then, so a machine that died is seen to be quiet.
            let quiet = s.seen_at.is_none_or(|x| t - x >= amux_core::pipeline::BEAT_S);
            let up = v["expires"].as_i64().is_some_and(|e| e > t);
            return (up && (s.state != St::Running || quiet)).then(|| say(if s.state == St::Running { Kind::Progress } else { Kind::Started }, String::new(), at));
        }
        let cost = format!("{} s on {}, {} USD", v["job"]["run_s"].as_f64().unwrap_or(0.0).round(), at.as_deref().unwrap_or("?"),
                           v["usd"].as_f64().map_or("an unknown amount of".into(), |u| format!("{u:.2}")));
        let id = format!("box:{}", v["id"].as_str().unwrap_or_default());
        let why = v["job"]["why"].as_str().unwrap_or_default();
        let e = match v["job"]["answer"].as_str() {
            Some("pass") => say(Kind::Passed, cost, at),
            Some("fail") => {
                let said = last_line(&tail(&boxes.join("job-logs").join(format!("{}.log", v["id"].as_str().unwrap_or_default())), 8192));
                say(Kind::Failed, format!("{} ({why}; {cost})", if said.is_empty() { "it failed" } else { &said }), at)
            }
            _ if s.attempt >= NO_ANSWER_MAX => say(Kind::Failed, format!("{NO_ANSWER_MAX} machines gave no answer: {why}"), at),
            _ => say(Kind::Unmeasured, format!("the machine gave no answer: {why}"), at),
        };
        return Some(Event { id, ..e });
    }
    let worker_waits = |why: String| {
        let wait = Some(Wait::Worker { who: worker.into() });
        (s.say != why || s.wait != wait).then(|| Event { wait, ..say(Kind::Waiting, why, None) })
    };
    let asked = std::fs::metadata(&started).ok().and_then(|m| m.modified().ok()).and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64);
    if let Some(at) = asked.filter(|a| t - a < 10 * RECORD_S) {
        // Asked for, and no record of a box: it is being made, or it was refused and said why.
        return if t - at < RECORD_S { None } else { worker_waits(format!("no box was started: {}", last_line(&tail(&started, 8192)))) };
    }
    if crate::api::customer_isolation::sealed(home, worker) {
        return worker_waits("this worker's work stays inside its own boundary, so this stage cannot name a place".into());
    }
    let Some(image) = stage.image.as_deref().filter(|i| !i.is_empty()) else {
        return worker_waits(format!("name an image for this stage to run on {place}: amux box image ls"));
    };
    match start(home, &started, worker, &key, &place, image, stage.size.as_deref().unwrap_or("m"), cmd, dir) {
        Ok(()) => {
            tracing::info!(run, stage = %stage.id, attempt = s.attempt, place, image, measured = true, n_considered = 1, verdict = "pipeline_box_asked", "a stage was sent to a sandbox");
            None
        }
        Err(e) => worker_waits(format!("no box was started: {e}")),
    }
}

#[allow(clippy::too_many_arguments)]
fn start(home: &Path, said: &Path, worker: &str, key: &str, place: &str, image: &str, size: &str, cmd: &str, dir: &Path) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    std::fs::create_dir_all(said.parent().unwrap_or(home))?;
    let log = std::fs::File::create(said)?;
    let own = home.join("bin").join("amux");
    let mut c = std::process::Command::new(if own.is_file() { own.as_os_str() } else { "amux".as_ref() });
    c.args(["box", "job", "--place", place, "--image", image, "--size", size, "--stage", key]);
    if dir.join(".git").exists() {
        c.arg("--dir").arg(dir).args(["--ref", "HEAD"]);
    }
    c.arg("--").arg(cmd);
    // Asked as the worker, whose place, limit and name on the bill it is. None of this server's own settings.
    c.env_clear().env("AMUX_SESSION", worker).env("AMUX_HOME", home);
    for k in ["HOME", "PATH", "USER", "LANG", "TMPDIR"] {
        if let Ok(v) = std::env::var(k) {
            c.env(k, v);
        }
    }
    // Its own group: a restart of amux does not end a box that somebody pays for.
    let mut child = c.stdin(std::process::Stdio::null()).stdout(log.try_clone()?).stderr(log).process_group(0).spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn stage(place: Option<&str>, image: Option<&str>) -> Stage {
        serde_json::from_value(serde_json::json!({"id": "tests", "name": "Tests", "check": {"by": "command", "run": "make test"}, "place": place, "image": image})).unwrap()
    }

    /// A home whose `amux` writes what it was asked.
    fn home() -> tempfile::TempDir {
        let h = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(h.path().join("bin")).unwrap();
        std::fs::create_dir_all(h.path().join("boxes")).unwrap();
        let a = h.path().join("bin/amux");
        std::fs::write(&a, "#!/bin/sh\necho \"$AMUX_SESSION|$*\" >> \"$AMUX_HOME/asked\"\necho over the limit\n").unwrap();
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o755)).unwrap();
        h
    }

    fn at(h: &tempfile::TempDir, st: &Stage, s: &StageNow) -> Option<Event> {
        look(h.path(), "run-1", "books", st, s, "make test", h.path())
    }

    fn receipt(h: &tempfile::TempDir, attempt: u32, answer: &str, why: &str) {
        let r = serde_json::json!({"id": format!("box-job-{attempt}"), "usd": 0.123, "job": {"stage": name("run-1", "tests", attempt), "place": "rack", "answer": answer, "why": why, "run_s": 61.2}});
        std::fs::write(h.path().join("boxes/receipts.jsonl"), format!("not json\n{r}\n")).unwrap();
    }

    #[test]
    fn a_stage_that_names_no_place_runs_where_it_always_did() {
        assert!(!is_box(&stage(None, None)) && !is_box(&stage(Some("local"), None)) && is_box(&stage(Some("auto"), None)));
    }

    #[test]
    fn it_is_asked_for_once_and_its_receipt_is_the_answer() {
        let (h, st) = (home(), stage(Some("auto"), Some("img")));
        let s = StageNow { id: "tests".into(), attempt: 1, state: St::Ready, ..Default::default() };
        assert!(at(&h, &st, &s).is_none() && at(&h, &st, &s).is_none());
        let asked = h.path().join("asked");
        for _ in 0..100 {
            if asked.is_file() { break; }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let text = std::fs::read_to_string(&asked).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.starts_with("books|box job --place auto --image img --size m --stage run-1.tests.1 -- make test"), "{text}");
        receipt(&h, 1, "pass", "");
        let e = at(&h, &st, &s).unwrap();
        assert_eq!((e.kind, e.place.as_deref(), e.say.as_str(), e.id.as_str()), (Kind::Passed, Some("rack"), "61 s on rack, 0.12 USD", "box:box-job-1"));
    }

    #[test]
    fn a_failure_says_what_the_step_said_and_no_answer_is_tried_again_three_times() {
        let (h, st) = (home(), stage(Some("rack"), Some("img")));
        let mut s = StageNow { id: "tests".into(), attempt: 1, state: St::Running, ..Default::default() };
        std::fs::create_dir_all(h.path().join("boxes/job-logs")).unwrap();
        std::fs::write(h.path().join("boxes/job-logs/box-job-1.log"), "building\n2 tests failed\n\n").unwrap();
        receipt(&h, 1, "fail", "exit 1");
        let e = at(&h, &st, &s).unwrap();
        assert!(e.kind == Kind::Failed && e.say.starts_with("2 tests failed (exit 1"), "{e:?}");
        receipt(&h, 1, "unmeasured", "it died");
        assert_eq!(at(&h, &st, &s).unwrap().kind, Kind::Unmeasured);
        s.attempt = 3;
        receipt(&h, 3, "unmeasured", "it died");
        assert_eq!(at(&h, &st, &s).unwrap().kind, Kind::Failed);
    }

    #[test]
    fn a_running_box_is_heard_and_a_refused_one_says_why() {
        let (h, st) = (home(), stage(Some("rack"), Some("img")));
        let mut s = StageNow { id: "tests".into(), attempt: 1, state: St::Ready, ..Default::default() };
        let live = h.path().join("boxes/box-job-9.json");
        std::fs::write(&live, serde_json::json!({"state": "running", "expires": runs::now() + 99, "job": {"stage": "run-1.tests.1", "place": "rack"}}).to_string()).unwrap();
        assert_eq!(at(&h, &st, &s).unwrap().kind, Kind::Started);
        (s.state, s.seen_at) = (St::Running, Some(runs::now()));
        assert!(at(&h, &st, &s).is_none(), "nothing new to say");
        s.seen_at = Some(runs::now() - 60);
        assert_eq!(at(&h, &st, &s).unwrap().kind, Kind::Progress);
        std::fs::remove_file(&live).unwrap();
        let f = h.path().join("boxes/job-logs/run-1.tests.1.start");
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "over the day's limit\n").unwrap();
        std::fs::File::options().append(true).open(&f).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60)).unwrap();
        let e = at(&h, &st, &s).unwrap();
        assert!(e.kind == Kind::Waiting && e.say.contains("over the day's limit"), "{e:?}");
        let e = at(&h, &stage(Some("rack"), None), &StageNow { attempt: 2, ..s }).unwrap();
        assert!(e.say.contains("name an image"), "{e:?}");
    }
}
