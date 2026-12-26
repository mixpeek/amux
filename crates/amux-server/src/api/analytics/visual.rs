//! Two questions with a picture for an answer: where people click on a page (a
//! heatmap), and which version of something did better (an A/B test).

use super::query::{rows, Filter, Range, Step};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const HEAT: &str = "$heatmap";
pub const EXPOSURE: &str = "$exposure";
/// A cell of the picture: one hundredth of the page's width, this many pixels down.
const ROW: i64 = 20;
const MAX_CELLS: usize = 20_000;

fn step(event: &str) -> Step {
    Step { event: event.into(), ..Default::default() }
}
fn is(key: &str, value: &str) -> Filter {
    Filter { key: key.into(), op: "is".into(), value: value.into() }
}
/// By the window's width, because that is what decides the layout.
fn device(width: i64) -> &'static str {
    match width { ..=599 => "phone", 600..=999 => "tablet", _ => "desktop" }
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct HeatQuery {
    /// `$pathname`. Empty lists the pages there are.
    pub path: String,
    /// phone | tablet | desktop
    pub device: String,
    pub days: u32,
}

/// Clicks on one page by where they landed, and how far down people got.
pub fn heat(c: &Connection, project: &str, q: &HeatQuery, r: &Range) -> rusqlite::Result<Value> {
    let only: Vec<Filter> = if q.path.is_empty() { vec![] } else { vec![is("$pathname", &q.path)] };
    let (data, partial) = rows(c, project, &[step(HEAT)], &only, r)?;
    if q.path.is_empty() {
        let mut pages: HashMap<String, (HashSet<&str>, usize)> = HashMap::new();
        for x in &data {
            let p: Value = serde_json::from_str(&x.props).unwrap_or_default();
            let e = pages.entry(p["$pathname"].as_str().unwrap_or("").to_string()).or_default();
            e.0.insert(&x.person);
            e.1 += p["$points"].as_array().map_or(0, Vec::len);
        }
        let mut list: Vec<(String, usize, usize)> = pages.into_iter().filter(|(p, _)| !p.is_empty()).map(|(p, (who, n))| (p, who.len(), n)).collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        list.truncate(200);
        return Ok(json!({"pages": list.iter().map(|(p, who, n)| json!({"path": p, "people": who, "clicks": n})).collect::<Vec<_>>(), "partial": partial, "n_considered": data.len()}));
    }
    let mut cells: BTreeMap<(i64, i64), u64> = BTreeMap::new();
    let mut rage = cells.clone();
    let (mut depth, mut heights, mut widths) = ([0u64; 10], vec![], vec![]);
    let (mut clicks, mut views) = (0u64, 0u64);
    let mut urls: HashMap<String, usize> = HashMap::new();
    for x in &data {
        let p: Value = serde_json::from_str(&x.props).unwrap_or_default();
        let w = p["$viewport_width"].as_i64().unwrap_or(0);
        if device(w) != q.device {
            continue;
        }
        views += 1;
        widths.push(w);
        heights.push(p["$page_height"].as_i64().unwrap_or(0).clamp(0, 60_000));
        // Without the visitor's own query. Anyone can send events, so an address is a web page or
        // nothing, and the one most visits name is the one shown.
        if let Some(u) = p["$current_url"].as_str().and_then(|u| url::Url::parse(u).ok()).filter(|u| ["http", "https"].contains(&u.scheme())) {
            *urls.entry(format!("{}{}", u.origin().ascii_serialization(), u.path())).or_default() += 1;
        }
        let seen = p["$scroll_depth"].as_f64().unwrap_or(0.0);
        for (i, d) in depth.iter_mut().enumerate() {
            // Row i is "got to (i + 1) * 10% of the page".
            *d += u64::from(seen * 10.0 + 1e-6 >= (i + 1) as f64);
        }
        for t in p["$points"].as_array().into_iter().flatten() {
            let (Some(px), Some(py)) = (t[0].as_f64(), t[1].as_f64()) else { continue };
            if !(0.0..=1.0).contains(&px) || !(0.0..=60_000.0).contains(&py) {
                continue;
            }
            let cell = (((px * 100.0) as i64).min(99), py as i64 / ROW);
            clicks += 1;
            *cells.entry(cell).or_default() += 1;
            if t[2] == 1 {
                *rage.entry(cell).or_default() += 1;
            }
        }
    }
    let mid = |v: &mut Vec<i64>| { v.sort_unstable(); v.get(v.len() / 2).copied().unwrap_or(0) };
    let url = urls.into_iter().max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0))).map(|(u, _)| u).unwrap_or_default();
    let mut list: Vec<((i64, i64), u64)> = cells.into_iter().collect();
    list.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let cut = list.len() > MAX_CELLS;
    list.truncate(MAX_CELLS);
    Ok(json!({"url": url, "views": views, "clicks": clicks, "row": ROW, "width": mid(&mut widths), "height": mid(&mut heights),
        "cells": list.iter().map(|((x, y), n)| json!([x, y, n, rage.get(&(*x, *y)).copied().unwrap_or(0)])).collect::<Vec<_>>(),
        "depth": depth.map(|n| if views == 0 { 0.0 } else { n as f64 / views as f64 }), "partial": partial || cut, "n_considered": data.len()}))
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct TestQuery {
    pub flag: String,
    pub goal: Step,
    /// Other things to watch, so a win does not hide a loss somewhere else.
    pub more: Vec<Step>,
    /// The smallest change worth finding, as a share of the rate now. 0 is 0.2.
    pub mde: f64,
    pub days: u32,
}

/// The chance that two versions with the same true rate differ this much (two-sided).
fn p_value(a: (u64, u64), b: (u64, u64)) -> Option<f64> {
    let (na, nb) = (a.0 as f64, b.0 as f64);
    let pool = (a.1 + b.1) as f64 / (na + nb);
    // The normal curve is only right with enough of both outcomes in each version.
    if [na * pool, nb * pool, na * (1.0 - pool), nb * (1.0 - pool)].iter().any(|n| n.is_nan() || *n < 5.0) {
        return None;
    }
    let z = (b.1 as f64 / nb - a.1 as f64 / na) / (pool * (1.0 - pool) * (1.0 / na + 1.0 / nb)).sqrt();
    Some(erfc(z.abs() / std::f64::consts::SQRT_2))
}
/// Numerical Recipes' erfc, good to 1.2e-7. For x >= 0.
fn erfc(x: f64) -> f64 {
    let t = 1.0 / (1.0 + 0.5 * x);
    let c = [-1.26551223, 1.00002368, 0.37409196, 0.09678418, -0.18628806, 0.27886807, -1.13520398, 1.48851587, -0.82215223, 0.17087277];
    t * (-x * x + c.iter().rev().fold(0.0, |s, k| s * t + k)).exp()
}
/// How often a number from the normal curve is under z.
fn under(z: f64) -> f64 {
    let half = erfc(z.abs() / std::f64::consts::SQRT_2) / 2.0;
    if z < 0.0 { half } else { 1.0 - half }
}
/// The chance of a chi-squared this big or bigger with `k` degrees of freedom.
fn chi_over(x: f64, k: usize) -> f64 {
    let h = x / 2.0;
    let (mut sum, mut term) = if k % 2 == 0 { (0.0, 1.0) } else { (0.0, (h / std::f64::consts::PI).sqrt() * 2.0) };
    for i in 0..k / 2 {
        sum += term;
        term *= h / (i as f64 + if k % 2 == 0 { 1.0 } else { 1.5 });
    }
    (-h).exp() * sum + if k % 2 == 0 { 0.0 } else { erfc(h.sqrt()) }
}
/// The chance of a split this uneven when it was meant to be `shares`. Under 0.001, who
/// got which version is broken and so is the result (PostHog's limit and its 100 people).
fn split_chance(n: &[u64], shares: &[f64]) -> Option<f64> {
    let (all, sum) = (n.iter().sum::<u64>() as f64, shares.iter().sum::<f64>());
    let used: Vec<(f64, f64)> = n.iter().zip(shares).filter(|(_, s)| **s > 0.0).map(|(n, s)| (*n as f64, all * s / sum)).collect();
    if all < 100.0 || used.len() < 2 {
        return None;
    }
    Some(chi_over(used.iter().map(|(n, e)| (n - e).powi(2) / e).sum(), used.len() - 1))
}

/// One version's people and what each of them did.
#[derive(Default, Clone, Copy)]
struct Arm {
    n: f64,
    sum: f64,
    sq: f64,
    did: u64,
}
impl Arm {
    fn mean(&self) -> f64 {
        if self.n > 0.0 { self.sum / self.n } else { 0.0 }
    }
    fn var(&self) -> f64 {
        if self.n > 1.0 { ((self.sq - self.sum * self.sum / self.n) / (self.n - 1.0)).max(0.0) } else { 0.0 }
    }
}
/// Against the first version: the change, its likely range (95%), the chance it is really
/// higher, and how often luck alone does this.
fn against(a: &Arm, b: &Arm, counts: bool) -> (Option<f64>, Option<[f64; 2]>, Option<f64>, Option<f64>) {
    let (ma, mb) = (a.mean(), b.mean());
    if ma <= 0.0 || a.n < 1.0 || b.n < 1.0 {
        return (None, None, None, None);
    }
    let (ea, eb) = (a.var() / a.n, b.var() / b.n);
    let lift = mb / ma - 1.0;
    let sure = a.n >= 50.0 && b.n >= 50.0 && ea + eb > 0.0;
    let wide = 1.96 * (eb / (ma * ma) + mb * mb * ea / ma.powi(4)).sqrt();
    let z = (mb - ma) / (ea + eb).sqrt();
    let p = if counts { p_value((a.n as u64, a.did), (b.n as u64, b.did)) } else { sure.then(|| erfc(z.abs() / std::f64::consts::SQRT_2)) };
    (Some(lift), sure.then_some([lift - wide, lift + wide]), sure.then(|| under(z)), p)
}

/// Per version: people who saw it, and what they then did.
/// Someone who saw two versions (a shared browser, a changed split) counts in neither.
pub fn test(c: &Connection, project: &str, q: &TestQuery, order: &[(String, f64)], r: &Range) -> rusqlite::Result<Value> {
    let goals: Vec<&Step> = std::iter::once(&q.goal).chain(&q.more).collect();
    let wanted: Vec<Step> = std::iter::once(step(EXPOSURE)).chain(goals.iter().map(|g| step(&g.event))).collect();
    let (data, partial) = rows(c, project, &wanted, &[], r)?;
    let mut seen: HashMap<&str, (String, bool)> = HashMap::new();
    // What each person did after seeing it, for each goal.
    let mut did: Vec<HashMap<&str, f64>> = vec![HashMap::new(); goals.len()];
    for x in &data {
        if x.event == EXPOSURE {
            let p: Value = serde_json::from_str(&x.props).unwrap_or_default();
            if let Some(v) = p["$variant"].as_str().filter(|_| p["$flag"] == q.flag.as_str()) {
                let e = seen.entry(&x.person).or_insert_with(|| (v.to_string(), false));
                e.1 |= e.0 != v;
            }
        }
        // Rows are in time order, so an exposure here came first.
        if !seen.contains_key(x.person.as_str()) {
            continue;
        }
        for (g, d) in goals.iter().zip(did.iter_mut()).filter(|(g, _)| g.hit(x)) {
            let n = match g.math.as_str() {
                "sum" => { let p: Value = serde_json::from_str(&x.props).unwrap_or_default(); p[&g.prop].as_f64().or_else(|| p[&g.prop].as_str().and_then(|t| t.parse().ok())).unwrap_or(0.0) }
                _ => 1.0,
            };
            *d.entry(&x.person).or_default() += n;
        }
    }
    let mixed = seen.values().filter(|(_, m)| *m).count();
    let arms = |i: usize| -> Vec<Arm> {
        // Reaching it at all, unless the goal is how many times or how much.
        let counts = !["total", "sum"].contains(&goals[i].math.as_str());
        order.iter().map(|(v, _)| seen.iter().filter(|(_, (x, m))| x == v && !m).fold(Arm::default(), |mut a, (who, _)| {
            let n = did[i].get(who).copied();
            let y = if counts { f64::from(u8::from(n.is_some())) } else { n.unwrap_or(0.0) };
            a.n += 1.0;
            a.sum += y;
            a.sq += y * y;
            a.did += u64::from(n.is_some());
            a
        })).collect()
    };
    let versions = |i: usize| -> Vec<Value> {
        let (list, counts) = (arms(i), !["total", "sum"].contains(&goals[i].math.as_str()));
        list.iter().enumerate().map(|(k, a)| {
            let (lift, range, chance, p) = if k > 0 { against(&list[0], a, counts) } else { (None, None, None, None) };
            json!({"key": order[k].0, "people": a.n as u64, "done": a.did, "rate": a.mean(), "lift": lift, "range": range, "chance": chance, "p": p})
        }).collect()
    };
    let main = arms(0);
    // People each version needs to find a change of `mde`: 16 variance / difference^2,
    // which is right 80% of the time at 95%.
    let mde = if q.mde > 0.0 { q.mde } else { 0.2 };
    let needed = main.first().filter(|a| a.n >= 50.0 && a.mean() > 0.0 && a.var() > 0.0).map(|a| (16.0 * a.var() / (mde * a.mean()).powi(2)).ceil() as u64);
    let n: Vec<u64> = main.iter().map(|a| a.n as u64).collect();
    Ok(json!({"versions": versions(0), "more": (1..goals.len()).map(|i| json!({"name": goals[i].name(), "math": goals[i].math, "versions": versions(i)})).collect::<Vec<_>>(),
        "mde": mde, "needed": needed, "split_p": split_chance(&n, &order.iter().map(|o| o.1).collect::<Vec<_>>()), "mixed": mixed, "partial": partial, "n_considered": data.len()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_curves_match_the_tables() {
        for (x, k, want) in [(3.841, 1, 0.05), (5.991, 2, 0.05), (7.815, 3, 0.05), (9.488, 4, 0.05), (10.828, 1, 0.001)] {
            assert!((chi_over(x, k) - want).abs() < want * 0.01, "{x} {k}: {}", chi_over(x, k));
        }
        assert!((under(1.6449) - 0.95).abs() < 1e-4 && (under(-1.96) - 0.025).abs() < 1e-4);
        assert_eq!(split_chance(&[40, 40], &[50.0, 50.0]), None, "too few to say");
        assert!(split_chance(&[500, 510], &[50.0, 50.0]).unwrap() > 0.5);
        assert!(split_chance(&[900, 700], &[50.0, 50.0]).unwrap() < 0.001);
        assert!(split_chance(&[900, 100], &[90.0, 10.0]).unwrap() > 0.9);
    }
}
