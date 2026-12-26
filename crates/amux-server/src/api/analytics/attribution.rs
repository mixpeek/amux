//! Which channel, campaign or message brought the people who did what you wanted.
//!
//! A touch is a page view that came from outside (`channel::stamp`). A conversion is a
//! goal event. Credit goes to the touches a person had in the window before it. Direct is
//! left out unless it is all there was, as Google Analytics does. Weights are PostHog's:
//! time decay halves every quarter of the window; position is 40/20/40.

use super::query::{rows, Filter, Range, Step};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

const DAY: i64 = 86_400_000;
pub const MODELS: &[&str] = &["last", "first", "linear", "decay", "position"];

/// Something you want people to do. `value` is what one is worth, or `value_prop` names
/// the property that says (an order's amount).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Goal {
    pub name: String,
    pub step: Step,
    pub value: f64,
    pub value_prop: String,
}
impl Goal {
    pub fn problem(&self) -> Option<&'static str> {
        if self.name.trim().is_empty() {
            Some("Give the goal a name.")
        } else if self.step.event.is_empty() {
            Some("Pick the event that counts.")
        } else if !self.value.is_finite() || self.value < 0.0 {
            Some("A goal's value is zero or more.")
        } else {
            None
        }
    }
    fn worth(&self, p: &Value) -> f64 {
        if self.value_prop.is_empty() {
            return self.value;
        }
        let v = &p[&self.value_prop];
        v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())).filter(|n: &f64| n.is_finite()).unwrap_or(0.0)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Ask {
    /// Goal ids. Empty is every goal.
    pub goals: Vec<String>,
    pub model: String,
    /// channel | source | campaign | content | link | page
    pub by: String,
    /// Days before a conversion a touch still counts.
    pub window: u32,
    pub days: u32,
    pub from: String,
    pub to: String,
    pub filters: Vec<Filter>,
}

/// How a conversion's credit splits over `at` (touch times, oldest first).
pub fn weights(model: &str, at: &[i64], when: i64, window_ms: i64) -> Vec<f64> {
    let n = at.len();
    if n == 0 {
        return vec![];
    }
    let one = |i: usize| (0..n).map(|j| f64::from(u8::from(i == j))).collect::<Vec<_>>();
    let raw: Vec<f64> = match model {
        "first" => one(0),
        "linear" => vec![1.0; n],
        "decay" => {
            let half = (window_ms / 4).max(DAY) as f64;
            at.iter().map(|t| 0.5f64.powf((when - t).max(0) as f64 / half)).collect()
        }
        "position" => match n {
            1 => vec![1.0],
            2 => vec![0.5, 0.5],
            _ => (0..n).map(|i| if i == 0 || i == n - 1 { 0.4 } else { 0.2 / (n - 2) as f64 }).collect(),
        },
        _ => one(n - 1),
    };
    let sum: f64 = raw.iter().sum();
    raw.into_iter().map(|w| w / sum).collect()
}

struct Touch {
    ts: i64,
    channel: String,
    key: String,
}

#[derive(Default)]
struct Line {
    visitors: HashSet<String>,
    visits: HashSet<String>,
    credit: f64,
    value: f64,
}

fn key_of(by: &str, p: &Value) -> String {
    let k = match by { "source" => "$source", "campaign" => "$campaign", "content" => "utm_content", "link" => "$link_ref", "page" => "$pathname", _ => "$channel" };
    p[k].as_str().filter(|s| !s.is_empty()).unwrap_or("(none)").to_string()
}

pub fn report(c: &Connection, project: &str, goals: &[Goal], q: &Ask, r: &Range) -> rusqlite::Result<Value> {
    let model = if MODELS.contains(&q.model.as_str()) { q.model.as_str() } else { "last" };
    let window = i64::from(if q.window == 0 { 90 } else { q.window.min(365) }) * DAY;
    let came = Step { event: "$pageview".into(), filters: vec![Filter { key: "$channel".into(), op: "set".into(), value: String::new() }], ..Default::default() };
    let mut only = came.filters.clone();
    only.extend(q.filters.iter().cloned());
    let (views, cut) = rows(c, project, &[Step { filters: vec![], ..came }], &only, &Range { from: r.from - window, to: r.to })?;
    let mut touches: HashMap<&str, Vec<Touch>> = HashMap::new();
    let mut lines: BTreeMap<String, Line> = BTreeMap::new();
    for x in &views {
        let p: Value = serde_json::from_str(&x.props).unwrap_or_default();
        let (key, channel) = (key_of(&q.by, &p), key_of("channel", &p));
        if x.ts >= r.from {
            let l = lines.entry(key.clone()).or_default();
            l.visitors.insert(x.person.clone());
            l.visits.insert(if x.session.is_empty() { x.person.clone() } else { x.session.clone() });
        }
        touches.entry(&x.person).or_default().push(Touch { ts: x.ts, channel, key });
    }
    let (mut each, mut paths, mut waits) = (vec![], HashMap::<Vec<String>, (u64, f64)>::new(), vec![]);
    let (mut total, mut worth, mut unknown, mut partial) = (0u64, 0.0, 0u64, cut);
    for g in goals {
        let (done, cut) = rows(c, project, std::slice::from_ref(&g.step), &[], r)?;
        partial |= cut;
        let (mut n, mut v) = (0u64, 0.0);
        let mut who = HashSet::new();
        for x in done.iter().filter(|x| g.step.hit(x)) {
            let value = g.worth(&serde_json::from_str(&x.props).unwrap_or_default());
            n += 1;
            v += value;
            who.insert(x.person.as_str());
            let before: Vec<&Touch> = touches.get(x.person.as_str()).into_iter().flatten().filter(|t| t.ts <= x.ts && x.ts - t.ts <= window).collect();
            let real: Vec<&Touch> = before.iter().copied().filter(|t| t.channel != "Direct").collect();
            let used = if real.is_empty() { before } else { real };
            if used.is_empty() {
                // Done by a server, or by somebody whose arrival was never seen.
                unknown += 1;
                let l = lines.entry("(not known)".into()).or_default();
                l.credit += 1.0;
                l.value += value;
                continue;
            }
            let at: Vec<i64> = used.iter().map(|t| t.ts).collect();
            for (t, w) in used.iter().zip(weights(model, &at, x.ts, window)) {
                let l = lines.entry(t.key.clone()).or_default();
                l.credit += w;
                l.value += w * value;
            }
            waits.push(x.ts - at[0]);
            let mut path: Vec<String> = vec![];
            for t in &used {
                if path.last() != Some(&t.channel) && path.len() < 6 {
                    path.push(t.channel.clone());
                }
            }
            let e = paths.entry(path).or_default();
            e.0 += 1;
            e.1 += value;
        }
        total += n;
        worth += v;
        each.push(json!({"name": g.name, "done": n, "people": who.len(), "value": v}));
    }
    let mut list: Vec<(String, Line)> = lines.into_iter().collect();
    list.sort_by(|a, b| b.1.credit.total_cmp(&a.1.credit).then(b.1.visitors.len().cmp(&a.1.visitors.len())).then(a.0.cmp(&b.0)));
    list.truncate(200);
    let mut paths: Vec<_> = paths.into_iter().collect();
    paths.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(&b.0)));
    waits.sort_unstable();
    Ok(json!({"model": model, "window": window / DAY, "goals": each, "done": total, "value": worth, "not_known": unknown, "median_ms": waits.get(waits.len() / 2),
        "rows": list.iter().map(|(k, l)| json!({"name": k, "people": l.visitors.len(), "visits": l.visits.len(), "done": l.credit, "value": l.value,
            "rate": if l.visitors.is_empty() { Value::Null } else { json!(l.credit / l.visitors.len() as f64) }})).collect::<Vec<_>>(),
        "paths": paths.iter().take(20).map(|(p, (n, v))| json!({"path": p, "n": n, "value": v})).collect::<Vec<_>>(),
        "partial": partial, "measured": true, "n_considered": views.len() as u64 + total}))
}

/// People who came by a tracked link, and how many of them then reached a goal, per
/// `$campaign` (a sequence), `$link` (one link) or `step` (a sequence and its step).
pub fn by_link(c: &Connection, project: &str, goals: &[Goal], by: &str, r: &Range) -> rusqlite::Result<HashMap<String, (HashSet<String>, HashSet<String>, f64)>> {
    let (views, _) = rows(c, project, &[Step { event: "$pageview".into(), ..Default::default() }], &[Filter { key: "$link".into(), op: "set".into(), value: String::new() }], r)?;
    let mut out: HashMap<String, (HashSet<String>, HashSet<String>, f64)> = HashMap::new();
    let mut from: HashMap<&str, Vec<(i64, String)>> = HashMap::new();
    for x in &views {
        let p: Value = serde_json::from_str(&x.props).unwrap_or_default();
        let t = |k: &str| p[k].as_str().unwrap_or("").to_string();
        let k = if by == "step" { format!("{}/{}", t("$campaign"), t("utm_content")) } else { t(by) };
        out.entry(k.clone()).or_default().0.insert(x.person.clone());
        from.entry(&x.person).or_default().push((x.ts, k));
    }
    for g in goals {
        for x in rows(c, project, std::slice::from_ref(&g.step), &[], r)?.0.iter().filter(|x| g.step.hit(x)) {
            // The last link they came by before it gets the whole of it.
            if let Some((_, k)) = from.get(x.person.as_str()).and_then(|l| l.iter().rev().find(|(t, _)| *t <= x.ts)) {
                if let Some(e) = out.get_mut(k) {
                    e.1.insert(x.person.clone());
                    e.2 += g.worth(&serde_json::from_str(&x.props).unwrap_or_default());
                }
            }
        }
    }
    Ok(out)
}
