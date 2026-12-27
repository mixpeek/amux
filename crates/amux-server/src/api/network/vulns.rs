//! Known flaws, from what `scripts/security-watch.py` already found (docs/security-worker.md).
//! It is grouped by what a person would do about it: one package to update, however many places
//! hold it.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// A report older than this says nothing about today. The watch runs daily.
const FRESH: i64 = 36 * 3600;

pub fn read(home: &Path, now: i64) -> Result<Value, String> {
    let dir = home.join("security-watch");
    let newest = std::fs::read_dir(&dir).map_err(|_| "The daily vulnerability watch has not run on this machine.".to_string())?.flatten()
        .filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.starts_with("20") && n.ends_with(".json")).max()
        .ok_or("The daily vulnerability watch has not run on this machine.")?;
    let v: Value = std::fs::read_to_string(dir.join(newest)).ok().and_then(|s| serde_json::from_str(&s).ok()).ok_or("The last vulnerability report could not be read.")?;
    if now - v["ts"].as_i64().unwrap_or(0) > FRESH {
        return Err("The last vulnerability report is more than a day old.".into());
    }
    Ok(group(&v))
}

pub fn group(v: &Value) -> Value {
    let mut by: BTreeMap<String, Value> = BTreeMap::new();
    // (not checked against this system's version, what it is): the checked ones are said first.
    let mut exploited: Vec<(bool, String)> = Vec::new();
    let list = v["findings"].as_array().cloned().unwrap_or_default();
    for f in &list {
        let s = |k: &str| f[k].as_str().unwrap_or("");
        let id: Vec<&str> = s("id").split(':').collect();
        // npm:<lockfile>:<package>:<range> and pip:<file>:<flaw>:<package>. Anything else stands alone.
        let (what, place) = match (id.first(), id.len()) {
            (Some(&"npm"), n) if n >= 4 => (id[2].to_string(), id[1].to_string()),
            (Some(&"pip"), n) if n >= 4 => (id[3].to_string(), id[1].to_string()),
            _ => (s("title").chars().take(140).collect(), "This machine".to_string()),
        };
        // A flaw in the watch's machine-wide list and again in its system list is one flaw.
        if s("severity") == "exploited" {
            let cve = id.get(1).unwrap_or(&"").to_string();
            let unsure = !s("action").starts_with("Affected:");
            let said: (bool, String) = (unsure, s("title").chars().take(140).collect());
            match exploited.iter().position(|x| x.1.starts_with(&cve)) {
                Some(i) if !unsure => exploited[i] = said,
                Some(_) => {}
                None => exploited.push(said),
            }
        }
        let rank = match s("severity") { "exploited" => 4, "critical" => 3, "high" | "exposure" => 2, _ => 1 };
        // Build and test tools do not run where people can reach them.
        let rank = if s("scope") == "dev-only" { 1 } else { rank };
        let g = by.entry(format!("{}|{what}", id.first().unwrap_or(&""))).or_insert_with(|| json!({"what": what, "kind": id.first(), "severity": 0, "flaws": 0, "places": [], "fix": "", "say": s("title").chars().take(240).collect::<String>()}));
        g["flaws"] = json!(g["flaws"].as_u64().unwrap_or(0) + 1);
        if rank > g["severity"].as_i64().unwrap_or(0) { g["severity"] = json!(rank); g["say"] = json!(s("title").chars().take(240).collect::<String>()); }
        // A fix that exists beats "no release": one place that can be fixed is work to do.
        if g["fix"] == "" || g["fix"].as_str().is_some_and(|x| x.contains("no release")) { g["fix"] = json!(s("action").chars().take(200).collect::<String>()); }
        if let Some(p) = g["places"].as_array_mut() { if !p.iter().any(|x| x == &place) { p.push(json!(place)); } }
    }
    exploited.sort_by_key(|x| x.0);
    let exploited: Vec<String> = exploited.into_iter().map(|x| x.1).collect();
    let mut groups: Vec<Value> = by.into_values().collect();
    groups.sort_by_key(|g| std::cmp::Reverse((g["severity"].as_i64(), g["places"].as_array().map(Vec::len), g["flaws"].as_u64())));
    json!({"ts": v["ts"], "total": list.len(), "groups": groups, "exploited": exploited, "unmeasured": v["unmeasured"]})
}
