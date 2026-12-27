//! The questions: trends, funnels, retention, paths, stickiness, lifecycle and the
//! web overview. Each reads matching rows once, in time order, and works them out in
//! memory, so every answer uses one definition of a person, a day and a session.

use chrono::{Datelike, Days, Months, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use rusqlite::{types::Value as Sql, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Rows one question may read. Past it the answer says it is partial.
pub const MAX_ROWS: usize = 500_000;
const DAY: i64 = 86_400_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Filter {
    pub key: String,
    /// is | is_not | contains | not_contains | gt | lt | set | not_set
    pub op: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Step {
    /// Empty matches any event.
    pub event: String,
    /// total | people | sessions | sum | average (of `prop`)
    pub math: String,
    pub prop: String,
    pub filters: Vec<Filter>,
    pub label: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Query {
    /// trends | funnel | retention | paths | stickiness | lifecycle
    pub kind: String,
    pub steps: Vec<Step>,
    pub filters: Vec<Filter>,
    /// Days back, today included; or `from`/`to` dates.
    pub days: u32,
    pub from: String,
    pub to: String,
    /// hour | day | week | month
    pub interval: String,
    pub breakdown: String,
    pub compare: bool,
    /// Funnel: days to finish. Retention: how many periods to show.
    pub window: u32,
}

pub struct Row {
    pub ts: i64,
    pub event: String,
    pub person: String,
    pub session: String,
    pub props: String,
}

pub struct Range {
    pub from: i64,
    pub to: i64,
}

fn midnight(tz: Tz, d: NaiveDate) -> i64 {
    // A midnight the clocks skip starts at the first minute that exists.
    (0..4).find_map(|h| tz.from_local_datetime(&d.and_hms_opt(h, 0, 0)?).earliest()).map_or(0, |t| t.timestamp_millis())
}
fn local(tz: Tz, ms: i64) -> chrono::DateTime<Tz> {
    Utc.timestamp_millis_opt(ms).single().unwrap_or_default().with_timezone(&tz)
}

impl Query {
    pub fn range(&self, tz: Tz, now: i64) -> Range {
        let today = local(tz, now).date_naive();
        let to = self.to.parse().unwrap_or(today).min(today);
        let from = self.from.parse().unwrap_or_else(|_| to - Days::new(self.days.clamp(1, 3650) as u64 - 1)).min(to);
        Range { from: midnight(tz, from), to: midnight(tz, to + Days::new(1)) }
    }
}

/// The start of the bucket a moment is in.
fn bucket(tz: Tz, by: &str, ms: i64) -> i64 {
    let t = local(tz, ms);
    let d = t.date_naive();
    match by {
        "hour" => ms - ms.rem_euclid(3_600_000),
        "week" => midnight(tz, d - Days::new(d.weekday().num_days_from_monday() as u64)),
        "month" => midnight(tz, d.with_day(1).unwrap_or(d)),
        _ => midnight(tz, d),
    }
}
fn next(tz: Tz, by: &str, at: i64) -> i64 {
    let d = local(tz, at).date_naive();
    match by {
        "hour" => at + 3_600_000,
        "week" => midnight(tz, d + Days::new(7)),
        "month" => midnight(tz, d + Months::new(1)),
        _ => midnight(tz, d + Days::new(1)),
    }
}
fn buckets(tz: Tz, by: &str, r: &Range) -> Vec<i64> {
    let mut out = vec![bucket(tz, by, r.from)];
    while out.len() < 5000 {
        let n = next(tz, by, *out.last().unwrap_or(&0));
        if n >= r.to {
            break;
        }
        out.push(n);
    }
    out
}

/// A property as SQL. The name goes in as a parameter, never as text.
fn json_path(key: &str) -> String {
    format!("$.\"{}\"", key.replace('"', ""))
}

fn filter_sql(f: &Filter, args: &mut Vec<Sql>, props: &str) -> String {
    args.push(Sql::Text(json_path(f.key.strip_prefix(PERSON).unwrap_or(&f.key))));
    let p = format!("json_extract({props}, ?{})", args.len());
    let mut arg = |v: Sql| {
        args.push(v);
        format!("?{}", args.len())
    };
    let like = |s: &str| format!("%{}%", s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
    match f.op.as_str() {
        "is_not" => format!("COALESCE(CAST({p} AS TEXT),'') <> {}", arg(Sql::Text(f.value.clone()))),
        "contains" => format!("CAST({p} AS TEXT) LIKE {} ESCAPE '\\'", arg(Sql::Text(like(&f.value)))),
        "not_contains" => format!("COALESCE(CAST({p} AS TEXT),'') NOT LIKE {} ESCAPE '\\'", arg(Sql::Text(like(&f.value)))),
        "gt" => format!("CAST({p} AS REAL) > {}", arg(Sql::Real(f.value.parse().unwrap_or(f64::MAX)))),
        "lt" => format!("CAST({p} AS REAL) < {}", arg(Sql::Real(f.value.parse().unwrap_or(f64::MIN)))),
        "set" => format!("{p} IS NOT NULL"),
        "not_set" => format!("{p} IS NULL"),
        _ => format!("CAST({p} AS TEXT) = {}", arg(Sql::Text(f.value.clone()))),
    }
}

/// A filter or split on this asks about the person, not the event: `person.plan`.
pub const PERSON: &str = "person.";

/// Everyone in a project, or everyone a filter on their properties fits.
pub fn people_filter(c: &Connection, project: &str, f: Option<&Filter>) -> rusqlite::Result<HashSet<String>> {
    let mut args = vec![Sql::Text(project.into())];
    let test = f.map(|f| format!(" AND {}", filter_sql(f, &mut args, "props"))).unwrap_or_default();
    c.prepare(&format!("SELECT id FROM people WHERE project=?1{test}"))?.query_map(rusqlite::params_from_iter(args), |r| r.get(0))?.collect()
}

/// What to split by, for any event: its own property, or its person's.
struct Split<'a> {
    key: &'a str,
    people: HashMap<String, String>,
}
impl<'a> Split<'a> {
    fn new(c: &Connection, project: &str, key: &'a str) -> rusqlite::Result<Split<'a>> {
        let people = match key.strip_prefix(PERSON) {
            Some(k) => c.prepare("SELECT id, json_extract(props, ?2) FROM people WHERE project=?1 AND json_extract(props, ?2) IS NOT NULL")?
                .query_map(rusqlite::params![project, json_path(k)], |r| Ok((r.get(0)?, r.get::<_, Sql>(1)?)))?
                .map(|r| r.map(|(id, v)| (id, match v { Sql::Text(t) => t, Sql::Integer(n) => n.to_string(), Sql::Real(n) => n.to_string(), _ => String::new() }))).collect::<rusqlite::Result<_>>()?,
            None => HashMap::new(),
        };
        Ok(Split { key, people })
    }
    fn of(&self, x: &Row) -> String {
        if self.key.is_empty() {
            return String::new();
        }
        let v = if self.key.starts_with(PERSON) { self.people.get(&x.person).cloned().unwrap_or_default() } else {
            text(&serde_json::from_str::<Value>(&x.props).unwrap_or_default()[self.key])
        };
        if v.is_empty() { "(none)".into() } else { v }
    }
}

/// Rows for any of the steps, oldest first. An identified person's earlier anonymous
/// events count as theirs. The flag says the cap was reached.
pub fn rows(c: &Connection, project: &str, steps: &[Step], filters: &[Filter], r: &Range) -> rusqlite::Result<(Vec<Row>, bool)> {
    let mut args = vec![Sql::Text(project.into()), Sql::Integer(r.from), Sql::Integer(r.to)];
    let mut sql = String::from("SELECT e.ts, e.event, COALESCE(a.person, e.person), e.session, e.props FROM events e LEFT JOIN aliases a ON a.project=e.project AND a.anon=e.person WHERE e.project=?1 AND e.ts>=?2 AND e.ts<?3");
    if !steps.is_empty() && steps.iter().all(|s| !s.event.is_empty()) {
        let names: Vec<String> = steps.iter().map(|s| { args.push(Sql::Text(s.event.clone())); format!("?{}", args.len()) }).collect();
        sql += &format!(" AND e.event IN ({})", names.join(","));
    }
    for f in filters.iter().filter(|f| !f.key.is_empty()) {
        sql += " AND ";
        if f.key == super::cohorts::KEY {
            let who = super::cohorts::members(c, project, &f.value)?;
            args.push(Sql::Text(serde_json::to_string(&*who).unwrap_or_else(|_| "[]".into())));
            let not = if f.op == "is_not" { "NOT " } else { "" };
            sql += &format!("COALESCE(a.person, e.person) {not}IN (SELECT value FROM json_each(?{}))", args.len());
        } else if f.key.starts_with(PERSON) {
            let test = filter_sql(f, &mut args, "w.props");
            sql += &format!("EXISTS(SELECT 1 FROM people w WHERE w.project=e.project AND w.id=COALESCE(a.person, e.person) AND {test})");
        } else {
            sql += &filter_sql(f, &mut args, "e.props");
        }
    }
    sql += &format!(" ORDER BY e.ts, e.id LIMIT {}", MAX_ROWS + 1);
    let mut q = c.prepare(&sql)?;
    let mut out: Vec<Row> = q.query_map(rusqlite::params_from_iter(args), |r| Ok(Row { ts: r.get(0)?, event: r.get(1)?, person: r.get(2)?, session: r.get(3)?, props: r.get(4)? }))?.collect::<rusqlite::Result<_>>()?;
    let partial = out.len() > MAX_ROWS;
    out.truncate(MAX_ROWS);
    Ok((out, partial))
}

fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        v => v.to_string(),
    }
}

impl Step {
    fn plain(&self) -> bool {
        self.filters.iter().all(|f| f.key.is_empty())
    }
    pub fn hit(&self, r: &Row) -> bool {
        if !self.event.is_empty() && self.event != r.event {
            return false;
        }
        if self.plain() {
            return true;
        }
        let p: Value = serde_json::from_str(&r.props).unwrap_or_default();
        self.filters.iter().filter(|f| !f.key.is_empty()).all(|f| {
            let (v, has) = (text(&p[&f.key]), !p[&f.key].is_null());
            let (n, w) = (v.parse::<f64>().ok(), f.value.parse::<f64>().ok());
            match f.op.as_str() {
                "is_not" => v != f.value,
                "contains" => has && v.to_lowercase().contains(&f.value.to_lowercase()),
                "not_contains" => !v.to_lowercase().contains(&f.value.to_lowercase()),
                "gt" => n.zip(w).is_some_and(|(a, b)| a > b),
                "lt" => n.zip(w).is_some_and(|(a, b)| a < b),
                "set" => has,
                "not_set" => !has,
                _ => has && v == f.value,
            }
        })
    }
    /// A step looks at one event, so it can't ask about the person who did it.
    pub fn about_people(&self) -> bool {
        self.filters.iter().any(|f| f.key == super::cohorts::KEY || f.key.starts_with(PERSON))
    }
    pub fn name(&self) -> String {
        if !self.label.is_empty() { self.label.clone() } else if self.event.is_empty() { "Any event".into() } else { self.event.clone() }
    }
}

pub fn run(c: &Connection, project: &str, tz: Tz, q: &Query, now: i64) -> rusqlite::Result<Value> {
    let r = q.range(tz, now);
    let mut q = q.clone();
    if q.steps.is_empty() {
        q.steps.push(Step { event: "$pageview".into(), ..Default::default() });
    }
    let mut v = match q.kind.as_str() {
        "funnel" => funnel(c, project, &q, &r)?,
        "retention" => retention(c, project, tz, &q, &r)?,
        "paths" => paths(c, project, &q, &r)?,
        "stickiness" => stickiness(c, project, tz, &q, &r)?,
        "lifecycle" => lifecycle(c, project, tz, &q, &r)?,
        _ => {
            let mut v = trends(c, project, tz, &q, &r)?;
            if q.compare {
                let len = r.to - r.from;
                v["before"] = trends(c, project, tz, &q, &Range { from: r.from - len, to: r.from })?["series"].take();
            }
            v
        }
    };
    v["from"] = json!(r.from);
    v["to"] = json!(r.to);
    Ok(v)
}

#[derive(Default)]
struct Cell {
    n: f64,
    count: f64,
    who: HashSet<String>,
}
impl Cell {
    fn add(&mut self, s: &Step, r: &Row) {
        match s.math.as_str() {
            "people" => { self.who.insert(r.person.clone()); }
            "sessions" => { if !r.session.is_empty() { self.who.insert(r.session.clone()); } }
            "sum" | "average" => {
                let p: Value = serde_json::from_str(&r.props).unwrap_or_default();
                if let Some(x) = p[&s.prop].as_f64().or_else(|| p[&s.prop].as_str().and_then(|t| t.parse().ok())) {
                    self.n += x;
                    self.count += 1.0;
                }
            }
            _ => self.n += 1.0,
        }
    }
    fn get(&self, s: &Step) -> f64 {
        match s.math.as_str() {
            "people" | "sessions" => self.who.len() as f64,
            "average" => if self.count > 0.0 { self.n / self.count } else { 0.0 },
            _ => self.n,
        }
    }
}

fn trends(c: &Connection, project: &str, tz: Tz, q: &Query, r: &Range) -> rusqlite::Result<Value> {
    let (data, partial) = rows(c, project, &q.steps, &q.filters, r)?;
    let by = if ["hour", "week", "month"].contains(&q.interval.as_str()) { q.interval.as_str() } else { "day" };
    let marks = buckets(tz, by, r);
    let at = |ts: i64| marks.partition_point(|m| *m <= ts).saturating_sub(1);
    let mut series = vec![];
    let split = Split::new(c, project, &q.breakdown)?;
    for s in &q.steps {
        let mut groups: BTreeMap<String, (Cell, Vec<Cell>)> = BTreeMap::new();
        for x in data.iter().filter(|x| s.hit(x)) {
            let g = split.of(x);
            let e = groups.entry(g).or_insert_with(|| (Cell::default(), marks.iter().map(|_| Cell::default()).collect()));
            e.0.add(s, x);
            e.1[at(x.ts)].add(s, x);
        }
        if groups.is_empty() {
            groups.insert(String::new(), (Cell::default(), marks.iter().map(|_| Cell::default()).collect()));
        }
        let mut list: Vec<_> = groups.into_iter().map(|(g, (all, cells))| (g, all.get(s), cells.iter().map(|c| c.get(s)).collect::<Vec<_>>())).collect();
        list.sort_by(|a, b| b.1.total_cmp(&a.1));
        for (g, total, data) in list.into_iter().take(if q.breakdown.is_empty() { 1 } else { 12 }) {
            series.push(json!({"name": if g.is_empty() { s.name() } else if q.steps.len() > 1 { format!("{}: {g}", s.name()) } else { g }, "total": total, "data": data}));
        }
    }
    Ok(json!({"interval": by, "at": marks, "series": series, "partial": partial, "n_considered": data.len()}))
}

/// Furthest step each person reached, in order, within the window of their first step.
fn funnel(c: &Connection, project: &str, q: &Query, r: &Range) -> rusqlite::Result<Value> {
    let (data, partial) = rows(c, project, &q.steps, &q.filters, r)?;
    let window = q.window.clamp(1, 365) as i64 * DAY;
    let n = q.steps.len();
    let mut people: HashMap<&str, Vec<&Row>> = HashMap::new();
    for x in &data {
        people.entry(&x.person).or_default().push(x);
    }
    let mut reached = vec![0u64; n];
    let mut waits: Vec<Vec<i64>> = vec![vec![]; n];
    let split = Split::new(c, project, &q.breakdown)?;
    let mut groups: HashMap<String, Vec<u64>> = HashMap::new();
    for ev in people.values() {
        // For each step: when the run now there began, and when it got there. A later
        // start replaces an earlier one, so the last chance to convert is not lost.
        let mut run: Vec<Option<(i64, Vec<i64>)>> = vec![None; n];
        let mut best: Vec<i64> = vec![];
        for x in ev {
            for i in (0..n).rev() {
                if !q.steps[i].hit(x) {
                    continue;
                }
                let next = if i == 0 { Some((x.ts, vec![x.ts])) } else {
                    run[i - 1].as_ref().filter(|(t0, _)| x.ts - t0 <= window).map(|(t0, ts)| (*t0, ts.iter().copied().chain([x.ts]).collect()))
                };
                if let Some(run_) = next {
                    if run_.1.len() > best.len() {
                        best = run_.1.clone();
                    }
                    run[i] = Some(run_);
                }
            }
        }
        // Split by what was true the first time they took the first step.
        if let Some(x) = ev.iter().find(|x| q.steps[0].hit(x)).filter(|_| !q.breakdown.is_empty() && !best.is_empty()) {
            let g = groups.entry(split.of(x)).or_insert_with(|| vec![0; n]);
            g.iter_mut().take(best.len()).for_each(|k| *k += 1);
        }
        for i in 0..best.len() {
            reached[i] += 1;
            if i > 0 {
                waits[i].push(best[i] - best[i - 1]);
            }
        }
    }
    let steps: Vec<Value> = q.steps.iter().enumerate().map(|(i, s)| {
        waits[i].sort_unstable();
        json!({"name": s.name(), "people": reached[i], "median_ms": waits[i].get(waits[i].len() / 2)})
    }).collect();
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by(|a, b| b.1[0].cmp(&a.1[0]).then(a.0.cmp(&b.0)));
    let groups: Vec<Value> = groups.into_iter().take(12).map(|(g, n)| json!({"name": g, "people": n})).collect();
    Ok(json!({"steps": steps, "groups": groups, "partial": partial, "n_considered": data.len()}))
}

/// People by the period they first did step 1, and the later periods they did step 2.
fn retention(c: &Connection, project: &str, tz: Tz, q: &Query, r: &Range) -> rusqlite::Result<Value> {
    let (data, partial) = rows(c, project, &q.steps, &q.filters, r)?;
    let by = if ["week", "month"].contains(&q.interval.as_str()) { q.interval.as_str() } else { "day" };
    let marks = buckets(tz, by, r);
    let at = |ts: i64| marks.partition_point(|m| *m <= ts).saturating_sub(1);
    let (start, back) = (&q.steps[0], q.steps.get(1).unwrap_or(&q.steps[0]));
    let mut first: HashMap<&str, usize> = HashMap::new();
    for x in data.iter().filter(|x| start.hit(x)) {
        first.entry(&x.person).or_insert_with(|| at(x.ts));
    }
    let mut grid = vec![vec![HashSet::new(); marks.len()]; marks.len()];
    for x in data.iter().filter(|x| back.hit(x)) {
        if let Some(f) = first.get(x.person.as_str()) {
            let k = at(x.ts);
            if k > *f {
                grid[*f][k - f].insert(x.person.as_str());
            }
        }
    }
    let cohorts: Vec<Value> = marks.iter().enumerate().map(|(i, m)| {
        let size = first.values().filter(|f| **f == i).count();
        json!({"at": m, "size": size, "back": (0..marks.len() - i).map(|k| if k == 0 { size } else { grid[i][k].len() }).collect::<Vec<_>>()})
    }).collect();
    Ok(json!({"interval": by, "cohorts": cohorts, "partial": partial, "n_considered": data.len()}))
}

/// What people did next in a visit: the busiest links between consecutive steps.
fn paths(c: &Connection, project: &str, q: &Query, r: &Range) -> rusqlite::Result<Value> {
    let (data, partial) = rows(c, project, &q.steps, &q.filters, r)?;
    let mut visits: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for x in &data {
        let p: Value = serde_json::from_str(&x.props).unwrap_or_default();
        let at = if x.event == "$pageview" { text(&p["$pathname"]) } else { x.event.clone() };
        let v = visits.entry(if x.session.is_empty() { &x.person } else { &x.session }).or_default();
        if v.last() != Some(&at) && v.len() < 5 {
            v.push(at);
        }
    }
    let mut links: HashMap<(usize, String, String), u64> = HashMap::new();
    for v in visits.values() {
        for (i, w) in v.windows(2).enumerate() {
            *links.entry((i, w[0].clone(), w[1].clone())).or_default() += 1;
        }
    }
    let mut list: Vec<_> = links.into_iter().collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let links: Vec<Value> = list.into_iter().take(50).map(|((i, a, b), n)| json!({"step": i, "from": a, "to": b, "n": n})).collect();
    Ok(json!({"links": links, "visits": visits.len(), "partial": partial, "n_considered": data.len()}))
}

/// How many people did it on exactly 1, 2, 3... days (or weeks, or months).
fn stickiness(c: &Connection, project: &str, tz: Tz, q: &Query, r: &Range) -> rusqlite::Result<Value> {
    let (data, partial) = rows(c, project, &q.steps, &q.filters, r)?;
    let by = if ["week", "month"].contains(&q.interval.as_str()) { q.interval.as_str() } else { "day" };
    let len = buckets(tz, by, r).len();
    let series: Vec<Value> = q.steps.iter().map(|s| {
        let mut on: HashMap<&str, BTreeSet<i64>> = HashMap::new();
        for x in data.iter().filter(|x| s.hit(x)) {
            on.entry(&x.person).or_default().insert(bucket(tz, by, x.ts));
        }
        let mut n = vec![0u64; len];
        for d in on.values() {
            n[d.len().min(len) - 1] += 1;
        }
        json!({"name": s.name(), "total": on.len(), "data": n})
    }).collect();
    Ok(json!({"interval": by, "series": series, "partial": partial, "n_considered": data.len()}))
}

/// Each period's people: new, still here, back after a gap, and gone since the last.
fn lifecycle(c: &Connection, project: &str, tz: Tz, q: &Query, r: &Range) -> rusqlite::Result<Value> {
    let by = if ["week", "month"].contains(&q.interval.as_str()) { q.interval.as_str() } else { "day" };
    // Someone seen before the range is not new, so all of the past is read.
    let (data, partial) = rows(c, project, &q.steps[..1], &q.filters, &Range { from: 0, to: r.to })?;
    let marks = buckets(tz, by, r);
    let mut on: BTreeMap<i64, HashSet<&str>> = BTreeMap::new();
    for x in data.iter().filter(|x| q.steps[0].hit(x)) {
        on.entry(bucket(tz, by, x.ts)).or_default().insert(&x.person);
    }
    let mut seen: HashSet<&str> = on.range(..marks[0]).flat_map(|(_, p)| p.iter().copied()).collect();
    let empty = HashSet::new();
    let mut prev = on.range(..marks[0]).next_back().filter(|(at, _)| next(tz, by, **at) == marks[0]).map_or(&empty, |(_, p)| p);
    let mut out: [Vec<i64>; 4] = Default::default();
    for m in &marks {
        let cur = on.get(m).unwrap_or(&empty);
        let count = |f: &dyn Fn(&&str) -> bool| cur.iter().filter(|p| f(p)).count() as i64;
        out[0].push(count(&|p| !seen.contains(*p)));
        out[1].push(count(&|p| prev.contains(*p)));
        out[2].push(count(&|p| seen.contains(*p) && !prev.contains(*p)));
        out[3].push(-(prev.difference(cur).count() as i64));
        seen.extend(cur.iter().copied());
        prev = cur;
    }
    let series: Vec<Value> = ["New", "Returning", "Back after a gap", "Gone"].iter().zip(&out).map(|(n, d)| json!({"name": n, "total": d.iter().sum::<i64>(), "data": d})).collect();
    Ok(json!({"interval": by, "at": marks, "series": series, "partial": partial, "n_considered": data.len()}))
}

/// The web overview: headline numbers against the period before, and the top lists.
pub fn web(c: &Connection, project: &str, tz: Tz, q: &Query, now: i64) -> rusqlite::Result<Value> {
    let r = q.range(tz, now);
    let any = [Step { event: "$pageview".into(), ..Default::default() }, Step { event: "$pageleave".into(), ..Default::default() }];
    let len = r.to - r.from;
    let (data, partial) = rows(c, project, &any, &q.filters, &r)?;
    let past = Range { from: r.from - len, to: r.from };
    let (old, _) = rows(c, project, &any, &q.filters, &past)?;
    let (nums, visits) = headline(&data, &spans(c, project, &r)?);
    let mut lists: BTreeMap<&str, HashMap<String, (u64, HashSet<&str>)>> = BTreeMap::new();
    for x in data.iter().filter(|x| x.event == "$pageview") {
        let p: Value = serde_json::from_str(&x.props).unwrap_or_default();
        for (list, key) in [("pages", "$pathname"), ("channels", "$channel"), ("sources", "$referring_domain"), ("countries", "$geoip_country_code"), ("browsers", "$browser"), ("devices", "$device_type"), ("campaigns", "utm_campaign")] {
            let v = text(&p[key]);
            let v = if v == "$direct" { "Direct".to_string() } else { v };
            if !v.is_empty() {
                let e = lists.entry(list).or_default().entry(v).or_default();
                e.0 += 1;
                e.1.insert(&x.person);
            }
        }
    }
    // Where visits began: the page each one opened on.
    for v in visits.values().filter(|v| v.views > 0 && !v.entry.is_empty()) {
        let e = lists.entry("landings").or_default().entry(v.entry.clone()).or_default();
        e.0 += 1;
        e.1.insert(v.who);
    }
    let mut bounced: HashMap<&str, (u64, u64)> = HashMap::new();
    for v in visits.values() {
        let e = bounced.entry(v.entry.as_str()).or_default();
        e.0 += 1;
        e.1 += v.bounced() as u64;
    }
    let lists: BTreeMap<&str, Vec<Value>> = lists.into_iter().map(|(k, m)| {
        let mut l: Vec<_> = m.into_iter().collect();
        l.sort_by(|a, b| b.1.1.len().cmp(&a.1.1.len()).then(b.1.0.cmp(&a.1.0)).then(a.0.cmp(&b.0)));
        (k, l.into_iter().take(20).map(|(name, (views, who))| {
            let bounce = if k == "pages" { bounced.get(name.as_str()).map(|(n, b)| *b as f64 / *n as f64) } else { None };
            json!({"name": name, "people": who.len(), "views": views, "bounce": bounce})
        }).collect())
    }).collect();
    let online: i64 = c.query_row("SELECT COUNT(DISTINCT person) FROM events WHERE project=?1 AND ts>?2", rusqlite::params![project, now - 300_000], |r| r.get(0))?;
    let chart = trends(c, project, tz, &Query { steps: vec![Step { event: "$pageview".into(), math: "people".into(), label: "Visitors".into(), ..Default::default() }], ..q.clone() }, &r)?;
    let before = trends(c, project, tz, &Query { steps: vec![Step { event: "$pageview".into(), math: "people".into(), label: "Visitors before".into(), ..Default::default() }], ..q.clone() }, &Range { from: r.from - len, to: r.from })?;
    Ok(json!({"now": nums, "before": headline(&old, &spans(c, project, &past)?).0, "lists": lists, "chart": chart, "chart_before": before["series"], "online": online, "partial": partial, "n_considered": data.len()}))
}

struct Visit<'a> {
    who: &'a str,
    first: i64,
    last: i64,
    views: u32,
    clicked: bool,
    entry: String,
}
impl Visit<'_> {
    /// One page, no click and under ten seconds.
    fn bounced(&self) -> bool {
        self.views <= 1 && !self.clicked && self.last - self.first < 10_000
    }
}

/// When each session began and ended, by everything it sent, and whether it clicked.
type Spans = HashMap<String, (i64, i64, bool)>;
fn spans(c: &Connection, project: &str, r: &Range) -> rusqlite::Result<Spans> {
    let mut q = c.prepare("SELECT session, MIN(ts), MAX(ts), MAX(event='$autocapture') FROM events WHERE project=?1 AND ts>=?2 AND ts<?3 AND session<>'' GROUP BY session")?;
    let out = q.query_map(rusqlite::params![project, r.from, r.to], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))?.collect();
    out
}

/// `data` is page views and page leaves. A visit is a session that saw a page in the
/// range: one that only left a page opened before it is counted where it began.
fn headline<'a>(data: &'a [Row], spans: &Spans) -> (Value, HashMap<&'a str, Visit<'a>>) {
    let mut v: HashMap<&'a str, Visit<'a>> = HashMap::new();
    let mut who = HashSet::new();
    let mut views = 0u64;
    for x in data {
        let page = x.event == "$pageview";
        if page {
            views += 1;
            who.insert(x.person.as_str());
        }
        let key = if x.session.is_empty() { &x.person } else { &x.session };
        let e = v.entry(key).or_insert_with(|| {
            let (first, last, clicked) = spans.get(&x.session).copied().unwrap_or((x.ts, x.ts, false));
            Visit { who: &x.person, first, last, views: 0, clicked, entry: String::new() }
        });
        e.last = e.last.max(x.ts);
        if page && e.views == 0 {
            e.entry = text(&serde_json::from_str::<Value>(&x.props).unwrap_or_default()["$pathname"]);
        }
        e.views += page as u32;
    }
    v.retain(|_, s| s.views > 0);
    let n = v.len().max(1) as f64;
    let secs = v.values().map(|s| (s.last - s.first) as f64 / 1000.0).sum::<f64>() / n;
    let bounce = v.values().filter(|s| s.bounced()).count() as f64 / n;
    (json!({"people": who.len(), "views": views, "visits": v.len(), "seconds": secs, "bounce": bounce}), v)
}
