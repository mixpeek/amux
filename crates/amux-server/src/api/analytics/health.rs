//! What went wrong for visitors, how fast pages were, and what people said when asked:
//! errors grouped into problems, web vitals, and survey answers.

use super::query::{rows, Filter, Range, Step};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const ERROR: &str = "$exception";
pub const VITALS: &str = "$web_vitals";

fn step(event: &str) -> Step {
    Step { event: event.into(), ..Default::default() }
}
fn is(key: &str, value: &str) -> Filter {
    Filter { key: key.into(), op: "is".into(), value: value.into() }
}

/// What makes two errors the same problem: the type and where it happened, or its words
/// with numbers and ids taken out when nothing says where.
pub fn print_of(p: &Value) -> String {
    if let Some(f) = p["$exception_fingerprint"].as_str().filter(|f| !f.is_empty()) {
        return f.chars().take(100).collect();
    }
    let e = &p["$exception_list"][0];
    let kind = e["type"].as_str().or(p["$exception_type"].as_str()).unwrap_or("Error");
    let words = e["value"].as_str().or(p["$exception_message"].as_str()).unwrap_or("");
    // The last frame is where it was thrown. A build's hash in a file name is not the place.
    let spot = e["stacktrace"]["frames"].as_array().and_then(|f| f.iter().rev().find(|f| f["in_app"] != json!(false))).map(|f| {
        let file = f["filename"].as_str().unwrap_or("").split(['?', '#']).next().unwrap_or("").rsplit('/').next().unwrap_or("");
        format!("{}:{}", file.split(['-', '.']).next().unwrap_or(""), f["function"].as_str().unwrap_or(""))
    }).filter(|s| s.len() > 2);
    let plain = |s: &str| s.split_whitespace().map(|w| if w.chars().any(|c| c.is_ascii_digit()) { "#" } else { w }).collect::<Vec<_>>().join(" ");
    hex::encode(&Sha1::digest(format!("{kind}|{}", spot.unwrap_or_else(|| plain(words))))[..8])
}

/// Problems, the ones that hit most people first. One marked fixed comes back by itself
/// when it happens again.
pub fn errors(c: &Connection, project: &str, r: &Range) -> rusqlite::Result<Value> {
    let fixed: HashMap<String, i64> = c.prepare("SELECT json_extract(body,'$.print'), updated FROM saved WHERE project=?1 AND kind='fixed'")?.query_map([project], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let (data, partial) = rows(c, project, &[step(ERROR)], &[], r)?;
    struct Group { n: u64, who: HashSet<String>, first: i64, last: i64, last_session: String, pages: BTreeMap<String, u64>, sample: Value }
    let mut all: HashMap<String, Group> = HashMap::new();
    for x in &data {
        let p: Value = serde_json::from_str(&x.props).unwrap_or_default();
        let g = all.entry(print_of(&p)).or_insert_with(|| Group { n: 0, who: HashSet::new(), first: x.ts, last: x.ts, last_session: String::new(), pages: BTreeMap::new(), sample: Value::Null });
        g.n += 1;
        g.who.insert(x.person.clone());
        g.last = x.ts;
        g.last_session = x.session.clone();
        *g.pages.entry(p["$pathname"].as_str().unwrap_or("").into()).or_default() += 1;
        g.sample = p;
    }
    let mut list: Vec<(String, Group)> = all.into_iter().collect();
    list.sort_by(|a, b| b.1.who.len().cmp(&a.1.who.len()).then(b.1.last.cmp(&a.1.last)));
    list.truncate(200);
    Ok(json!({"errors": list.iter().map(|(k, g)| {
        let e = &g.sample["$exception_list"][0];
        let mut pages: Vec<_> = g.pages.iter().collect();
        pages.sort_by(|a, b| b.1.cmp(a.1));
        let done = fixed.get(k).copied();
        json!({"print": k, "type": e["type"].as_str().or(g.sample["$exception_type"].as_str()).unwrap_or("Error"), "message": e["value"].as_str().or(g.sample["$exception_message"].as_str()).unwrap_or(""),
            "n": g.n, "people": g.who.len(), "first": g.first, "last": g.last, "session": g.last_session, "pages": pages.iter().take(5).map(|(p, n)| json!([p, n])).collect::<Vec<_>>(),
            "frames": e["stacktrace"]["frames"], "browser": g.sample["$browser"], "state": match done { Some(t) if g.last > t => "back", Some(_) => "fixed", None => "open" }})
    }).collect::<Vec<_>>(), "partial": partial, "measured": true, "n_considered": data.len()}))
}

/// Google's limits: at or under the first is good, over the second is poor.
const LIMITS: &[(&str, f64, f64)] = &[("LCP", 2500.0, 4000.0), ("INP", 200.0, 500.0), ("CLS", 0.1, 0.25), ("FCP", 1800.0, 3000.0), ("TTFB", 800.0, 1800.0)];

/// Page speed as three in four visits had it or better (Google's measure), overall and by page.
pub fn vitals(c: &Connection, project: &str, r: &Range) -> rusqlite::Result<Value> {
    let (data, partial) = rows(c, project, &[step(VITALS)], &[], r)?;
    let mut all: BTreeMap<(String, &str), Vec<f64>> = BTreeMap::new();
    for x in &data {
        let p: Value = serde_json::from_str(&x.props).unwrap_or_default();
        for &(k, ..) in LIMITS {
            if let Some(v) = p[format!("$web_vitals_{k}_value")].as_f64().filter(|v| v.is_finite() && *v >= 0.0) {
                for page in [String::new(), p["$pathname"].as_str().unwrap_or("").to_string()] {
                    all.entry((page, k)).or_default().push(v);
                }
            }
        }
    }
    let p75 = |v: &mut Vec<f64>| { v.sort_by(f64::total_cmp); v[(v.len() * 3).div_ceil(4) - 1] };
    let mut pages: BTreeMap<String, Value> = BTreeMap::new();
    for ((page, k), mut v) in all {
        let (_, good, poor) = LIMITS.iter().find(|l| l.0 == k).copied().unwrap_or(("", 0.0, 0.0));
        let x = p75(&mut v);
        pages.entry(page).or_insert_with(|| json!({}))[k] = json!({"p75": x, "n": v.len(), "is": if x <= good { "good" } else if x <= poor { "fair" } else { "poor" }});
    }
    let whole = pages.remove("").unwrap_or(json!({}));
    let mut list: Vec<(String, Value)> = pages.into_iter().collect();
    let seen = |v: &Value| v.as_object().map_or(0, |o| o.values().filter_map(|x| x["n"].as_u64()).max().unwrap_or(0));
    list.sort_by_key(|(_, v)| std::cmp::Reverse(seen(v)));
    Ok(json!({"all": whole, "pages": list.iter().take(50).map(|(p, v)| json!({"path": p, "views": seen(v), "is": v})).collect::<Vec<_>>(), "partial": partial, "measured": !data.is_empty(), "n_considered": data.len()}))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Question {
    /// rating | choice | many | text
    pub kind: String,
    pub ask: String,
    pub choices: Vec<String>,
    /// Words at each end of a rating.
    pub low: String,
    pub high: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Survey {
    pub name: String,
    pub on: bool,
    pub questions: Vec<Question>,
    pub thanks: String,
    /// Only on pages whose path contains this.
    pub path: String,
    /// Only after this event in the visit.
    pub after: String,
    /// Seconds on the page first.
    pub delay: u32,
    /// Of the people who qualify, how many in a hundred are asked.
    pub percent: f64,
    /// phone | desktop, or empty for both.
    pub device: String,
    /// Days before the same person is asked anything again.
    pub wait_days: u32,
}
impl Survey {
    pub fn problem(&self) -> Option<&'static str> {
        if self.name.trim().is_empty() {
            return Some("Give the survey a name.");
        }
        if self.questions.is_empty() || self.questions.len() > 10 {
            return Some("Ask 1 to 10 questions.");
        }
        if !(0.0..=100.0).contains(&self.percent) {
            return Some("Ask 0 to 100 percent of people.");
        }
        self.questions.iter().find_map(|q| {
            if q.ask.trim().is_empty() { Some("Write each question.") }
            else if ["choice", "many"].contains(&q.kind.as_str()) { (!(2..=12).contains(&q.choices.len())).then_some("Give 2 to 12 choices.") }
            else if ["rating", "text"].contains(&q.kind.as_str()) { None }
            else { Some("A question is a rating, one choice, many choices or text.") }
        })
    }
}

/// The surveys a page may show: what to ask and when, nothing else.
pub fn live(c: &Connection, project: &str) -> rusqlite::Result<Vec<Value>> {
    let list: Vec<(String, String)> = c.prepare("SELECT id,body FROM saved WHERE project=?1 AND kind='survey' AND json_extract(body,'$.on')=1")?.query_map([project], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(list.into_iter().filter_map(|(id, b)| {
        let mut v = serde_json::to_value(serde_json::from_str::<Survey>(&b).ok()?).ok()?;
        v["id"] = json!(id);
        Some(v)
    }).collect())
}

pub fn answers(c: &Connection, project: &str, id: &str, s: &Survey, r: &Range) -> rusqlite::Result<Value> {
    let (data, partial) = rows(c, project, &[step("survey shown"), step("survey sent"), step("survey dismissed")], &[is("$survey_id", id)], r)?;
    let (mut seen, mut sent, mut shut) = (HashSet::new(), 0u64, 0u64);
    let mut tally: Vec<BTreeMap<String, u64>> = vec![BTreeMap::new(); s.questions.len()];
    let mut words: Vec<Vec<Value>> = vec![vec![]; s.questions.len()];
    for x in &data {
        match x.event.as_str() {
            "survey shown" => { seen.insert(&x.person); }
            "survey dismissed" => shut += 1,
            _ => {
                sent += 1;
                let p: Value = serde_json::from_str(&x.props).unwrap_or_default();
                for (i, q) in s.questions.iter().enumerate() {
                    let a = &p[if i == 0 { "$survey_response".to_string() } else { format!("$survey_response_{i}") }];
                    if q.kind == "text" {
                        if let Some(t) = a.as_str().filter(|t| !t.trim().is_empty()) {
                            words[i].push(json!({"text": t.chars().take(2000).collect::<String>(), "person": x.person, "ts": x.ts, "page": p["$pathname"]}));
                        }
                        continue;
                    }
                    let one = |v: &Value| v.as_str().map(str::to_string).or_else(|| v.as_i64().map(|n| n.to_string()));
                    for t in a.as_array().map_or_else(|| one(a).into_iter().collect::<Vec<_>>(), |l| l.iter().filter_map(one).collect()) {
                        *tally[i].entry(t.chars().take(200).collect()).or_default() += 1;
                    }
                }
            }
        }
    }
    let qs: Vec<Value> = s.questions.iter().enumerate().map(|(i, q)| {
        let n: u64 = tally[i].values().sum();
        words[i].reverse();
        // A 0 to 10 rating is a Net Promoter question: 9 and 10, less 0 to 6.
        let nps = (q.kind == "rating" && n > 0).then(|| tally[i].iter().map(|(k, c)| match k.parse::<i64>() { Ok(9..) => *c as f64, Ok(..=6) => -(*c as f64), _ => 0.0 }).sum::<f64>() * 100.0 / n as f64);
        json!({"ask": q.ask, "kind": q.kind, "n": if q.kind == "text" { words[i].len() as u64 } else { n }, "tally": tally[i], "score": nps, "words": words[i].iter().take(100).collect::<Vec<_>>()})
    }).collect();
    Ok(json!({"shown": seen.len(), "sent": sent, "dismissed": shut, "questions": qs, "partial": partial, "measured": true, "n_considered": data.len()}))
}

/// Mark a problem fixed, or open again.
pub fn set_fixed(c: &Connection, project: &str, print: &str, fixed: bool, now: i64) -> rusqlite::Result<()> {
    c.execute("DELETE FROM saved WHERE project=?1 AND kind='fixed' AND json_extract(body,'$.print')=?2", params![project, print])?;
    if fixed {
        c.execute("INSERT INTO saved(id,project,kind,updated,body) VALUES(?1,?2,'fixed',?3,?4)", params![super::new_id(12), project, now, json!({"print": print}).to_string()])?;
    }
    Ok(())
}
