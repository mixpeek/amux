//! The Computer tab's graphs, from the host samples `runtime_jobs::host_metrics`
//! writes every five minutes. `/series` is one column per graph over a range;
//! `/moment` is who was running in a stretch of it, against the stretch before.
//! Both only read what is stored: nothing here starts a probe.

use super::AppState;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;

/// Most points a graph is given. More samples than this are merged.
const POINTS: usize = 240;
const MAX_H: f64 = 24.0 * 30.0;

/// Where a graph turns to warn and critical, and which way is bad. The numbers
/// are the ones `scripts/host-analysis.sh` gives its verdicts by, so a line on a
/// graph and the chip above it cannot disagree. Memory has none: on macOS the
/// percentage is high on a healthy machine and its verdict reads pressure.
const LEVELS: &[(&str, f64, f64, bool)] = &[
    ("load_per_core", 1.5, 4.0, true),
    ("disk_free_gb", 50.0, 10.0, false),
];

const COLUMNS: &[&str] = &[
    "cpu_busy_percent",
    "workers_cores",
    "workers_wanted_cores",
    "load_per_core",
    "mem_percent",
    "disk_free_gb",
    "disk_mb_s",
    "process_starts_s",
    "net_in_mb_s",
    "db_mb",
];

struct Point {
    ts: i64,
    v: Vec<Option<f64>>,
}

/// The sampler's own interval, read from the data, so a gap is judged by how
/// often this machine really records.
fn usual_gap(points: &[Point]) -> i64 {
    let mut gaps: Vec<i64> = points.windows(2).map(|w| w[1].ts - w[0].ts).collect();
    gaps.sort_unstable();
    gaps.get(gaps.len() / 2).copied().unwrap_or(300).max(1)
}

/// Merge to at most `POINTS`, keeping each stretch's worst reading rather than
/// its average: an average over hours hides the spike the graph is read for.
/// A stretch with no reading stays empty, so an outage is a gap in the line.
fn thin(points: Vec<Point>, from: i64, to: i64) -> (Vec<Point>, i64) {
    let gap = usual_gap(&points);
    if points.len() <= POINTS {
        let mut out: Vec<Point> = Vec::with_capacity(points.len());
        for p in points {
            if let Some(last) = out.last().map(|l| l.ts).filter(|l| p.ts - l > gap * 3) {
                out.push(Point {
                    ts: last + gap,
                    v: vec![None; COLUMNS.len()],
                });
            }
            out.push(p);
        }
        return (out, gap);
    }
    let step = ((to - from) / POINTS as i64).max(1);
    let mut out: Vec<Point> = (0..=(to - from) / step)
        .map(|i| Point {
            ts: from + i * step + step / 2,
            v: vec![None; COLUMNS.len()],
        })
        .collect();
    for p in points {
        let Some(b) = out.get_mut(((p.ts - from) / step) as usize) else {
            continue;
        };
        for (i, v) in p.v.iter().enumerate() {
            let low_is_bad = COLUMNS[i] == "disk_free_gb";
            b.v[i] = match (b.v[i], *v) {
                (Some(a), Some(b)) => Some(if low_is_bad { a.min(b) } else { a.max(b) }),
                (a, b) => a.or(b),
            };
        }
    }
    (out, step)
}

/// How much of the range was past each level, as a share of the readings.
fn over_levels(points: &[Point]) -> Value {
    let mut out = serde_json::Map::new();
    for (name, warn, critical, high_is_bad) in LEVELS {
        let i = COLUMNS.iter().position(|c| c == name).unwrap_or(0);
        let seen: Vec<f64> = points.iter().filter_map(|p| p.v[i]).collect();
        let share = |level: f64| {
            let n = seen
                .iter()
                .filter(|v| {
                    if *high_is_bad {
                        **v >= level
                    } else {
                        **v < level
                    }
                })
                .count();
            if seen.is_empty() {
                None
            } else {
                Some(n as f64 / seen.len() as f64)
            }
        };
        out.insert(
            (*name).into(),
            json!({"warn": warn, "critical": critical, "high_is_bad": high_is_bad,
                   "warn_share": share(*warn), "critical_share": share(*critical)}),
        );
    }
    Value::Object(out)
}

/// When the disk fills if the last hours go on as they went.
///
/// A straight line through the free space, and an answer only when the line
/// fits: on this machine free space swings by 100 GB in a day as caches are
/// built and cleaned, and a date drawn through that would be invented.
fn disk_forecast(points: &[(i64, f64)]) -> Value {
    const MIN_POINTS: usize = 12;
    const MIN_FIT: f64 = 0.7;
    let n = points.len();
    if n < MIN_POINTS {
        return json!({"measured": false, "n_considered": n, "why_unmeasured": "fewer than an hour of readings"});
    }
    let t0 = points[0].0;
    let hours = |t: i64| (t - t0) as f64 / 3600.0;
    let (mx, my) = (
        points.iter().map(|p| hours(p.0)).sum::<f64>() / n as f64,
        points.iter().map(|p| p.1).sum::<f64>() / n as f64,
    );
    let (mut sxx, mut sxy, mut syy) = (0.0, 0.0, 0.0);
    for (t, y) in points {
        let (dx, dy) = (hours(*t) - mx, y - my);
        sxx += dx * dx;
        sxy += dx * dy;
        syy += dy * dy;
    }
    let slope = if sxx > 0.0 { sxy / sxx } else { 0.0 };
    let fit = if sxx > 0.0 && syy > 0.0 {
        sxy * sxy / (sxx * syy)
    } else {
        0.0
    };
    let steady = fit >= MIN_FIT;
    let free = points[n - 1].1;
    let hours_left = (steady && slope < -0.1).then(|| free / -slope);
    json!({
        "measured": true, "n_considered": n, "gb_per_h": (slope * 10.0).round() / 10.0,
        "fit": (fit * 100.0).round() / 100.0, "steady": steady,
        "hours_left": hours_left.map(|h| (h * 10.0).round() / 10.0),
        "over_h": ((points[n - 1].0 - t0) as f64 / 360.0).round() / 10.0,
    })
}

#[derive(Deserialize)]
pub struct SeriesQuery {
    since_h: Option<f64>,
}

/// GET /api/metrics/host/series?since_h=24
pub async fn series(State(state): State<AppState>, Query(q): Query<SeriesQuery>) -> Response {
    let since_h = q.since_h.unwrap_or(24.0).clamp(1.0, MAX_H);
    let to = chrono::Utc::now().timestamp();
    let from = to - (since_h * 3600.0) as i64;
    let read = state
        .store
        .read_async(move |c| {
            let mut stmt = c.prepare(
                "SELECT ts, load_per_core, mem_percent, disk_free_gb, sample FROM host_metrics
                  WHERE ts >= ?1 AND measured = 1 ORDER BY ts",
            )?;
            let rows = stmt.query_map([from.min(to - 6 * 3600)], |r| {
                let mut s = crate::runtime_jobs::host_metrics::series(&r.get::<_, String>(4)?);
                s["load_per_core"] = json!(r.get::<_, Option<f64>>(1)?);
                s["mem_percent"] = json!(r.get::<_, Option<f64>>(2)?);
                s["disk_free_gb"] = json!(r.get::<_, Option<f64>>(3)?);
                Ok(Point {
                    ts: r.get(0)?,
                    v: COLUMNS.iter().map(|c| s[*c].as_f64()).collect(),
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await;
    let all = match read {
        Ok(p) => p,
        Err(e) => {
            return Json(crate::api::measured::unmeasured(
                json!({}),
                &format!("host samples unreadable: {e}"),
            ))
            .into_response()
        }
    };
    let disk = COLUMNS
        .iter()
        .position(|c| *c == "disk_free_gb")
        .unwrap_or(0);
    let recent: Vec<(i64, f64)> = all
        .iter()
        .filter(|p| p.ts >= to - 6 * 3600)
        .filter_map(|p| Some((p.ts, p.v[disk]?)))
        .collect();
    let points: Vec<Point> = all.into_iter().filter(|p| p.ts >= from).collect();
    let considered = points.len();
    if considered == 0 {
        return Json(crate::api::measured::unmeasured(
            json!({"since_h": since_h}),
            "no reading of this computer in that range yet",
        ))
        .into_response();
    }
    let levels = over_levels(&points);
    let (points, step) = thin(points, from, to);
    let mut series = serde_json::Map::new();
    for (i, name) in COLUMNS.iter().enumerate() {
        series.insert(
            (*name).into(),
            json!(points.iter().map(|p| p.v[i]).collect::<Vec<_>>()),
        );
    }
    Json(crate::api::measured::measured(
        json!({
            "since_h": since_h, "from": from, "to": to, "step_s": step,
            "ts": points.iter().map(|p| p.ts).collect::<Vec<_>>(),
            "series": series, "levels": levels, "disk_forecast": disk_forecast(&recent),
        }),
        considered,
    ))
    .into_response()
}

#[derive(Default, Clone)]
struct Used {
    cores: f64,
    memory_mb: f64,
    disk_mb_s: f64,
}

/// Average use per name over some samples. A name missing from a sample was
/// below what that sample lists, so it counts as nothing there.
fn average(samples: &[Value]) -> HashMap<String, Used> {
    let mut out: HashMap<String, Used> = HashMap::new();
    for s in samples {
        for g in s["profile"]["groups"].as_array().into_iter().flatten() {
            let Some(name) = g["name"].as_str() else {
                continue;
            };
            let u = out.entry(name.to_string()).or_default();
            let n = |k: &str| g[k].as_f64().unwrap_or(0.0);
            u.cores += n("cores");
            u.memory_mb += n("memory_mb");
            u.disk_mb_s += n("read_mb_s") + n("write_mb_s");
        }
    }
    let n = samples.len().max(1) as f64;
    for u in out.values_mut() {
        u.cores /= n;
        u.memory_mb /= n;
        u.disk_mb_s /= n;
    }
    out
}

#[derive(Deserialize)]
pub struct MomentQuery {
    from: i64,
    to: i64,
}

/// GET /api/metrics/host/moment?from=&to= (unix seconds)
pub async fn moment(State(state): State<AppState>, Query(q): Query<MomentQuery>) -> Response {
    let (from, to) = (q.from.min(q.to), q.from.max(q.to));
    // Compared with as long a stretch before it, and never less than an hour:
    // one five-minute reading is not a baseline.
    let before = from.saturating_sub(to.saturating_sub(from).clamp(3600, 7 * 86400));
    let read = state
        .store
        .read_async(move |c| {
            let mut stmt = c.prepare(
                "SELECT ts, sample FROM host_metrics WHERE ts >= ?1 AND ts <= ?2 AND measured = 1 ORDER BY ts",
            )?;
            let rows = stmt.query_map([before, to], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await;
    let rows = match read {
        Ok(r) => r,
        Err(e) => {
            return Json(crate::api::measured::unmeasured(
                json!({}),
                &format!("host samples unreadable: {e}"),
            ))
            .into_response()
        }
    };
    let (mut then, mut earlier) = (Vec::new(), Vec::new());
    for (ts, sample) in rows {
        let v: Value = serde_json::from_str(&sample).unwrap_or(Value::Null);
        if v["profile"]["measured"].as_bool() == Some(true) {
            if ts >= from {
                then.push(v)
            } else {
                earlier.push(v)
            }
        }
    }
    if then.is_empty() {
        return Json(crate::api::measured::unmeasured(
            json!({"from": from, "to": to, "used": []}),
            "no reading of what was running in that stretch",
        ))
        .into_response();
    }
    let (now, was) = (average(&then), average(&earlier));
    let mut used: Vec<(String, Used)> = now.into_iter().collect();
    used.sort_by(|a, b| b.1.cores.total_cmp(&a.1.cores).then_with(|| a.0.cmp(&b.0)));
    let r = |v: f64| (v * 100.0).round() / 100.0;
    let used: Vec<Value> = used
        .into_iter()
        .map(|(name, u)| {
            let w = was.get(&name);
            json!({"name": name, "cores": r(u.cores), "memory_mb": u.memory_mb.round(), "disk_mb_s": r(u.disk_mb_s),
                   "was_cores": w.map(|w| r(w.cores)), "was_memory_mb": w.map(|w| w.memory_mb.round()),
                   "was_disk_mb_s": w.map(|w| r(w.disk_mb_s))})
        })
        .collect();
    Json(crate::api::measured::measured(
        json!({"from": from, "to": to, "used": used, "compared_from": before, "compared_readings": earlier.len()}),
        then.len(),
    ))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ts: i64, load: f64, free: f64) -> Point {
        let mut v = vec![None; COLUMNS.len()];
        v[COLUMNS.iter().position(|c| *c == "load_per_core").unwrap()] = Some(load);
        v[COLUMNS.iter().position(|c| *c == "disk_free_gb").unwrap()] = Some(free);
        Point { ts, v }
    }
    fn col(p: &[Point], name: &str) -> Vec<Option<f64>> {
        let i = COLUMNS.iter().position(|c| *c == name).unwrap();
        p.iter().map(|p| p.v[i]).collect()
    }

    /// Merging a month keeps the spike and the low point, and an outage a gap.
    #[test]
    fn merging_keeps_the_worst_reading_and_the_gaps() {
        let to = 2000 * 300;
        let mut pts: Vec<Point> = (0..2000).map(|i| at(i * 300, 1.0, 100.0)).collect();
        pts[1000] = at(1000 * 300, 9.0, 3.0);
        pts.retain(|p| !(300_000..420_000).contains(&p.ts) || p.ts == 300_000);
        let (out, step) = thin(pts, 0, to);
        assert!(out.len() <= POINTS + 1 && step >= 300);
        assert!(col(&out, "load_per_core").contains(&Some(9.0)));
        assert!(col(&out, "disk_free_gb").contains(&Some(3.0)));
        assert!(
            col(&out, "load_per_core")
                .iter()
                .filter(|v| v.is_none())
                .count()
                > 10
        );
    }

    #[test]
    fn a_short_range_keeps_every_reading_and_breaks_at_an_outage() {
        let (out, _) = thin(
            vec![
                at(0, 1.0, 9.0),
                at(300, 1.0, 9.0),
                at(600, 1.0, 9.0),
                at(9000, 1.0, 9.0),
            ],
            0,
            9000,
        );
        assert_eq!(
            col(&out, "load_per_core"),
            [Some(1.0), Some(1.0), Some(1.0), None, Some(1.0)]
        );
    }

    #[test]
    fn time_past_a_level_counts_the_bad_side_of_each_graph() {
        let l = over_levels(&[
            at(0, 1.0, 200.0),
            at(1, 2.0, 40.0),
            at(2, 5.0, 5.0),
            at(3, 5.0, 200.0),
        ]);
        assert_eq!(l["load_per_core"]["warn_share"], 0.75);
        assert_eq!(l["load_per_core"]["critical_share"], 0.5);
        assert_eq!(l["disk_free_gb"]["warn_share"], 0.5);
        assert_eq!(l["disk_free_gb"]["critical_share"], 0.25);
    }

    /// A date only for a steady fall: swings and a rise give none.
    #[test]
    fn the_disk_gets_a_date_only_when_it_falls_steadily() {
        let line = |f: &dyn Fn(i64) -> f64| {
            disk_forecast(&(0..72).map(|i| (i * 300, f(i))).collect::<Vec<_>>())
        };
        let falling = line(&|i| 100.0 - i as f64); // 12 GB an hour, 29 left
        assert_eq!(falling["gb_per_h"], -12.0);
        assert!((falling["hours_left"].as_f64().unwrap() - 2.4).abs() < 0.1);
        let swinging = line(&|i| if i % 12 < 6 { 40.0 } else { 160.0 });
        assert_eq!(
            (
                swinging["steady"].as_bool(),
                swinging["hours_left"].is_null()
            ),
            (Some(false), true)
        );
        assert!(line(&|i| 50.0 + i as f64)["hours_left"].is_null());
        assert_eq!(disk_forecast(&[(0, 1.0)])["measured"], false);
    }

    #[test]
    fn a_name_absent_from_a_reading_counts_as_nothing_there() {
        let s = |g: Value| json!({"profile": {"groups": g}});
        let a = average(&[
            s(
                json!([{"name": "rustc", "cores": 8.0, "memory_mb": 100.0, "read_mb_s": 1.0, "write_mb_s": 3.0}]),
            ),
            s(json!([])),
        ]);
        assert_eq!(
            (a["rustc"].cores, a["rustc"].memory_mb, a["rustc"].disk_mb_s),
            (4.0, 50.0, 2.0)
        );
    }
}
