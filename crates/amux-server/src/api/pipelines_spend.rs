//! What the pipelines cost, and the owner's budgets for it (MSG-166779: "pipelines should have
//! spend, that's important, with ability to configure budgets (min/max)").
//!
//! Every figure says whether it is `measured` or `estimated`, and one that is neither is null
//! with its reason, never 0:
//!
//! - Review: `cost_usd` in each land gate receipt, at list price. It runs on a Claude
//!   subscription, so it is usage and not a bill: it is kept apart from every dollar total, and a
//!   budget leaves it out unless the budget says otherwise (`counts: "all"`).
//! - GCP runners: a check's seconds times the node's hourly rate, plus the runners' disks by the
//!   day. Estimated.
//! - Hetzner: its monthly price by the day until the box was deleted. Estimated.
//! - GitHub-hosted: $0 on a public repository (its free tier). On a private one it is not
//!   recorded: the App may not read the organization's billing.
//! - This machine: no marginal cost.
//!
//! The rates are defaults here, each with its source and date; `rates` in
//! `~/.amux/pipelines/budgets.json` replaces any of them.
//!
//! BUDGETS live in that same file, because two of their five scopes (a repository and a
//! location) are not layers of the scoped environment. `PUT /api/pipelines/budgets` is the
//! owner's alone, checked here and not only in the dashboard, and each change is kept with who,
//! when, and the old and new values. A budget changes what is shown and what `at_max` says. It
//! never provisions, resizes or stops anything: the land gate reads `at_max: "hold"` and lets a
//! new cloud check wait, which it does not do yet.
//!
//! Verdicts: `pipelines_budget_changed`, `pipelines_budget_refused`, `pipelines_budget_crossed`.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use super::pipelines_data::{self as data, Receipt};
use super::AppState;

/// 2026-12-25 15:00Z: the Hetzner box was deleted and the GKE runner sets took the pool.
const GKE_FROM: i64 = 1_798_210_800;
const SCOPES: [&str; 5] = ["workspace", "group", "worker", "repo", "location"];
/// The five places, by the names the lands use, with the review as its own.
const LOCATIONS: [&str; 5] = ["gke", "github", "hetzner", "local", "review"];

fn path(home: &Path) -> PathBuf {
    home.join("pipelines/budgets.json")
}

/// The rates, each beside where it came from.
fn default_rates() -> Value {
    json!({
        "gke_usd_hour": {"value": 0.17, "source": "c3d-standard-16 spot, about 0.17 USD an hour (owner's CI/CD brief)", "as_of": "2026-12-25"},
        "gke_disk_usd_gib_month": {"value": 0.10, "source": "Google's list price for a balanced persistent disk; the volumes' class was not checked", "as_of": "2026-12-25"},
        "gke_disk_gib": {"value": 200.0, "source": "docs/design/land-runner-pool.md, the warm volume of one runner set", "as_of": "2026-12-25"},
        "gke_disks": {"value": 4.0, "source": "land-gate.log gke_runner_set_installed, sets up to amux-land-4", "as_of": "2026-12-25"},
        "hetzner_usd_month": {"value": 138.0, "source": "the owner's CI/CD brief; the box ran the pool from 2026-12-23 until 2026-12-25 15:00Z", "as_of": "2026-12-25"},
    })
}

fn load(home: &Path) -> Value {
    std::fs::read_to_string(path(home)).ok().and_then(|t| serde_json::from_str(&t).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}))
}

fn rates(conf: &Value) -> Value {
    let mut r = default_rates();
    if let (Some(to), Some(from)) = (r.as_object_mut(), conf["rates"].as_object()) {
        for (k, v) in from.iter().filter(|(_, v)| v["value"].as_f64().is_some_and(|n| n.is_finite() && n >= 0.0)) {
            to.insert(k.clone(), v.clone());
        }
    }
    r
}

/// One amount: a receipt's review, a check's compute, or a day of a standing machine.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Cost {
    pub at: i64,
    pub usd: f64,
    pub location: &'static str,
    pub stage: &'static str,
    /// Empty for a standing cost, which belongs to nobody.
    pub worker: String,
    pub repo: String,
    pub measured: bool,
    /// What it paid for, in words, and the commit it was for.
    pub what: String,
    pub sha: String,
}

/// What one check cost, from its time on a GCP runner and that runner's rate. None when it did
/// not run on one: a check here or on Hetzner has no cost of its own.
pub(crate) fn check_usd(r: &Receipt, rates: &Value, runner: Option<&str>) -> Option<f64> {
    let gke = match runner.map(data::place_of) {
        Some("gke") => true,
        Some("hetzner") => false,
        _ => r.at >= GKE_FROM,
    };
    gke.then(|| r.pool_run_secs.map(|s| s as f64 / 3600.0 * rates["gke_usd_hour"]["value"].as_f64().unwrap_or(0.0))).flatten()
}

/// What a release has cost so far over every try, and how much of it went on tries that did not
/// land. Lands that shared one check each carry its whole cost here, and the totals count it once.
pub(crate) fn release_cost(tries: &[&Receipt], home: &Path, runner_of: &Value) -> Value {
    let rates = rates(&load(home));
    let each: Vec<(bool, f64)> = tries.iter().filter_map(|r| {
        let runner = r.run_url.as_deref().and_then(data::run_id).and_then(|id| runner_of[id].as_str());
        Some((r.pass, check_usd(r, &rates, runner)?))
    }).collect();
    if each.is_empty() {
        return json!({"usd": Value::Null, "why": if tries.is_empty() { "cost not recorded: no try has finished" } else { "its checks ran on this machine or a flat-rate one, which have no cost of their own" }});
    }
    let sum = |f: &dyn Fn(bool) -> bool| cents(each.iter().filter(|e| f(e.0)).map(|e| e.1).sum());
    json!({"usd": sum(&|_| true), "wasted_usd": sum(&|pass| !pass), "checks": each.len(), "basis": "estimated", "rate": rates["gke_usd_hour"]})
}

/// Every cost since `from`. `runner` names the runner of a run id, when GitHub has said.
pub(crate) fn costs(receipts: &[Receipt], repo: &str, rates: &Value, runner: &dyn Fn(&str) -> Option<String>, from: i64, now: i64, midnights: &[i64]) -> Vec<Cost> {
    let rate = |k: &str| rates[k]["value"].as_f64().unwrap_or(0.0);
    let mut out = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for r in receipts.iter().filter(|r| r.at >= from && r.at <= now) {
        let cost = |usd: f64, location, stage, measured| Cost { at: r.at, usd, location, stage, worker: r.worker.clone(), repo: repo.to_string(), measured, what: r.subject.clone(), sha: r.head.clone() };
        if let Some(usd) = r.review_usd {
            out.push(cost(usd, "review", "review", true));
        }
        // Lands of one batch round share a run, which was paid for once.
        let run = r.run_url.as_deref().and_then(data::run_id);
        let (Some(_), Some(id)) = (r.pool_run_secs, run) else { continue };
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        if let Some(usd) = check_usd(r, rates, runner(id).as_deref()) {
            out.push(cost(usd, "gke", "pool", false));
        }
    }
    // Standing machines, by the share of each day they existed.
    let month_s = 30.44 * 86400.0;
    let hetzner_from = GKE_FROM - 54 * 3600;
    // A server whose lands never used the pool pays for none of it.
    let pooled = receipts.iter().any(|r| r.pool_run_secs.is_some());
    for w in midnights.windows(2).filter(|_| pooled) {
        let (a, b) = (w[0].max(from), w[1].min(now));
        let part = |x: i64, y: i64| (b.min(y) - a.max(x)).max(0) as f64 / month_s;
        let standing = |usd: f64, location, stage| Cost { at: a, usd, location, stage, worker: String::new(), repo: repo.to_string(), measured: false, what: if location == "gke" { "Runner disks, all day".into() } else { "The standing server, all day".into() }, sha: String::new() };
        let disks = part(GKE_FROM, i64::MAX) * rate("gke_disks") * rate("gke_disk_gib") * rate("gke_disk_usd_gib_month");
        let hetzner = part(hetzner_from, GKE_FROM) * rate("hetzner_usd_month");
        if disks > 0.0 {
            out.push(standing(disks, "gke", "standing"));
        }
        if hetzner > 0.0 {
            out.push(standing(hetzner, "hetzner", "standing"));
        }
    }
    out
}

/// To a hundredth of a cent: a real cost is never rounded away to nothing.
fn cents(usd: f64) -> f64 {
    (usd * 10_000.0).round() / 10_000.0
}

fn sum<'a>(rows: impl Iterator<Item = &'a Cost>) -> f64 {
    rows.map(|c| c.usd).sum()
}

/// The times a budget is judged against.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Clock {
    pub now: i64,
    pub today: i64,
    pub yesterday: i64,
    pub month: i64,
    pub next_month: i64,
}

/// Where one budget stands. A maximum is judged on what is spent so far. A minimum is judged on
/// what is complete: yesterday for a day, and the projection for a month, because every morning
/// starts under its floor.
pub(crate) fn judge(rows: &[&Cost], b: &Value, period: &str, clock: Clock, measured: bool) -> Value {
    let (min, max) = (b[period]["min"].as_f64(), b[period]["max"].as_f64());
    let since = if period == "day" { clock.today } else { clock.month };
    let spent = sum(rows.iter().copied().filter(|c| c.at >= since));
    let elapsed = (clock.now - since).max(1) as f64;
    let length = if period == "day" { 86400.0 } else { (clock.next_month - clock.month) as f64 };
    let projected = spent / elapsed * length;
    let floor = if period == "day" { sum(rows.iter().copied().filter(|c| c.at >= clock.yesterday && c.at < clock.today)) } else { projected };
    let share = max.filter(|m| *m > 0.0).map(|m| spent / m);
    let state = if !measured {
        "unmeasured"
    } else if max.is_some_and(|m| spent >= m) {
        "over"
    } else if share.is_some_and(|s| s >= 0.8) {
        "near"
    } else if min.is_some_and(|m| floor < m) {
        "under"
    } else {
        "ok"
    };
    // At this rate, when the maximum is reached; null when that is after the period ends.
    let crosses = max.filter(|m| measured && spent < *m && projected > *m).map(|m| since + (m / (spent / elapsed)) as i64);
    json!({
        "period": period, "min": min, "max": max, "state": state, "measured": measured,
        "spent": measured.then(|| cents(spent)), "projected": measured.then(|| cents(projected)),
        "share": share.filter(|_| measured), "floor_of": if period == "day" { "yesterday" } else { "the month's projection" },
        "floor_spent": measured.then(|| cents(floor)), "crosses_at": crosses,
    })
}

/// The rows a budget covers.
fn covered<'a>(rows: &'a [Cost], scope: &str, name: &str, groups: &dyn Fn(&str) -> Vec<String>, current: &dyn Fn(&str) -> String) -> Vec<&'a Cost> {
    rows.iter().filter(|c| match scope {
        "workspace" => true,
        "worker" => !c.worker.is_empty() && current(&c.worker) == name,
        "group" => !c.worker.is_empty() && groups(&c.worker).iter().any(|g| g == name),
        "repo" => c.repo == name,
        _ => c.location == name,
    }).collect()
}

pub(crate) struct Inputs<'a> {
    pub home: &'a Path,
    /// None: there are no receipts to read, so nothing here is measured.
    pub receipts: Option<&'a [Receipt]>,
    pub repo: &'a str,
    pub runner_of: &'a Value,
    pub groups: &'a dyn Fn(&str) -> Vec<String>,
    pub current: &'a dyn Fn(&str) -> String,
    pub clock: Clock,
    /// The local midnights from 30 days ago to tomorrow.
    pub midnights: &'a [i64],
    /// Lands on main and failed lands in the last 7 days.
    /// Whether some repository here is private; None when GitHub has not said.
    pub private: Option<bool>,
    pub landed_7d: usize,
    pub failed_7d: usize,
    /// One day, from and to, to list every cost of.
    pub day: Option<(i64, i64)>,
}

/// What this leaves out, in the words the view shows.
const LEFT_OUT: [&str; 5] = [
    "GitHub-hosted minutes: the App may not read the organization's billing",
    "an earlier try's review, when a later try of the same change replaced its receipt",
    "network and image storage",
    "the workers' own model use, which is under Usage",
    "lands in a repository with no land gate receipts",
];

pub(crate) fn report(i: &Inputs) -> Value {
    let conf = load(i.home);
    let rates = rates(&conf);
    let Some(receipts) = i.receipts else {
        return json!({"measured": false, "n_considered": 0, "why_unmeasured": "no land gate receipts on this server", "left_out": LEFT_OUT, "rates": rates, "budgets": standing(&conf, &[], i, false)});
    };
    let runner = |id: &str| i.runner_of[id].as_str().filter(|n| !n.is_empty()).map(str::to_string);
    let from = i.midnights.first().copied().unwrap_or(0).min(i.clock.month);
    let all = costs(receipts, i.repo, &rates, &runner, from, i.clock.now, i.midnights);
    let (review, rows): (Vec<Cost>, Vec<Cost>) = all.iter().cloned().partition(|c| c.location == "review");
    let week = i.clock.now - 7 * 86400;
    let since = |t: i64| cents(sum(rows.iter().filter(|c| c.at >= t)));
    let split = |key: &dyn Fn(&Cost) -> Vec<String>| {
        let mut by: BTreeMap<String, (f64, f64)> = BTreeMap::new();
        for c in rows.iter().filter(|c| c.at >= i.clock.month) {
            for k in key(c) {
                let e = by.entry(k).or_default();
                e.0 += c.usd;
                e.1 += if c.measured { c.usd } else { 0.0 };
            }
        }
        let mut v: Vec<Value> = by.into_iter().map(|(name, (usd, m))| json!({"name": name, "usd": cents(usd), "basis": if (usd - m).abs() < 0.005 { "measured" } else if m == 0.0 { "estimated" } else { "part measured, part estimated" }})).collect();
        v.sort_by(|a, b| b["usd"].as_f64().partial_cmp(&a["usd"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
        v
    };
    let mut locations = split(&|c| vec![c.location.to_string()]);
    locations.push(match i.private {
        Some(true) => json!({"name": "github", "usd": Value::Null, "basis": "cost not recorded", "why": LEFT_OUT[0]}),
        Some(false) => json!({"name": "github", "usd": 0.0, "basis": "$0, free tier: standard runners on a public repository"}),
        None => json!({"name": "github", "usd": Value::Null, "basis": "cost not recorded", "why": "GitHub has not said whether these repositories are public"}),
    });
    locations.push(json!({"name": "local", "usd": 0.0, "basis": "no marginal cost"}));
    let owned = |c: &Cost, v: Vec<String>| if c.worker.is_empty() { vec!["shared machines".to_string()] } else { v };
    let days: Vec<Value> = i.midnights.windows(2).map(|w| {
        let of = |l: &str| cents(sum(rows.iter().filter(|c| c.at >= w[0] && c.at < w[1] && c.location == l)));
        json!({"at": w[0], "gke": of("gke"), "hetzner": of("hetzner"), "review": cents(sum(review.iter().filter(|c| c.at >= w[0] && c.at < w[1])))})
    }).collect();
    // Every cost of one day. Rounded one by one, so the total is of the unrounded.
    let of_day = i.day.map(|(a, b)| {
        let mut v: Vec<&Cost> = rows.iter().filter(|c| c.at >= a && c.at < b).collect();
        v.sort_by(|x, y| y.usd.total_cmp(&x.usd));
        json!({"at": a, "total": cents(sum(v.iter().copied())), "n": v.len(), "rows": v.iter().map(|c| json!({"what": c.what, "sha": c.sha, "worker": (i.current)(&c.worker), "location": c.location, "at": c.at, "usd": cents(c.usd)})).collect::<Vec<_>>()})
    });
    let (month, elapsed) = (since(i.clock.month), (i.clock.now - i.clock.month).max(1) as f64);
    let spent_7d = since(week);
    json!({
        "measured": true, "n_considered": all.len(), "basis": "estimated: each machine's time at its rate",
        "review": {"basis": "at list price, on a Claude subscription, so not billed", "today": cents(sum(review.iter().filter(|c| c.at >= i.clock.today))),
                   "last_7d": cents(sum(review.iter().filter(|c| c.at >= week))), "month": cents(sum(review.iter().filter(|c| c.at >= i.clock.month)))},
        "today": since(i.clock.today), "last_7d": spent_7d, "month": month,
        "projected_month": cents(month / elapsed * (i.clock.next_month - i.clock.month) as f64),
        "per_land_7d": (i.landed_7d + i.failed_7d > 0).then(|| cents(spent_7d / (i.landed_7d + i.failed_7d) as f64)),
        "per_landed_7d": (i.landed_7d > 0).then(|| cents(spent_7d / i.landed_7d as f64)),
        "landed_7d": i.landed_7d, "failed_7d": i.failed_7d,
        "by_location": locations, "by_stage": split(&|c| vec![c.stage.to_string()]), "by_repo": split(&|c| vec![c.repo.clone()]),
        "by_worker": split(&|c| owned(c, vec![(i.current)(&c.worker)])), "by_group": split(&|c| owned(c, { let g = (i.groups)(&c.worker); if g.is_empty() { vec!["no group".into()] } else { g } })),
        "days": days, "of_day": of_day, "rates": rates, "left_out": LEFT_OUT, "budgets": standing(&conf, &all, i, true),
    })
}

/// Each budget with where it stands now.
fn standing(conf: &Value, rows: &[Cost], i: &Inputs, measured: bool) -> Vec<Value> {
    conf["budgets"].as_array().into_iter().flatten().map(|b| {
        let (scope, name) = (b["scope"].as_str().unwrap_or(""), b["name"].as_str().unwrap_or(""));
        let review = b["counts"] == json!("all") || (scope == "location" && name == "review");
        let mine: Vec<&Cost> = covered(rows, scope, name, i.groups, i.current).into_iter().filter(|c| review || c.location != "review").collect();
        // GitHub's minutes are not measured, so a budget on them cannot be either.
        let known = measured && !(scope == "location" && name == "github");
        let periods: Vec<Value> = ["day", "month"].iter().filter(|p| b[**p].is_object()).map(|p| judge(&mine, b, p, i.clock, known)).collect();
        for p in periods.iter().filter(|p| matches!(p["state"].as_str(), Some("over" | "near" | "under"))) {
            tracing::info!(scope, name, period = p["period"].as_str(), state = p["state"].as_str(), spent = p["spent"].as_f64(), measured = true, n_considered = mine.len(),
                verdict = "pipelines_budget_crossed", "a pipelines budget is at or past a line the owner set");
        }
        json!({"scope": scope, "name": name, "at_max": b["at_max"], "counts": if review { "all" } else { "cloud" }, "periods": periods})
    }).collect()
}

// ---------------------------------------------------------------------------
// Budgets
// ---------------------------------------------------------------------------

/// A budget as sent, or what is wrong with it. `None` in place of a budget removes it.
pub(crate) fn parse_budget(b: &Value) -> Result<(String, String, Option<Value>), String> {
    let scope = b["scope"].as_str().unwrap_or("").to_string();
    let name = b["name"].as_str().unwrap_or("").trim().to_string();
    if !SCOPES.contains(&scope.as_str()) {
        return Err(format!("scope is one of {}", SCOPES.join(", ")));
    }
    if (scope == "workspace") != name.is_empty() {
        return Err(if name.is_empty() { format!("name the {scope}") } else { "the workspace has no name".into() });
    }
    if scope == "location" && !LOCATIONS.contains(&name.as_str()) {
        return Err(format!("a location is one of {}", LOCATIONS.join(", ")));
    }
    let at_max = b["at_max"].as_str().unwrap_or("notify");
    if !["notify", "hold"].contains(&at_max) {
        return Err("at_max is notify or hold".into());
    }
    let counts = b["counts"].as_str().unwrap_or("cloud");
    if !["cloud", "all"].contains(&counts) {
        return Err("counts is cloud (money spent) or all (with the review at list price)".into());
    }
    let mut out = json!({"scope": scope, "name": name, "at_max": at_max, "counts": counts});
    for period in ["day", "month"] {
        let amount = |k: &str| match &b[period][k] {
            Value::Null => Ok(None),
            v => v.as_f64().filter(|n| n.is_finite() && *n >= 0.0).map(Some).ok_or(format!("{period} {k} is a number of dollars, 0 or more")),
        };
        let (min, max) = (amount("min")?, amount("max")?);
        if let (Some(a), Some(z)) = (min, max) {
            if a > z {
                return Err(format!("the {period} minimum ({a}) is above its maximum ({z})"));
            }
        }
        if min.is_some() || max.is_some() {
            out[period] = json!({"min": min, "max": max});
        }
    }
    let empty = out["day"].is_null() && out["month"].is_null();
    Ok((scope, name, (!empty).then_some(out)))
}

/// `GET /api/pipelines/budgets`: the budgets and their last changes.
pub(crate) async fn list_budgets(headers: HeaderMap) -> Response {
    // A budget covers the whole workspace's spend, so a member or worker held to less does not read it.
    let held = super::org::local_member_scope(&headers).is_some_and(|s| !s.is_global())
        || super::session_verbs::session_is_isolated(&super::session_verbs::hdr_worker(&headers));
    if held {
        return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "code": "outside_your_access", "error": "budgets cover the whole workspace"}))).into_response();
    }
    let conf = load(&crate::config::amux_home());
    let changes: Vec<&Value> = conf["changes"].as_array().map(|c| c.iter().rev().take(20).collect()).unwrap_or_default();
    Json(json!({"budgets": conf["budgets"].as_array().cloned().unwrap_or_default(), "changes": changes, "scopes": SCOPES, "locations": LOCATIONS,
        "at_max": {"notify": "warn at 80% and at 100%", "hold": "warn, and let new cloud checks wait. A running check is never stopped and none is skipped. The land gate does not read this yet, so today it only warns."}})).into_response()
}

/// `PUT /api/pipelines/budgets`: set or remove one. The owner's alone.
pub(crate) async fn put_budget(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Json(body): Json<Value>) -> Response {
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "pipelines_budget_refused", "change a pipelines budget") {
        return *r;
    }
    let (scope, name, next) = match parse_budget(&body) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "code": "bad_budget", "error": e}))).into_response(),
    };
    static WRITE: std::sync::LazyLock<tokio::sync::Mutex<()>> = std::sync::LazyLock::new(Default::default);
    let _one = WRITE.lock().await;
    let home = crate::config::amux_home();
    let file = path(&home);
    let mut conf = load(&home);
    if file.exists() && conf.as_object().is_none_or(|o| o.is_empty()) {
        // Writing over a file that did not parse would lose every budget in it.
        return (StatusCode::CONFLICT, Json(json!({"ok": false, "code": "budgets_unreadable", "error": format!("{} is not readable JSON; fix or move it first", file.display())}))).into_response();
    }
    let mut all = conf["budgets"].as_array().cloned().unwrap_or_default();
    let at = all.iter().position(|b| b["scope"] == json!(scope) && b["name"] == json!(name));
    let old = at.map(|i| all.remove(i)).unwrap_or(Value::Null);
    if let Some(b) = &next {
        all.insert(at.unwrap_or(all.len()), b.clone());
    }
    let by = super::attribution::decider(&headers);
    let change = json!({"at": crate::config::now_f64() as i64, "by": by, "scope": scope, "name": name, "old": old, "new": next});
    let mut changes = conf["changes"].as_array().cloned().unwrap_or_default();
    changes.push(change.clone());
    let keep = changes.len().saturating_sub(500);
    conf["budgets"] = json!(all);
    conf["changes"] = json!(changes.split_off(keep));
    let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
    let wrote = std::fs::create_dir_all(home.join("pipelines")).and_then(|_| std::fs::write(&tmp, format!("{conf:#}"))).and_then(|_| std::fs::rename(&tmp, &file));
    if let Err(e) = wrote {
        tracing::error!(error = %e, measured = false, n_considered = 1, verdict = "pipelines_budget_unsaved", "a budget the owner set could not be written");
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": "the budget could not be saved"}))).into_response();
    }
    super::pipelines_snapshot::clear();
    let item = if name.is_empty() { scope.clone() } else { format!("{scope}:{name}") };
    super::attribution::note(&state.store, "pipelines_budget", &item, if next.is_some() { "set" } else { "removed" }, &by, Some(format!("{} -> {}", change["old"], change["new"]))).await;
    tracing::info!(by = %by, item = %item, old = %change["old"], new = %change["new"], measured = true, n_considered = 1, verdict = "pipelines_budget_changed", "the owner changed a pipelines budget");
    Json(json!({"ok": true, "change": change})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86400;

    fn clock() -> Clock {
        // Ten days into a 30-day month.
        Clock { now: 40 * DAY, today: 39 * DAY + DAY / 2, yesterday: 38 * DAY + DAY / 2, month: 30 * DAY, next_month: 60 * DAY }
    }
    fn cost(at: i64, usd: f64) -> Cost {
        Cost { at, usd, location: "review", stage: "review", worker: "w".into(), repo: "o/r".into(), measured: true, what: String::new(), sha: String::new() }
    }

    #[test]
    fn a_maximum_warns_at_80_and_100_percent_and_projects_its_crossing() {
        let rows = [cost(31 * DAY, 40.0), cost(35 * DAY, 40.0)];
        let mine: Vec<&Cost> = rows.iter().collect();
        let at = |max: f64| judge(&mine, &json!({"month": {"max": max}}), "month", clock(), true);
        assert_eq!(at(300.0)["state"], json!("ok"));
        assert_eq!(at(300.0)["crosses_at"], Value::Null, "80 in 10 days is 240 in the month");
        assert_eq!((at(100.0)["state"].clone(), at(100.0)["share"].clone()), (json!("near"), json!(0.8)));
        assert_eq!(at(100.0)["crosses_at"], json!(30 * DAY + (100.0 / (80.0 / 10.0) * DAY as f64) as i64), "8 a day reaches 100 on day 12.5");
        assert_eq!((at(80.0)["state"].clone(), at(80.0)["crosses_at"].clone()), (json!("over"), Value::Null));
    }

    #[test]
    fn a_minimum_judges_a_finished_day_and_never_an_unmeasured_one() {
        let rows = [cost(39 * DAY, 5.0)];
        let mine: Vec<&Cost> = rows.iter().collect();
        let floor = |min: f64, measured| judge(&mine, &json!({"day": {"min": min}}), "day", clock(), measured);
        assert_eq!(floor(4.0, true)["state"], json!("ok"), "yesterday spent 5; this morning's 0 is not a stop");
        assert_eq!(floor(6.0, true)["state"], json!("under"));
        let u = floor(6.0, false);
        assert_eq!((u["state"].clone(), u["spent"].clone(), u["projected"].clone()), (json!("unmeasured"), Value::Null, Value::Null), "unmeasured is never 0 and never under");
    }

    #[test]
    fn a_run_is_paid_for_once_and_only_where_it_ran() {
        let r = |id: &str, run: &str, at: i64, usd: Option<f64>| Receipt { id: id.into(), worker: "w".into(), at, pool_run_secs: Some(3600), review_usd: usd, run_url: Some(format!("https://github.com/o/r/actions/runs/{run}")), ..Default::default() };
        let after = GKE_FROM + 7200;
        let rows = [r("a", "1", after, Some(1.5)), r("b", "1", after, None), r("c", "2", after, None), r("d", "3", GKE_FROM - 7200, None)];
        let runner = |id: &str| (id == "2").then(|| "amux-land-1-1".to_string());
        let c = costs(&rows, "o/r", &default_rates(), &runner, GKE_FROM - 5 * 3600, after + 60, &[]);
        let gke: Vec<f64> = c.iter().filter(|c| c.location == "gke").map(|c| c.usd).collect();
        assert_eq!(gke, [0.17], "run 1 once, run 2 was on Hetzner, run 3 was before GKE");
        let (mut pass, fail) = (r("e", "5", after, None), r("f", "6", after, None));
        pass.pass = true;
        let v = release_cost(&[&fail, &pass], Path::new("/nowhere"), &json!({}));
        assert_eq!((v["usd"].clone(), v["wasted_usd"].clone(), v["checks"].clone()), (json!(0.34), json!(0.17), json!(2)), "a failed try is part of what a release cost");
        assert_eq!(release_cost(&[], Path::new("/nowhere"), &json!({}))["usd"], Value::Null, "no try is not a free one");
        assert_eq!(c.iter().filter(|c| c.measured).map(|c| c.usd).collect::<Vec<_>>(), [1.5]);
        assert!(costs(&[], "o/r", &default_rates(), &runner, 0, after, &[GKE_FROM, GKE_FROM + DAY]).is_empty(), "no pool, no machines to pay for");
        let one = [r("z", "9", 0, None)];
        let standing = costs(&one, "o/r", &default_rates(), &runner, GKE_FROM - 100 * DAY, GKE_FROM + DAY, &[GKE_FROM - DAY, GKE_FROM, GKE_FROM + DAY]);
        let of = |l: &str| cents(sum(standing.iter().filter(|c| c.location == l)));
        assert_eq!((of("hetzner"), of("gke")), (4.5335, 2.6281), "138 a month for its last day, then four 200 GiB disks");
    }

    #[test]
    fn a_budget_is_checked_before_it_is_kept() {
        let ok = parse_budget(&json!({"scope": "group", "name": "infra", "day": {"max": 5}, "month": {"min": 1, "max": 90.5}, "at_max": "hold"})).map(|b| b.2);
        assert_eq!(ok, Ok(Some(json!({"scope": "group", "name": "infra", "at_max": "hold", "counts": "cloud", "day": {"min": null, "max": 5.0}, "month": {"min": 1.0, "max": 90.5}}))));
        assert_eq!(parse_budget(&json!({"scope": "workspace"})).map(|b| b.2), Ok(None), "no amounts removes it");
        for bad in [json!({"scope": "planet"}), json!({"scope": "group"}), json!({"scope": "workspace", "name": "x"}), json!({"scope": "location", "name": "moon", "day": {"max": 1}}),
            json!({"scope": "workspace", "day": {"max": -1}}), json!({"scope": "workspace", "day": {"max": "5"}}), json!({"scope": "workspace", "day": {"min": 9, "max": 3}}), json!({"scope": "workspace", "at_max": "stop"})] {
            assert!(parse_budget(&bad).is_err(), "{bad}");
        }
    }
}
