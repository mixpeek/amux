//! A rollout stage: a flag shown to a share of people, watched, and put back when it breaks for them
//! (docs/design/pipeline-placement.md, "The whole release"; `amux_core::pipeline::Check::Rollout`).
//!
//! The numbers come from Analytics, split by the version each person was on (`sites::by_version`). While it runs:
//!
//! - more page errors than the old version, by more than the stage allows and for at least three people: the flag
//!   goes back to nobody and the stage fails. Read on every pass, so it is undone within a pass of the reading.
//! - the time is up and enough people saw it: it passes.
//! - the time is up and too few did, or the page sends no errors to count: it is handed to the worker with the
//!   numbers. Too little to say is never a pass.
//!
//! A failed stage, whoever failed it, has its flag at nobody. OFF unless `AMUX_PIPELINE_ROLLOUT=1`: it lets a
//! worker's plan show something to visitors, which waits for a security review (VISION.md A22).

use crate::api::analytics::{self, sites};
use crate::api::pipeline_runs::{event, now};
use amux_core::pipeline::{Check, Event, Kind, Source, Stage, StageNow, State, Wait};
use serde_json::Value;

/// Fewer people than this meeting an error is one person's browser, not a bad release.
const BROKEN_PEOPLE: i64 = 3;

pub(crate) fn enabled() -> bool {
    crate::config::env_i64("AMUX_PIPELINE_ROLLOUT", 0) == 1
}

/// What the numbers say about the share shown the new version.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Numbers {
    pub new_people: i64,
    pub old_people: i64,
    /// None: this project has never sent a page error, so none is not good news.
    pub new_broken: Option<i64>,
    pub old_broken: Option<i64>,
}

pub(crate) fn numbers(v: &Value) -> Numbers {
    let (mut n, mut errors) = (Numbers { new_people: 0, old_people: 0, new_broken: None, old_broken: None }, false);
    for (version, x) in v["versions"].as_object().into_iter().flatten() {
        let (people, broken) = (x["people"].as_i64().unwrap_or(0), x["people_with_errors"].as_i64());
        errors |= broken.is_some();
        // A flag that is off for someone reads false, which SQLite gives as 0.
        let old = matches!(version.as_str(), "0" | "false" | "control");
        let (p, b) = if old { (&mut n.old_people, &mut n.old_broken) } else { (&mut n.new_people, &mut n.new_broken) };
        *p += people;
        if let Some(k) = broken {
            *b = Some(b.unwrap_or(0) + k);
        }
    }
    if errors {
        n.new_broken.get_or_insert(0);
        n.old_broken.get_or_insert(0);
    }
    n
}

/// Whether the new version breaks for people the old one does not break for.
pub(crate) fn broken(n: &Numbers, errors_max: u8) -> bool {
    let (Some(new), Some(old)) = (n.new_broken, n.old_broken) else { return false };
    let share = |b: i64, p: i64| if p > 0 { b as f64 * 100.0 / p as f64 } else { 0.0 };
    new >= BROKEN_PEOPLE && share(new, n.new_people) - share(old, n.old_people) > errors_max as f64
}

fn words(n: &Numbers) -> String {
    let errors = |b: Option<i64>| b.map_or("page errors not measured".to_string(), |k| format!("{k} met a page error"));
    format!("{} people saw it, {}; {} on the old one, {}", n.new_people, errors(n.new_broken), n.old_people, errors(n.old_broken))
}

/// What there is to say about a rollout stage whose turn has come. Blocking: reads and writes the Analytics file.
pub(crate) fn look(db: &analytics::Db, run: &str, worker: &str, stage: &Stage, s: &StageNow, on: bool) -> Option<Event> {
    let Check::Rollout { project, flag, percent, hold_s, people, errors_max } = &stage.check else { return None };
    let say = |kind, words: String| Event { say: words, ..event(&stage.id, kind, Source::Amux, "amux") };
    let news = |e: Event| (s.say != e.say || s.wait != e.wait || s.state == State::Ready).then_some(e);
    let share = |to: u8| db.write(|c| analytics::share_flag(c, project, flag, to, run)).unwrap_or_else(|e| Err(format!("Analytics could not be written: {e}")));
    if !on {
        return news(Event { wait: Some(Wait::Person { who: "the owner".into() }), ..say(Kind::Waiting, "rollouts are switched off on this server (AMUX_PIPELINE_ROLLOUT)".into()) });
    }
    match s.state {
        State::Failed => {
            if let Err(why) = share(0) {
                tracing::warn!(run, stage = %stage.id, why, measured = true, n_considered = 1, verdict = "pipeline_rollout_not_undone", "a failed rollout's flag could not be turned off");
            }
            None
        }
        State::Ready => Some(match share(*percent) {
            Ok(_) => say(Kind::Started, format!("shown to {percent}%")),
            Err(why) => say(Kind::Failed, why),
        }),
        State::Running | State::Waiting => {
            let began = s.started_at.or(s.ready_at)?;
            // Asked again each pass: a person who changed the flag meanwhile has taken it over.
            let id = match share(*percent) { Ok(p) => p, Err(why) => return Some(say(Kind::Failed, why)) };
            let read = db.read().and_then(|c| sites::by_version(&c, &id, flag, began * 1000, now() * 1000));
            let n = match read {
                Ok(v) => numbers(&v),
                Err(e) => { tracing::warn!(run, error = %e, measured = false, n_considered = 0, verdict = "pipeline_rollout_unmeasured", "a rollout's numbers could not be read"); return None; }
            };
            if broken(&n, *errors_max) {
                let undone = share(0).is_ok();
                tracing::warn!(run, flag, new = n.new_people, broken = ?n.new_broken, undone, measured = true, n_considered = n.new_people + n.old_people, verdict = "pipeline_rolled_back", "a release broke for the people shown it and was put back");
                return Some(say(Kind::Failed, format!("put back: {}", words(&n))));
            }
            if now() - began < *hold_s {
                return None;
            }
            if n.new_people >= *people as i64 && n.new_broken.is_some() {
                return Some(say(Kind::Passed, words(&n)));
            }
            let short = if n.new_broken.is_none() { "this page sends no errors, so nothing says it works".to_string() } else { format!("too few to say, {} of {people}", n.new_people) };
            let wait = if stage.required { Wait::Person { who: "the owner".into() } } else { Wait::Worker { who: worker.into() } };
            news(Event { wait: Some(wait), ..say(Kind::Waiting, format!("{short}: {}", words(&n))) })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use amux_core::pipeline::Role;
    use rusqlite::params;
    use serde_json::json;

    fn world() -> (tempfile::TempDir, analytics::Db) {
        let tmp = tempfile::tempdir().unwrap();
        let db = analytics::Db::new(tmp.path());
        db.write(|c| {
            c.execute("INSERT INTO projects(id,key,body) VALUES('p','k',?1)", [json!({"name": "site"}).to_string()])?;
            c.execute("INSERT INTO saved(id,project,kind,updated,body) VALUES('f','p','flag',1,?1)", [json!({"key": "hero", "on": false, "groups": []}).to_string()])
        }).unwrap();
        (tmp, db)
    }
    fn did(db: &analytics::Db, who: &str, event: &str, on: Value, at: i64) {
        let props = json!({"$feature/hero": on}).to_string();
        db.write(|c| c.execute("INSERT INTO events(project,uuid,ts,event,person,session,props) VALUES('p',?1,?2,?3,?4,'s',?5)", params![ulid::Ulid::new().to_string(), at * 1000, event, who, props])).unwrap();
    }
    fn flag(db: &analytics::Db) -> (bool, f64) {
        let b: String = db.read().unwrap().query_row("SELECT body FROM saved WHERE id='f'", [], |r| r.get(0)).unwrap();
        let b: Value = serde_json::from_str(&b).unwrap();
        (b["on"] == true, b["groups"][0]["percent"].as_f64().unwrap_or(0.0))
    }
    fn stage(hold_s: i64) -> Stage {
        Stage { id: "canary".into(), name: "Canary".into(), role: Role::Rollout, check: Check::Rollout { project: "site".into(), flag: "hero".into(), percent: 10, hold_s, people: 5, errors_max: 2 },
            needs: None, required: false, target_s: None, place: None, image: None, size: None }
    }
    fn at(state: State, began: i64) -> StageNow {
        StageNow { id: "canary".into(), state, attempt: 1, ready_at: Some(began), started_at: (state != State::Ready).then_some(began), ..Default::default() }
    }

    #[test]
    fn a_release_that_breaks_for_people_is_put_back() {
        let (_t, db) = world();
        let t = now() - 60;
        assert_eq!(look(&db, "run-1", "w", &stage(3600), &at(State::Ready, t), true).unwrap().kind, Kind::Started);
        assert_eq!(flag(&db), (true, 10.0));
        for i in 0..40 { did(&db, &format!("old{i}"), "$pageview", json!(false), t + 1); }
        for i in 0..8 { did(&db, &format!("new{i}"), "$pageview", json!(true), t + 1); }
        did(&db, "old1", "$exception", json!(false), t + 2);
        for i in 0..2 { did(&db, &format!("new{i}"), "$exception", json!(true), t + 2); }
        assert_eq!(look(&db, "run-1", "w", &stage(3600), &at(State::Running, t), true), None, "two people are not yet a bad release");
        for _ in 0..9 { did(&db, "new0", "$exception", json!(true), t + 3); }
        assert_eq!(look(&db, "run-1", "w", &stage(3600), &at(State::Running, t), true), None, "nor is one person many times");
        did(&db, "new2", "$exception", json!(true), t + 4);
        let e = look(&db, "run-1", "w", &stage(3600), &at(State::Running, t), true).unwrap();
        assert_eq!((e.kind, flag(&db).0), (Kind::Failed, false), "{}", e.say);
        assert!(e.say.starts_with("put back: 8 people saw it, 3 met a page error; 40 on the old one, 1 met"), "{}", e.say);
    }

    #[test]
    fn it_passes_on_enough_people_and_hands_too_few_to_the_worker() {
        let (_t, db) = world();
        let t = now() - 100;
        let run = |s: State| look(&db, "run-1", "w", &stage(50), &at(s, t), true);
        run(State::Ready);
        for i in 0..5 { did(&db, &format!("new{i}"), "$pageview", json!(true), t + 1); }
        let e = run(State::Running).unwrap();
        assert!(e.kind == Kind::Waiting && e.say.contains("sends no errors"), "a page that never reports an error is not known to work: {}", e.say);
        did(&db, "old1", "$exception", json!(false), t + 1);
        assert_eq!(run(State::Running).unwrap().kind, Kind::Passed);
        let few = Stage { check: Check::Rollout { project: "site".into(), flag: "hero".into(), percent: 10, hold_s: 50, people: 20, errors_max: 2 }, ..stage(50) };
        let e = look(&db, "run-1", "w", &few, &at(State::Running, t), true).unwrap();
        assert!(e.kind == Kind::Waiting && e.wait == Some(Wait::Worker { who: "w".into() }) && e.say.contains("too few to say, 5 of 20"), "{}", e.say);
        let told = StageNow { say: e.say.clone(), wait: e.wait.clone(), ..at(State::Waiting, t) };
        assert_eq!(look(&db, "run-1", "w", &few, &told, true), None, "said once");
        run(State::Failed);
        assert!(!flag(&db).0, "whoever failed it, nobody sees it any more");
    }

    #[test]
    fn a_flag_a_person_turned_on_is_theirs_and_the_switch_holds_it_all() {
        let (_t, db) = world();
        let on = |b: Value| db.write(|c| c.execute("UPDATE saved SET body=?1 WHERE id='f'", [b.to_string()])).unwrap();
        on(json!({"key": "hero", "on": true, "groups": [{"filters": [], "percent": 50}]}));
        let e = look(&db, "run-1", "w", &stage(50), &at(State::Ready, now()), true).unwrap();
        assert!(e.kind == Kind::Failed && e.say.contains("was already on"), "{}", e.say);
        look(&db, "run-1", "w", &stage(50), &at(State::Failed, now()), true);
        assert_eq!(flag(&db), (true, 50.0), "and a failed stage does not turn it off either");
        on(json!({"key": "hero", "on": false}));
        let e = look(&db, "run-1", "w", &stage(50), &at(State::Ready, now()), false).unwrap();
        assert!(e.kind == Kind::Waiting && !flag(&db).0 && e.say.contains("switched off"));
        look(&db, "run-1", "w", &stage(50), &at(State::Ready, now()), true);
        let e = look(&db, "run-2", "w", &stage(50), &at(State::Ready, now()), true).unwrap();
        assert!(e.kind == Kind::Failed, "another release has it");
        assert!(look(&db, "run-1", "w", &Stage { check: Check::Rollout { project: "nope".into(), flag: "hero".into(), percent: 10, hold_s: 5, people: 1, errors_max: 1 }, ..stage(5) }, &at(State::Ready, now()), true).unwrap().say.contains("no project nope"));
    }

    #[test]
    fn a_required_release_with_too_few_people_waits_for_a_person() {
        use amux_core::pipeline::{fold, Plan};
        let (_t, db) = world();
        let t = now() - 100;
        let st = |required| Stage { required, ..stage(50) };
        look(&db, "run-1", "w", &st(true), &at(State::Ready, t), true);
        did(&db, "new1", "$pageview", json!(true), t + 1);
        for (required, by, passes) in [(true, Source::Worker, false), (true, Source::Person, true), (false, Source::Worker, true)] {
            let e = look(&db, "run-1", "w", &st(required), &at(State::Running, t), true).unwrap();
            assert_eq!(matches!(e.wait, Some(Wait::Person { .. })), required, "{}", e.say);
            let plan = Plan { title: "x".into(), stages: vec![st(required)] };
            let mut all = vec![Event { at: t, ..event("canary", Kind::Started, Source::Amux, "amux") }, e];
            all.push(event("canary", Kind::Passed, by, "x"));
            // The server numbers the try as it takes an event (`take`).
            all.iter_mut().for_each(|e| e.attempt = 1);
            let end = fold(&plan, t, &all);
            assert_eq!(end.stages[0].state == State::Passed, passes, "required {required}, {by:?}: {:?}", end.refused);
            assert_eq!(end.refused.len(), usize::from(!passes), "only the word that may not close it is refused: {:?}", end.refused);
        }
    }

    #[test]
    fn someone_shown_both_versions_counts_in_neither() {
        let (_t, db) = world();
        did(&db, "a", "$pageview", json!(true), 10);
        did(&db, "a", "$pageview", json!(false), 11);
        did(&db, "b", "$pageview", json!(true), 12);
        let n = numbers(&sites::by_version(&db.read().unwrap(), "p", "hero", 0, 99_000).unwrap());
        assert_eq!(n, Numbers { new_people: 1, old_people: 0, new_broken: None, old_broken: None });
    }
}
