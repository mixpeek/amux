//! What holds the pipeline up now, and why (owner, 2026-12-25: "Pipelines UX should also
//! showcase clearly if there's bottlenecks and what's causing the bottleneck").
//!
//! Each finding is computed from records, never guessed: it carries the sentence, the evidence
//! that establishes its cause, and the change-minutes lost to it, which is what ranks two at
//! once. A place where changes wait and nothing establishes why reads "cause not established",
//! with what was looked at. Records that could not be read make the whole answer unmeasured,
//! because "nothing is stuck" from an unreadable queue is the worst thing this could say.
use serde_json::{json, Value};

use super::pipelines_data::{Active, LineUse, Wait};

/// A push normally takes well under a minute; past this the holder is what the others wait for.
const HOLD_S: i64 = 300;
/// Load per core at which this machine's own work is slowed by the rest of it.
const LOADED: f64 = 2.0;
/// Waits shorter than this are the pipeline working.
const WAIT_S: i64 = 300;

pub(crate) struct Evidence<'a> {
    /// None: the land locks could not be read.
    pub lands: Option<&'a [Active]>,
    pub lines: &'a [LineUse],
    pub now: i64,
    /// Load average over one minute, and the cores it is over.
    pub load: Option<(f64, usize)>,
    /// The workers whose newest gate verdict is a failure, with what blocked them.
    pub last_failed: &'a dyn Fn(&str) -> Option<String>,
    /// Gates finished in the last three hours, for a rate out.
    pub finished_3h: Option<usize>,
    /// Runners in use, counted from claims and from GitHub (`runners_taken`).
    pub taken: usize,
    /// How many runner checks may be out at once, where that is known, and who says so.
    pub runner_limit: Option<(usize, &'a str)>,
    /// The builder's word on main (`green`, `red`, `pending`), and commits on main not yet live.
    pub main: Option<&'a str>,
    pub not_live: &'a [i64],
    pub audit: &'a Value,
    pub who: &'a dyn Fn(&str) -> String,
}

fn mins(s: i64) -> String {
    let m = (s.max(0) + 30) / 60;
    if m < 1 { "under a minute".into() } else if m < 120 { format!("{m} min") } else { format!("{} h {} min", m / 60, m % 60) }
}

fn changes(n: usize) -> String {
    if n == 1 { "1 change".into() } else { format!("{n} changes") }
}

struct Found {
    stage: &'static str,
    kind: &'static str,
    sentence: String,
    /// None: the place is known and the cause is not.
    cause: Option<String>,
    evidence: Vec<String>,
    /// What would end it, in plain words.
    clears: String,
    since: Option<i64>,
    lost_s: i64,
    waiting: usize,
    holder: Option<String>,
    /// The changes `waiting` counts.
    ids: Vec<String>,
}

impl Found {
    fn json(&self) -> Value {
        json!({
            "stage": self.stage, "kind": self.kind, "sentence": self.sentence, "cause": self.cause, "established": self.cause.is_some(), "evidence": self.evidence, "clears": self.clears,
            "since": self.since, "lost_change_minutes": self.lost_s / 60, "waiting": self.waiting, "holder": self.holder, "ids": self.ids,
        })
    }
}

/// How long the waiting takes to clear at the rate gates finish. None without a rate.
fn clears(waiting: usize, e: &Evidence) -> Option<String> {
    let per_hour = e.finished_3h? as f64 / 3.0;
    (per_hour > 0.0).then(|| format!("about {} to clear at {per_hour:.1} an hour", mins((waiting as f64 / per_hour * 3600.0) as i64)))
}

fn push_held(e: &Evidence, lands: &[Active]) -> Vec<Found> {
    lands.iter().filter(|a| a.wait == Wait::Pushing && e.now - a.since >= HOLD_S).filter_map(|h| {
        let behind: Vec<&Active> = lands.iter().filter(|a| a.key == h.key && matches!(a.wait, Wait::MergeQueue { .. })).collect();
        if behind.is_empty() {
            return None;
        }
        let (name, held) = ((e.who)(&h.worker), e.now - h.since);
        let blocked = (e.last_failed)(&h.worker);
        let because = blocked.as_ref().map(|b| format!(" on a change whose last check was stopped by {b}")).unwrap_or_default();
        Some(Found {
            stage: "push", kind: "holder",
            sentence: format!("Pushes to main are stuck: {name} has held the push for {}{because}. {} {} behind it.", mins(held), changes(behind.len()), if behind.len() == 1 { "waits" } else { "wait" }),
            cause: Some(format!("{name} holds the land lock{because}")),
            evidence: vec![format!("the land lock land-{} names {name}, taken {} ago", h.key, mins(held)), format!("{} in its queue", changes(behind.len()))],
            clears: format!("it clears when {name}'s push finishes, or when {name} cancels that land"),
            since: Some(h.since), lost_s: behind.iter().map(|a| e.now - a.since).sum(), waiting: behind.len(), holder: Some(name), ids: behind.iter().map(|a| a.id.clone()).collect(),
        })
    }).collect()
}

fn runners(e: &Evidence, lands: &[Active]) -> Option<Found> {
    let waiting: Vec<&Active> = lands.iter().filter(|a| a.stage == "pool" && a.wait.idle() && e.now - a.since >= WAIT_S).collect();
    if waiting.is_empty() {
        return None;
    }
    let busy = e.taken.max(lands.iter().filter(|a| a.stage == "pool" && !a.wait.idle()).count());
    let (full, of) = match e.runner_limit {
        Some((limit, _)) => (busy >= limit, if busy > limit { format!("all {limit} busy") } else { format!("{busy} of {limit} busy") }),
        None => (false, format!("{busy} busy")),
    };
    let clear = clears(waiting.len(), e);
    let mut evidence = vec![format!("{of}, {} waiting", waiting.len())];
    evidence.push(match e.runner_limit { Some((_, from)) => format!("the limit is {from}"), None => "the most checks allowed at once is not recorded here".into() });
    evidence.push(clear.clone().unwrap_or_else(|| "no gate has finished in three hours, so there is no rate to project from".into()));
    let cause = full.then(|| format!("every runner allowed is in use ({})", e.runner_limit.map(|l| l.1).unwrap_or_default()));
    Some(Found {
        stage: "pool", kind: "capacity",
        sentence: format!("Checks wait for runners: {of}, {} waiting{}.{}", waiting.len(), clear.map(|c| format!(", {c}")).unwrap_or_default(), if full { "" } else { " Cause not established." }),
        clears: if full { "a runner frees when a check ends; a higher runner limit allows more at once, and costs more".into() } else { "not known until the cause is".into() },
        cause, evidence, since: waiting.iter().map(|a| a.since).min(), lost_s: waiting.iter().map(|a| e.now - a.since).sum(), waiting: waiting.len(), holder: None, ids: waiting.iter().map(|a| a.id.clone()).collect(),
    })
}

fn gate_lines(e: &Evidence, lands: &[Active]) -> Vec<Found> {
    e.lines.iter().filter_map(|l| {
        let waiting: Vec<&Active> = lands.iter().filter(|a| matches!(&a.wait, Wait::Line { line, .. } if *line == l.name) && e.now - a.since >= WAIT_S).collect();
        if waiting.is_empty() {
            return None;
        }
        // The CI line's slots belong to lands that are themselves waiting for a runner.
        let parked = if l.name == "CI line" { lands.iter().filter(|a| a.stage == "pool").count().min(l.busy) } else { 0 };
        let cause = if parked * 2 > l.busy && parked > 0 {
            Some(if l.busy == 1 { "its one slot is held by a land that waits for the runner pool".into() } else { format!("{parked} of its {} slots are held by lands that wait for the runner pool", l.busy) })
        } else if l.busy > 0 {
            Some(if l.busy == 1 { "its one slot is in use".into() } else { format!("its {} slots are all in use", l.busy) })
        } else {
            None
        };
        Some(Found {
            stage: "queued", kind: "limit",
            sentence: format!("{} in the {}: {}.", if waiting.len() == 1 { "1 change waits".into() } else { format!("{} changes wait", waiting.len()) }, l.name, cause.clone().unwrap_or_else(|| "cause not established".into())),
            evidence: vec![format!("{} slot{} in use, {} waiting", l.busy, if l.busy == 1 { "" } else { "s" }, l.waiting), clears(waiting.len(), e).unwrap_or_else(|| "no rate to project from".into())],
            clears: if parked * 2 > l.busy && parked > 0 { "a slot frees when one of those checks is answered, so free runners clear it".into() } else { "a slot frees when a gate ends".into() },
            cause, since: waiting.iter().map(|a| a.since).min(), lost_s: waiting.iter().map(|a| e.now - a.since).sum(), waiting: waiting.len(), holder: None, ids: waiting.iter().map(|a| a.id.clone()).collect(),
        })
    }).collect()
}

fn machine(e: &Evidence, lands: &[Active]) -> Option<Found> {
    let (load, cores) = e.load.filter(|(l, c)| *c > 0 && *l / *c as f64 >= LOADED)?;
    let here: Vec<&Active> = lands.iter().filter(|a| matches!(a.wait, Wait::LocalChecks { .. } | Wait::Review | Wait::BeforeQueue) && e.now - a.since >= WAIT_S).collect();
    if here.is_empty() {
        return None;
    }
    let per = load / cores as f64;
    Some(Found {
        stage: "gate", kind: "machine",
        sentence: format!("This machine is overloaded (load {per:.1} per core): {} {} on it.", changes(here.len()), if here.len() == 1 { "is running" } else { "are running" }),
        cause: Some(format!("load {load:.0} over {cores} cores")), evidence: vec![format!("one-minute load average {load:.0}, {cores} cores")],
        clears: "less running on this machine, or its checks sent to runners".into(),
        since: None, lost_s: here.iter().map(|a| e.now - a.since).sum(), waiting: here.len(), holder: None, ids: here.iter().map(|a| a.id.clone()).collect(),
    })
}

fn red_main(e: &Evidence) -> Option<Found> {
    if e.main != Some("red") || e.not_live.is_empty() {
        return None;
    }
    let since = e.not_live.iter().min().copied();
    Some(Found {
        stage: "build", kind: "red_main",
        sentence: format!("Deploys are held: main is failing its checks, and {} on it {} not live.", changes(e.not_live.len()), if e.not_live.len() == 1 { "is" } else { "are" }),
        cause: Some("main's newest commit failed the workflow the builder waits for".into()), evidence: vec!["activation-gate.json reads tip_state red".into()],
        clears: "a commit on main that passes its checks".into(),
        since, lost_s: e.not_live.iter().map(|t| e.now - t).sum(), waiting: e.not_live.len(), holder: None, ids: Vec::new(),
    })
}

/// A step slower than its own last seven days, from the audit. It costs no waiting we can
/// count, so it never outranks something that does.
fn slower(e: &Evidence) -> Option<Found> {
    let m = e.audit["metrics"].as_object()?;
    let (_, v, ratio) = m.iter().filter(|(k, v)| (k.starts_with("leg.") || k.starts_with("deploy.") || *k == "gate") && v["regression"]["verdict"] == json!("regressed"))
        .filter_map(|(k, v)| Some((k, v, v["regression"]["ratio"].as_f64()?))).max_by(|a, b| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))?;
    let (now, was) = (v["p50"].as_f64()? as i64, v["baseline"]["value"].as_f64()? as i64);
    let label = v["label"].as_str().unwrap_or("a step");
    Some(Found {
        stage: "gate", kind: "slower",
        sentence: format!("{label} is {ratio:.1} times slower than its last 7 days: {} against {}. Cause not established.", mins(now), mins(was)),
        cause: None, evidence: vec![format!("the CI/CD audit's median over {} runs", v["n"])], clears: "not known until the cause is".into(), since: None, lost_s: 0, waiting: 0, holder: None, ids: Vec::new(),
    })
}

pub(crate) fn detect(e: &Evidence) -> Value {
    let Some(lands) = e.lands else {
        return json!({"measured": false, "n_considered": 0, "why_unmeasured": "the land locks could not be read", "sentence": "Bottlenecks not measured: the land locks could not be read.", "found": []});
    };
    let mut found: Vec<Found> = push_held(e, lands);
    found.extend(runners(e, lands));
    found.extend(gate_lines(e, lands));
    found.extend(machine(e, lands));
    found.extend(red_main(e));
    found.extend(slower(e));
    found.sort_by_key(|f| std::cmp::Reverse(f.lost_s));
    let stuck = found.iter().any(|f| f.waiting > 0);
    // The slowest step, for a day when nothing is in the way.
    let slowest = e.audit["metrics"].as_object().and_then(|m| {
        m.iter().filter(|(k, _)| k.starts_with("leg.") || (k.starts_with("deploy.") && *k != "deploy.total")).filter_map(|(_, v)| Some((v["label"].as_str()?, v["p50"].as_f64()?)))
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    let quiet = match slowest {
        Some((label, s)) => format!("Nothing is stuck. The slowest step is the {label}, {} at the median.", mins(s as i64)),
        None => "Nothing is stuck. The slowest step is not measured.".into(),
    };
    json!({
        "measured": true, "n_considered": lands.len(), "stuck": stuck,
        "sentence": if stuck { json!(found[0].sentence) } else { json!(quiet) },
        "looked_at": ["the land lock and its queue", "the runner pool", "the gate lines", "this machine's load", "main's checks", "each step against its last 7 days"],
        "not_looked_at": ["cold caches", "quotas", "repeated retries"],
        "found": found.iter().map(Found::json).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 100_000;

    fn land(worker: &str, stage: &str, mins_ago: i64, wait: Wait) -> Active {
        Active { worker: worker.into(), stage: stage.into(), since: NOW - mins_ago * 60, key: "k".into(), wait, ..Default::default() }
    }
    fn behind(w: &str, m: i64) -> Active {
        land(w, "push", m, Wait::MergeQueue { place: 1, of: 1, behind: String::new() })
    }
    static STEADY: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| json!({"metrics": {"leg.rust": {"label": "rust leg", "p50": 2667.0, "regression": {"verdict": "steady"}}}}));

    fn run<'a>(lands: Option<&'a [Active]>, change: impl FnOnce(&mut Evidence<'a>)) -> Value {
        let mut e = Evidence {
            lands, lines: &[], now: NOW, load: Some((10.0, 28)), last_failed: &|_| None, finished_3h: Some(9), taken: 0, runner_limit: Some((4, "AMUX_LAND_GATE_POOL_RUNNERS")),
            main: Some("green"), not_live: &[], audit: &STEADY, who: &|w| w.to_string(),
        };
        change(&mut e);
        detect(&e)
    }
    fn say(v: &Value) -> &str {
        v["sentence"].as_str().unwrap_or("")
    }

    #[test]
    fn nothing_stuck_says_so_with_the_slowest_step() {
        let v = run(Some(&[land("a", "push", 1, Wait::Pushing)]), |_| {});
        assert_eq!((v["stuck"].clone(), say(&v)), (json!(false), "Nothing is stuck. The slowest step is the rust leg, 44 min at the median."));
    }

    #[test]
    fn a_held_push_names_its_holder_and_why() {
        let lands = [land("hillclimb", "push", 13, Wait::Pushing), behind("a", 12), behind("b", 6)];
        let v = run(Some(&lands), |e| e.last_failed = &|w| (w == "hillclimb").then(|| "pool and review".into()));
        assert_eq!(say(&v), "Pushes to main are stuck: hillclimb has held the push for 13 min on a change whose last check was stopped by pool and review. 2 changes wait behind it.");
        assert_eq!((v["found"][0]["lost_change_minutes"].clone(), v["found"][0]["holder"].clone()), (json!(18), json!("hillclimb")));
        assert_eq!(v["found"][0]["clears"], json!("it clears when hillclimb's push finishes, or when hillclimb cancels that land"));
        let hidden = run(Some(&lands), |e| e.who = &|_| "another worker".into());
        assert!(!hidden.to_string().contains("hillclimb"), "a viewer who may not see the holder is not told its name");
    }

    #[test]
    fn full_runners_are_a_cause_and_free_ones_are_not() {
        let mut lands: Vec<Active> = (0..4).map(|i| land(&format!("r{i}"), "pool", 20, Wait::OwnCheck { run: Some("in_progress".into()) })).collect();
        lands.extend((0..9).map(|i| land(&format!("w{i}"), "pool", 10, Wait::Runner { place: i + 1, of: 9 })));
        let v = run(Some(&lands), |_| {});
        assert_eq!(say(&v), "Checks wait for runners: 4 of 4 busy, 9 waiting, about 3 h 0 min to clear at 3.0 an hour.");
        assert_eq!(v["found"][0]["established"], json!(true));
        let v = run(Some(&lands[2..]), |_| {});
        assert!(say(&v).starts_with("Checks wait for runners: 2 of 4 busy, 9 waiting") && say(&v).ends_with("Cause not established."), "{}", say(&v));
        assert_eq!(v["found"][0]["cause"], Value::Null);
        // Two of these runs came from outside this machine's records: the runners are still full.
        let v = run(Some(&lands[2..]), |e| e.taken = 4);
        assert!(say(&v).starts_with("Checks wait for runners: 4 of 4 busy") && !say(&v).contains("not established"), "{}", say(&v));
        assert_eq!(v["found"][0]["established"], json!(true));
    }

    #[test]
    fn a_line_held_by_lands_that_wait_elsewhere_says_so() {
        let mut lands: Vec<Active> = (0..3).map(|i| land(&format!("p{i}"), "pool", 90, Wait::OwnCheck { run: Some("in_progress".into()) })).collect();
        lands.push(land("q", "queued", 80, Wait::Line { place: 1, of: 1, line: "CI line" }));
        let v = run(Some(&lands), |e| e.lines = &[LineUse { name: "CI line", busy: 4, waiting: 1 }]);
        assert_eq!(say(&v), "1 change waits in the CI line: 3 of its 4 slots are held by lands that wait for the runner pool.");
        let one = run(Some(&[land("a", "queued", 80, Wait::Line { place: 1, of: 2, line: "light line" }), land("b", "queued", 80, Wait::Line { place: 2, of: 2, line: "light line" })]), |e| e.lines = &[LineUse { name: "light line", busy: 1, waiting: 2 }]);
        assert_eq!(say(&one), "2 changes wait in the light line: its one slot is in use.");
    }

    #[test]
    fn a_loaded_machine_and_a_red_main_are_found() {
        let lands = [land("a", "gate", 30, Wait::LocalChecks { line: "build line" })];
        let v = run(Some(&lands), |e| e.load = Some((81.2, 28)));
        assert_eq!(say(&v), "This machine is overloaded (load 2.9 per core): 1 change is running on it.");
        let v = run(Some(&[]), |e| { e.main = Some("red"); e.not_live = &[NOW - 600, NOW - 1200]; });
        assert_eq!(say(&v), "Deploys are held: main is failing its checks, and 2 changes on it are not live.");
    }

    #[test]
    fn two_at_once_rank_by_change_minutes_lost_and_a_slower_step_never_outranks_a_wait() {
        let slow = json!({"metrics": {"gate": {"label": "land gate", "p50": 5388.0, "n": 70, "baseline": {"value": 1920.0}, "regression": {"verdict": "regressed", "ratio": 2.8}}}});
        let lands = [land("h", "push", 10, Wait::Pushing), behind("a", 8), land("g", "gate", 300, Wait::LocalChecks { line: "build line" })];
        let v = run(Some(&lands), |e| { e.load = Some((90.0, 28)); e.audit = &slow; });
        assert_eq!(v["found"].as_array().map(|f| f.iter().map(|x| x["kind"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>()), Some(vec!["machine".into(), "holder".into(), "slower".into()]));
        let v = run(Some(&[]), |e| e.audit = &slow);
        assert_eq!((v["stuck"].clone(), v["found"][0]["sentence"].as_str()), (json!(false), Some("land gate is 2.8 times slower than its last 7 days: 90 min against 32 min. Cause not established.")));
    }

    #[test]
    fn unreadable_locks_are_never_nothing_is_stuck() {
        let v = run(None, |_| {});
        assert_eq!((v["measured"].clone(), say(&v)), (json!(false), "Bottlenecks not measured: the land locks could not be read."));
    }
}
