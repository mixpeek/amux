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
/// Numerical Recipes' erfc, good to 1.2e-7.
fn erfc(x: f64) -> f64 {
    let t = 1.0 / (1.0 + 0.5 * x);
    let c = [-1.26551223, 1.00002368, 0.37409196, 0.09678418, -0.18628806, 0.27886807, -1.13520398, 1.48851587, -0.82215223, 0.17087277];
    t * (-x * x + c.iter().rev().fold(0.0, |s, k| s * t + k)).exp()
}

/// Per version: people who saw it, and how many of them then did the goal.
/// Someone who saw two versions (a shared browser, a changed split) counts in neither.
pub fn test(c: &Connection, project: &str, q: &TestQuery, order: &[String], r: &Range) -> rusqlite::Result<Value> {
    let (data, partial) = rows(c, project, &[step(EXPOSURE), step(&q.goal.event)], &[], r)?;
    let mut seen: HashMap<&str, (String, bool)> = HashMap::new();
    let mut done: HashSet<&str> = HashSet::new();
    for x in &data {
        if x.event == EXPOSURE {
            let p: Value = serde_json::from_str(&x.props).unwrap_or_default();
            if let Some(v) = p["$variant"].as_str().filter(|_| p["$flag"] == q.flag.as_str()) {
                let e = seen.entry(&x.person).or_insert_with(|| (v.to_string(), false));
                e.1 |= e.0 != v;
            }
        }
        // Rows are in time order, so an exposure here came first.
        if q.goal.hit(x) && seen.contains_key(x.person.as_str()) {
            done.insert(&x.person);
        }
    }
    let mixed = seen.values().filter(|(_, m)| *m).count();
    let count = |v: &str| {
        let who: Vec<&str> = seen.iter().filter(|(_, (x, m))| x == v && !m).map(|(p, _)| *p).collect();
        (who.len() as u64, who.iter().filter(|p| done.contains(*p)).count() as u64)
    };
    let rate = |n: (u64, u64)| if n.0 == 0 { 0.0 } else { n.1 as f64 / n.0 as f64 };
    let base = order.first().map(|v| count(v)).unwrap_or_default();
    let list: Vec<Value> = order.iter().enumerate().map(|(i, v)| {
        let n = count(v);
        json!({"key": v, "people": n.0, "done": n.1, "rate": rate(n),
            "lift": (i > 0 && rate(base) > 0.0).then(|| rate(n) / rate(base) - 1.0), "p": if i > 0 { p_value(base, n) } else { None }})
    }).collect();
    Ok(json!({"versions": list, "mixed": mixed, "partial": partial, "n_considered": data.len()}))
}
