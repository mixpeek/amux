//! Groups of people: everyone who did something, did not, has a property, or is on a
//! list. A cohort works anywhere a filter does (key `$cohort`), and in a flag's groups.

use super::query::{people_filter, rows, Filter, Range, Step};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

pub const KEY: &str = "$cohort";
const DAY: i64 = 86_400_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Rule {
    /// did | did_not | is
    pub kind: String,
    /// What they did, for `did` and `did_not`.
    pub step: Step,
    /// At least this many times. 0 and 1 are the same.
    pub times: u32,
    /// In the last this many days.
    pub days: u32,
    /// What is true of the person, for `is`.
    pub filter: Filter,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Cohort {
    pub name: String,
    /// Match any rule instead of every one.
    pub any: bool,
    pub rules: Vec<Rule>,
    /// Always in it: ids, or emails.
    pub people: Vec<String>,
}
impl Cohort {
    pub fn problem(&self) -> Option<&'static str> {
        if self.name.trim().is_empty() {
            return Some("Give the group a name.");
        }
        if self.rules.is_empty() && self.people.is_empty() {
            return Some("Add a rule, or list the people.");
        }
        if self.rules.len() > 10 || self.people.len() > 10_000 {
            return Some("Use at most 10 rules and 10,000 listed people.");
        }
        self.rules.iter().find_map(|r| match r.kind.as_str() {
            "did" | "did_not" if r.step.event.is_empty() => Some("Pick the event."),
            "is" if r.filter.key.is_empty() => Some("Pick the property."),
            "is" if r.filter.key == KEY => Some("A group can't be made from another group."),
            "did" | "did_not" | "is" => None,
            _ => Some("A rule is did, did not, or is."),
        })
    }
}

fn did(c: &Connection, project: &str, r: &Rule, now: i64) -> rusqlite::Result<HashSet<String>> {
    let (list, _) = rows(c, project, std::slice::from_ref(&r.step), &[], &Range { from: now - i64::from(r.days.clamp(1, 3650)) * DAY, to: now + DAY })?;
    let mut n: HashMap<&str, u32> = HashMap::new();
    for x in list.iter().filter(|x| r.step.hit(x)) {
        *n.entry(&x.person).or_default() += 1;
    }
    Ok(n.into_iter().filter(|(_, k)| *k >= r.times.max(1)).map(|(p, _)| p.to_string()).collect())
}

pub fn who(c: &Connection, project: &str, g: &Cohort, now: i64) -> rusqlite::Result<HashSet<String>> {
    let mut all: Option<HashSet<String>> = None;
    for r in &g.rules {
        let set = match r.kind.as_str() {
            "did" => did(c, project, r, now)?,
            "did_not" => {
                let not = did(c, project, r, now)?;
                people_filter(c, project, None)?.into_iter().filter(|p| !not.contains(p)).collect()
            }
            _ => people_filter(c, project, Some(&r.filter))?,
        };
        all = Some(match all {
            None => set,
            Some(a) if g.any => a.union(&set).cloned().collect(),
            Some(a) => a.intersection(&set).cloned().collect(),
        });
    }
    let mut all = all.unwrap_or_default();
    for p in &g.people {
        let id: Option<String> = c.query_row("SELECT id FROM people WHERE project=?1 AND (id=?2 OR lower(json_extract(props,'$.email'))=lower(?2)) LIMIT 1", params![project, p], |r| r.get(0)).optional()?;
        all.insert(id.unwrap_or_else(|| p.clone()));
    }
    Ok(all)
}

type Kept = HashMap<(String, String), (i64, Arc<HashSet<String>>)>;
/// Who is in cohort `id`. Worked out at most once a minute: a flag asks on every page.
pub fn members(c: &Connection, project: &str, id: &str) -> rusqlite::Result<Arc<HashSet<String>>> {
    static KEPT: Mutex<Option<Kept>> = Mutex::new(None);
    let (now, k) = (super::now_ms(), (project.to_string(), id.to_string()));
    if let Some((_, s)) = KEPT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&k)).filter(|(t, _)| now - t < 60_000) {
        return Ok(s.clone());
    }
    let body: Option<String> = c.query_row("SELECT body FROM saved WHERE id=?1 AND project=?2 AND kind='cohort'", params![id, project], |r| r.get(0)).optional()?;
    // A deleted group has nobody in it, so a flag for it goes off, not on for everyone.
    let set = Arc::new(match body.and_then(|b| serde_json::from_str::<Cohort>(&b).ok()) { Some(g) => who(c, project, &g, now)?, None => HashSet::new() });
    let mut g = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(HashMap::new);
    m.retain(|_, (t, _)| now - *t < 60_000);
    m.insert(k, (now, set.clone()));
    Ok(set)
}
