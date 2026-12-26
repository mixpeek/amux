//! What each step used against what it had (owner, 2026-12-25: "I should also be able to see the
//! resource utilization across every step, across wherever every step runs").
//!
//! The land runner samples its container every two seconds and writes the result beside each leg
//! (`usage` in a receipt). Legs that overlap share the container, so a leg's figures are of the
//! container while that leg ran, and the legs of one check are never added together.
use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::pipelines_data::Receipt;

/// Every measured leg in a receipt's `legs`: `(leg, usage)`. A runner's legs sit under `pool`.
pub(crate) fn of_receipt(legs: &Value) -> Vec<(String, Value)> {
    let local = legs.as_object().into_iter().flatten().filter(|(k, _)| *k != "pool");
    let pooled = legs["pool"]["legs"].as_object().into_iter().flatten();
    local.chain(pooled).filter(|(_, l)| l["usage"]["measured"] == json!(true)).map(|(k, l)| (k.clone(), l["usage"].clone())).collect()
}

fn span(u: &Value) -> f64 {
    (u["end_s"].as_f64().unwrap_or(0.0) - u["start_s"].as_f64().unwrap_or(0.0)).max(0.0)
}

/// The leg that ran longest, which is the closest thing to the whole check.
pub(crate) fn longest(usage: &[(String, Value)]) -> Option<&Value> {
    usage.iter().max_by(|a, b| span(&a.1).partial_cmp(&span(&b.1)).unwrap_or(std::cmp::Ordering::Equal)).map(|(_, u)| u)
}

#[derive(Default)]
struct Sum {
    n: usize,
    secs: f64,
    cores: f64,
    limit: f64,
    mem_peak: i64,
    mem_limit: i64,
}

impl Sum {
    fn add(&mut self, u: &Value) {
        let (s, Some(avg), Some(limit)) = (span(u), u["cores_avg"].as_f64(), u["cores_limit"].as_f64()) else { return };
        if s <= 0.0 || limit <= 0.0 {
            return;
        }
        self.n += 1;
        self.secs += s;
        self.cores += avg * s;
        self.limit += limit * s;
        self.mem_peak = self.mem_peak.max(u["mem_peak_mb"].as_i64().unwrap_or(0));
        self.mem_limit = self.mem_limit.max(u["mem_limit_mb"].as_i64().unwrap_or(0));
    }
    /// Averages are weighted by time, so one long run is not outvoted by ten short ones.
    fn json(&self, name: &str) -> Value {
        let (cpu, mem) = (self.cores / self.limit, self.mem_peak as f64 / (self.mem_limit.max(1)) as f64);
        json!({
            "name": name, "n": self.n, "secs": self.secs as i64, "cores_avg": self.cores / self.secs, "cores_limit": self.limit / self.secs,
            "cpu_share": cpu, "mem_peak_mb": self.mem_peak, "mem_limit_mb": self.mem_limit, "mem_share": mem,
            // Only what three runs or more agree on, and only at the ends where it is plain.
            "size": if self.n < 3 { "too few runs to say" } else if mem >= 0.9 { "short of memory" } else if cpu >= 0.85 { "short of cores" } else if cpu < 0.35 && mem < 0.5 { "larger than it needs" } else { "about right" },
        })
    }
}

/// The last seven days, by step, runner location and worker.
pub(crate) fn rollup(receipts: Option<&[Receipt]>, since: i64, current: &dyn Fn(&str) -> String) -> Value {
    let Some(receipts) = receipts else {
        return json!({"measured": false, "n_considered": 0, "why_unmeasured": "no land gate receipts on this server"});
    };
    let recent: Vec<&Receipt> = receipts.iter().filter(|r| r.at >= since).collect();
    let mut by: [BTreeMap<String, Sum>; 3] = Default::default();
    let mut measured = 0;
    for r in &recent {
        for (leg, u) in &r.usage {
            by[0].entry(leg.clone()).or_default().add(u);
        }
        // A check is counted once by its longest leg, because its legs share one machine.
        if let Some(u) = longest(&r.usage) {
            measured += 1;
            by[1].entry(u["where"].as_str().unwrap_or("not recorded").to_string()).or_default().add(u);
            by[2].entry(if r.worker.is_empty() { "no worker named".into() } else { current(&r.worker) }).or_default().add(u);
        }
    }
    let rows = |m: &BTreeMap<String, Sum>| {
        let mut v: Vec<Value> = m.iter().filter(|(_, s)| s.n > 0).map(|(k, s)| s.json(k)).collect();
        v.sort_by_key(|x| std::cmp::Reverse(x["secs"].as_i64()));
        v.truncate(25);
        v
    };
    json!({
        "measured": measured > 0, "n_considered": recent.len(), "recorded": measured, "window_days": 7,
        "why_unmeasured": (measured == 0).then_some("no receipt of the last 7 days carries resource use"),
        "by_step": rows(&by[0]), "by_location": rows(&by[1]), "by_worker": rows(&by[2]),
        "covers": "runner checks and gate legs; builds and pushes are not sampled",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(start: f64, end: f64, avg: f64, peak: i64) -> Value {
        json!({"measured": true, "where": "land-runner pod", "start_s": start, "end_s": end, "cores_limit": 15.0, "cores_avg": avg, "mem_limit_mb": 49152, "mem_peak_mb": peak})
    }

    #[test]
    fn legs_are_read_from_the_runner_and_from_here_and_an_unmeasured_one_is_not() {
        let legs = json!({"review": {"secs": 5}, "rust": {"usage": {"measured": false, "why_unmeasured": "x"}}, "checks": {"usage": usage(0.0, 5.0, 1.0, 10)}, "pool": {"legs": {"rust": {"usage": usage(0.0, 700.0, 6.0, 30803)}}}});
        let u = of_receipt(&legs);
        assert_eq!(u.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["checks", "rust"]);
        assert_eq!(longest(&u).map(|x| x["mem_peak_mb"].clone()), Some(json!(30803)));
    }

    #[test]
    fn a_rollup_weighs_by_time_and_counts_one_machine_once() {
        let r = |worker: &str, u: Vec<(String, Value)>| Receipt { id: "p".into(), worker: worker.into(), at: 100, usage: u, ..Default::default() };
        let rows = [r("a", vec![("rust".into(), usage(0.0, 900.0, 3.0, 20000)), ("e2e".into(), usage(0.0, 100.0, 15.0, 46000))]), r("a", vec![("rust".into(), usage(0.0, 100.0, 13.0, 1000))])];
        let v = rollup(Some(&rows), 0, &|w| w.to_string());
        let at = |k: &str, n: &str| v[k].as_array().and_then(|a| a.iter().find(|x| x["name"] == json!(n)).cloned()).unwrap_or_default();
        assert_eq!(at("by_step", "rust")["cores_avg"], json!(4.0), "900 s at 3 and 100 s at 13");
        assert_eq!((at("by_worker", "a")["n"].clone(), at("by_location", "land-runner pod")["secs"].clone()), (json!(2), json!(1000)));
        assert_eq!(at("by_worker", "a")["size"], json!("too few runs to say"));
        assert_eq!(rollup(Some(&rows), 200, &|w| w.to_string())["measured"], json!(false), "nothing recorded is said, never drawn as idle");
        assert_eq!(rollup(None, 0, &|w| w.to_string())["measured"], json!(false));
    }
}
