//! The change model on top of the land rows: which phase a change is in, who reviewed which
//! version of it, who it waits on, and the overview of all of them (docs/design/pipelines.md,
//! "The unit is a change").
//!
//! The overview is counted from the compact year of commits (`Repo::marks`) and the rows in
//! flight, never from the rows a list shows, so it costs the same for 200 changes or 20,000.
use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Value};

use super::pipelines_data::{Active, Live, Receipt, Repo, Wait};

/// In the order a change passes them. `written` has no record yet.
pub(crate) const PHASES: [&str; 9] = ["written", "queued", "checked", "reviewed", "merging", "landed", "deployed", "live", "stopped"];
pub(crate) const GROUPINGS: [&str; 5] = ["repo", "group", "worker", "stage", "reviewer"];
pub(super) const WEEK: i64 = 7 * 86400;

/// The phase of a row, from its state and stage.
pub(crate) fn phase(state: &str, stage: &str) -> &'static str {
    match (state, stage) {
        ("failed", _) => "stopped",
        ("live", _) => "live",
        ("landed", _) => "landed",
        (_, "queued") => "queued",
        (_, "gate" | "pool") => "checked",
        (_, "review") => "reviewed",
        (_, "push") => "merging",
        (_, "build") => "deployed",
        _ => "written",
    }
}

/// Who or what a land in flight waits on.
pub(crate) fn waits_on(a: &Active) -> Value {
    let (kind, name) = match &a.wait {
        Wait::Line { line, .. } => ("line", line.to_string()),
        Wait::MergeQueue { .. } => ("line", "merge queue".into()),
        Wait::Runner { .. } | Wait::Pool { .. } | Wait::OwnCheck { .. } => ("runner", "land runners".into()),
        Wait::Review => ("reviewer", AUTOMATIC.into()),
        Wait::LocalChecks { .. } | Wait::BeforeQueue => ("runner", "this machine".into()),
        Wait::Pushing | Wait::Unknown => return Value::Null,
    };
    json!({"kind": kind, "name": name})
}

pub(crate) const AUTOMATIC: &str = "amux review";

/// The automatic review of one receipt. `current` is whether the version it saw is the one the
/// row shows: an approval of an older version is never an approval of this one.
pub(crate) fn automatic_review(r: &Receipt, current: bool) -> Option<Value> {
    let ok = r.review?;
    Some(json!({
        "reviewer": {"kind": "automatic", "name": AUTOMATIC}, "verdict": if ok { "approved" } else { "changes_requested" },
        "version": r.id, "current": current, "asked_by": r.worker, "asked_at": Value::Null, "at": r.at, "waited_s": r.review_secs,
        "source": {"kind": "receipt", "id": r.id}, "findings": r.review_findings,
    }))
}

/// One change that is not finished: in flight, or stopped.
#[derive(Clone, Debug, Default)]
pub(crate) struct Open {
    pub id: String,
    pub repo: String,
    pub worker: String,
    pub phase: &'static str,
    pub since: i64,
    /// `{kind, name}`, with the name as this viewer may read it.
    pub on: Value,
    pub reviewer: Option<String>,
}

#[derive(Default)]
struct Tally {
    phases: BTreeMap<&'static str, usize>,
    oldest: Option<i64>,
}

impl Tally {
    fn add(&mut self, phase: &'static str, since: Option<i64>) {
        *self.phases.entry(phase).or_default() += 1;
        if let Some(s) = since {
            self.oldest = Some(self.oldest.map_or(s, |o| o.min(s)));
        }
    }
}

/// Everything the first screen of the workspace needs, counted. `wants` says whether a worker's
/// changes are in view, `groups` which groups it is in.
pub(crate) struct Scope<'a> {
    pub wants: &'a dyn Fn(&str) -> bool,
    pub groups: &'a dyn Fn(&str) -> Vec<String>,
    pub name: &'a dyn Fn(&str) -> String,
    pub now: i64,
    /// Local midnights, oldest first, ending with tomorrow's.
    pub midnights: &'a [i64],
    pub by: &'a str,
}

pub(crate) fn overview(repos: &[&Repo], live: &HashMap<String, Vec<Live>>, open: &[Open], s: &Scope) -> Value {
    let mut phases: BTreeMap<&'static str, (usize, Option<i64>)> = BTreeMap::new();
    let mut tables: BTreeMap<String, Tally> = BTreeMap::new();
    let mut days = vec![(0usize, 0usize); s.midnights.len().saturating_sub(1)];
    let day_of = |t: i64| s.midnights.partition_point(|m| *m <= t).checked_sub(1).filter(|i| *i + 1 < s.midnights.len());
    let mut considered = 0usize;
    for r in repos {
        // Each worker is asked about once, not once a commit.
        let who: Vec<Option<Vec<String>>> = r.workers.iter().map(|w| (s.wants)(w).then(|| match s.by {
            "repo" => vec![r.name.clone()],
            "group" => { let g = (s.groups)(w); if g.is_empty() { vec!["no group".into()] } else { g } }
            "worker" => vec![if w.is_empty() { "no worker named".into() } else { (s.name)(w) }],
            _ => vec![],
        })).collect();
        let lives = live.get(&r.key);
        let from = s.midnights.first().copied().unwrap_or(0).min(s.now - WEEK);
        // Commits are oldest first, but a rebase can leave a few out of order; a day of slack covers it.
        let start = r.marks.partition_point(|m| m.ts < from - 86400);
        for (i, m) in r.marks.iter().enumerate().skip(start) {
            let Some(keys) = &who[m.worker as usize] else { continue };
            considered += 1;
            let (phase, at) = match lives.and_then(|l| l.get(i)) {
                None => ("landed", m.ts),
                Some(Live::Before) => ("live", m.ts),
                Some(Live::At(t)) => ("live", *t),
                Some(Live::NotYet) => ("deployed", m.ts),
            };
            if let Some(d) = day_of(m.ts) {
                days[d].0 += 1;
            }
            if let (Some(Live::At(t)), true) = (lives.and_then(|l| l.get(i)), phase == "live") {
                if let Some(d) = day_of(*t) {
                    days[d].1 += 1;
                }
            }
            let waiting = phase == "deployed";
            if !waiting && at < s.now - WEEK {
                continue;
            }
            let p = phases.entry(phase).or_default();
            p.0 += 1;
            if waiting {
                p.1 = Some(p.1.map_or(at, |o| o.min(at)));
            }
            let stage = (s.by == "stage").then(|| phase.to_string());
            for k in keys.iter().chain(&stage) {
                let t = match tables.get_mut(k) { Some(t) => t, None => tables.entry(k.clone()).or_default() };
                t.add(phase, waiting.then_some(at));
            }
        }
    }
    let mut waits: BTreeMap<(String, String), (usize, i64, Vec<String>)> = BTreeMap::new();
    for o in open.iter().filter(|o| (s.wants)(&o.worker)) {
        considered += 1;
        let p = phases.entry(o.phase).or_default();
        p.0 += 1;
        p.1 = Some(p.1.map_or(o.since, |x| x.min(o.since)));
        let keys = match s.by {
            "repo" => vec![if o.repo.is_empty() { "not recorded".into() } else { o.repo.clone() }],
            "group" => { let g = (s.groups)(&o.worker); if g.is_empty() { vec!["no group".into()] } else { g } }
            "worker" => vec![if o.worker.is_empty() { "no worker named".into() } else { (s.name)(&o.worker) }],
            "reviewer" => o.reviewer.iter().cloned().collect(),
            _ => vec![o.phase.to_string()],
        };
        for k in keys {
            tables.entry(k).or_default().add(o.phase, Some(o.since));
        }
        if let (Some(kind), Some(name)) = (o.on["kind"].as_str(), o.on["name"].as_str()) {
            let w = waits.entry((kind.to_string(), name.to_string())).or_insert((0, o.since, vec![]));
            w.0 += 1;
            w.1 = w.1.min(o.since);
            if w.2.len() < 5 {
                w.2.push(o.id.clone());
            }
        }
    }
    let age = |t: Option<i64>| t.map(|t| (s.now - t).max(0));
    // People first, then whoever holds the most: the owner's own queue is what he opened this for.
    let mut waiting: Vec<Value> = waits.into_iter().map(|((kind, name), (n, t, ids))| json!({"kind": kind, "name": name, "count": n, "oldest_s": age(Some(t)), "changes": ids})).collect();
    waiting.sort_by_key(|w| (w["kind"] != json!("person"), std::cmp::Reverse(w["count"].as_u64()), std::cmp::Reverse(w["oldest_s"].as_i64())));
    let mut table: Vec<Value> = tables.into_iter().map(|(name, t)| {
        let n = |p: &str| t.phases.get(p).copied().unwrap_or(0);
        json!({"name": name, "in_flight": n("queued") + n("checked") + n("reviewed") + n("merging") + n("deployed"), "landed_7d": n("landed") + n("live") + n("deployed"), "live_7d": n("live"), "stopped_7d": n("stopped"), "oldest_s": age(t.oldest)})
    }).collect();
    table.sort_by_key(|r| (std::cmp::Reverse(r["in_flight"].as_u64()), std::cmp::Reverse(r["landed_7d"].as_u64())));
    let groups = table.len();
    table.truncate(100);
    json!({
        "measured": true, "n_considered": considered, "window_days": 7,
        "phases": PHASES.iter().map(|p| {
            let (n, oldest) = phases.get(p).copied().unwrap_or_default();
            // Nothing records a change before it is sent to land.
            if *p == "written" { json!({"name": p, "count": Value::Null, "why_unmeasured": "a change is not recorded until it is sent to land"}) }
            else { json!({"name": p, "count": n, "oldest_s": age(oldest)}) }
        }).collect::<Vec<_>>(),
        "waiting_on": waiting, "by": s.by, "groups": groups, "table": table,
        "throughput": s.midnights.windows(2).zip(&days).map(|(w, d)| json!({"at": w[0], "landed": d.0, "live": d.1})).collect::<Vec<_>>(),
        "reviews_recorded": false, "why_reviews_unmeasured": "reviews by workers and people are not recorded yet; only amux's own review is",
    })
}

/// Work committed and not sent to land, by checkout: git is asked for it by the release keeper.
/// `at` is when each was last committed to.
pub(crate) fn fill_written(overview: &mut Value, measured: bool, at: &[i64], now: i64) {
    if !measured {
        return;
    }
    if let Some(p) = overview["phases"].as_array_mut().into_iter().flatten().find(|p| p["name"] == json!("written")) {
        *p = json!({"name": "written", "count": at.len(), "oldest_s": at.iter().min().map(|t| (now - t).max(0))});
    }
}

#[cfg(test)]
mod tests {
    use super::super::pipelines_data::Mark;
    use super::*;

    #[test]
    fn written_work_is_counted_once_git_was_asked_and_never_guessed() {
        let blank = json!({"phases": [{"name": "written", "count": null, "why_unmeasured": "x"}, {"name": "live", "count": 3}]});
        let mut v = blank.clone();
        fill_written(&mut v, false, &[], 100);
        assert_eq!(v, blank);
        fill_written(&mut v, true, &[40, 90], 100);
        assert_eq!(v["phases"], json!([{"name": "written", "count": 2, "oldest_s": 60}, {"name": "live", "count": 3}]));
    }

    #[test]
    fn a_change_is_in_the_phase_its_land_is_in() {
        assert_eq!(phase("active", "pool"), "checked");
        assert_eq!(phase("active", "push"), "merging", "in the merge queue or holding it");
        assert_eq!(phase("active", "build"), "deployed");
        assert_eq!(phase("failed", "review"), "stopped");
    }

    #[test]
    fn an_approval_of_an_older_version_is_not_current() {
        let r = Receipt { id: "p1".into(), review: Some(true), ..Default::default() };
        let v = automatic_review(&r, false).unwrap_or_default();
        assert_eq!((&v["verdict"], &v["current"], &v["version"]), (&json!("approved"), &json!(false), &json!("p1")));
        assert!(automatic_review(&Receipt::default(), true).is_none(), "a review that did not run is no verdict");
    }

    /// The size the owner named: 200 workers and 20,000 changes.
    #[test]
    fn the_overview_of_20000_changes_and_200_workers_is_quick() {
        let now = 1_000 * 86400;
        let marks: Vec<Mark> = (0..20_000i64).map(|i| Mark { ts: now - 6 * 86400 + i * 25, key: i as u64, worker: (i % 200) as u32 }).collect();
        let lives: Vec<Live> = marks.iter().enumerate().map(|(i, m)| if i < 19_900 { Live::At(m.ts + 200) } else { Live::NotYet }).collect();
        let repo = Repo { name: "o/r".into(), key: "k".into(), workers: (0..200).map(|w| format!("w{w}")).collect(), marks, ..Default::default() };
        let live = HashMap::from([("k".to_string(), lives)]);
        let open: Vec<Open> = (0..500).map(|i| Open {
            id: format!("c{i}"), repo: "o/r".into(), worker: format!("w{}", i % 200), phase: if i % 5 == 0 { "stopped" } else { "checked" }, since: now - 60 * i,
            on: if i == 7 { json!({"kind": "person", "name": "the owner"}) } else { json!({"kind": "runner", "name": "land runners"}) }, reviewer: None,
        }).collect();
        let midnights: Vec<i64> = (0..=14).map(|d| now - (13 - d) * 86400).collect();
        for by in GROUPINGS {
            let t = std::time::Instant::now();
            let v = overview(&[&repo], &live, &open, &Scope { wants: &|_| true, groups: &|w| vec![format!("g{}", w.len())], name: &|w| w.to_string(), now, midnights: &midnights, by });
            let took = t.elapsed();
            println!("overview by={by}: 20500 changes, 200 workers, {took:?}, {} bytes", v.to_string().len());
            assert!(took.as_millis() < 1000, "{took:?} (unoptimised build)");
            assert!(v.to_string().len() < 40_000, "one screen, not one row a change");
            let count = |p: &str| v["phases"].as_array().unwrap().iter().find(|x| x["name"] == json!(p)).unwrap()["count"].clone();
            assert_eq!((count("live"), count("deployed"), count("checked"), count("stopped"), count("written")), (json!(19_900), json!(100), json!(400), json!(100), Value::Null));
            assert_eq!(v["waiting_on"][0]["name"], json!("the owner"), "a person's queue comes first, whatever its size");
            assert_eq!(v["waiting_on"][1]["count"], json!(499));
            assert_eq!(v["throughput"].as_array().unwrap().iter().map(|d| d["landed"].as_u64().unwrap()).sum::<u64>(), 20_000);
        }
    }
}
