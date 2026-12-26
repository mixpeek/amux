//! Feature flags: which version of something a person gets. A person's place in a
//! rollout comes from a hash of the flag and their id, so it is the same on every
//! device and server, and raising a percentage only ever adds people.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};

use super::query::{Filter, Step};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Group {
    pub filters: Vec<Filter>,
    pub percent: f64,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Variant {
    pub key: String,
    pub percent: f64,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Flag {
    pub key: String,
    pub about: String,
    pub on: bool,
    /// Someone in any group gets the flag.
    pub groups: Vec<Group>,
    /// None makes it on or off.
    pub variants: Vec<Variant>,
    /// Sent with the flag.
    pub payload: Value,
    /// Set when the flag is an A/B test: what counts as a win.
    pub test: Option<Test>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Test {
    pub goal: Step,
    /// Watched beside the goal.
    pub more: Vec<Step>,
    /// The smallest change worth finding, as a share of the rate now.
    pub mde: f64,
}

impl Flag {
    pub fn problem(&self) -> Option<&'static str> {
        if self.key.is_empty() || self.key.len() > 200 || !self.key.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
            return Some("A flag key uses letters, numbers, dashes, dots and underscores.");
        }
        if self.groups.iter().any(|g| !(0.0..=100.0).contains(&g.percent)) {
            return Some("A rollout is 0 to 100 percent.");
        }
        if !self.variants.is_empty() && (self.variants.iter().any(|v| v.key.is_empty() || v.percent < 0.0) || (self.variants.iter().map(|v| v.percent).sum::<f64>() - 100.0).abs() > 0.01) {
            return Some("Each version needs a key, and together they add up to 100 percent.");
        }
        None
    }
}

/// 0 to 1, evenly spread, always the same for one flag and person.
fn place(key: &str, person: &str, salt: &str) -> f64 {
    let h = hex::encode(Sha1::digest(format!("{key}.{person}{salt}")));
    u64::from_str_radix(&h[..15], 16).unwrap_or(0) as f64 / 0xfff_ffff_ffff_ffffu64 as f64
}

fn matches(f: &Filter, p: &Map<String, Value>) -> bool {
    let v = p.get(&f.key).filter(|v| !v.is_null()).map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string));
    let num = |s: &str| s.parse::<f64>().ok();
    match (f.op.as_str(), v) {
        ("not_set", v) => v.is_none(),
        ("is_not", v) => v.as_deref() != Some(f.value.as_str()),
        ("not_contains", v) => !v.unwrap_or_default().to_lowercase().contains(&f.value.to_lowercase()),
        (_, None) => false,
        ("set", _) => true,
        ("contains", Some(v)) => v.to_lowercase().contains(&f.value.to_lowercase()),
        ("gt", Some(v)) => num(&v).zip(num(&f.value)).is_some_and(|(a, b)| a > b),
        ("lt", Some(v)) => num(&v).zip(num(&f.value)).is_some_and(|(a, b)| a < b),
        (_, Some(v)) => v == f.value,
    }
}

/// `false`, `true`, or the version's key.
pub fn value(f: &Flag, person: &str, props: &Map<String, Value>, in_group: &dyn Fn(&str) -> bool) -> Value {
    let here = place(&f.key, person, "") * 100.0;
    if !f.on || !f.groups.iter().any(|g| here <= g.percent && g.percent > 0.0 && g.filters.iter().filter(|x| !x.key.is_empty()).all(|x| if x.key == super::cohorts::KEY { in_group(&x.value) != (x.op == "is_not") } else { matches(x, props) })) {
        return json!(false);
    }
    let (at, mut sum) = (place(&f.key, person, "variant") * 100.0, 0.0);
    for v in &f.variants {
        sum += v.percent;
        if at < sum {
            return json!(v.key);
        }
    }
    f.variants.last().map_or(json!(true), |v| json!(v.key))
}

/// Every flag's value for one person, in the shapes PostHog's libraries read.
pub fn answer(c: &Connection, project: &str, person: &str, given: &Value) -> rusqlite::Result<Value> {
    let stored: Option<String> = c.query_row("SELECT p.props FROM people p WHERE p.project=?1 AND p.id=COALESCE((SELECT person FROM aliases WHERE project=?1 AND anon=?2),?2)", params![project, person], |r| r.get(0)).optional()?;
    let mut props: Map<String, Value> = stored.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    props.extend(given.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.clone())));
    let list: Vec<String> = c.prepare("SELECT body FROM saved WHERE project=?1 AND kind='flag'")?.query_map([project], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let me: String = c.query_row("SELECT person FROM aliases WHERE project=?1 AND anon=?2", params![project, person], |r| r.get(0)).optional()?.unwrap_or_else(|| person.into());
    // A group that can't be read has nobody in it.
    let in_group = |id: &str| super::cohorts::members(c, project, id).is_ok_and(|m| m.contains(&me));
    let (mut flat, mut full, mut payloads) = (Map::new(), Map::new(), Map::new());
    for f in list.iter().filter_map(|b| serde_json::from_str::<Flag>(b).ok()) {
        let v = value(&f, person, &props, &in_group);
        let on = v != json!(false);
        let payload = if on && !f.payload.is_null() { json!(f.payload.to_string()) } else { Value::Null };
        if !payload.is_null() {
            payloads.insert(f.key.clone(), payload.clone());
        }
        full.insert(f.key.clone(), json!({"key": f.key, "enabled": on, "variant": v.as_str(), "reason": {"code": if on { "condition_match" } else { "no_condition_match" }}, "metadata": {"id": 0, "version": 1, "payload": payload}}));
        flat.insert(f.key, v);
    }
    Ok(json!({"flags": full, "featureFlags": flat, "featureFlagPayloads": payloads, "errorsWhileComputingFlags": false, "config": {"enable_collect_everything": true}, "supportedCompression": ["gzip", "gzip-js"], "sessionRecording": false, "surveys": false}))
}
