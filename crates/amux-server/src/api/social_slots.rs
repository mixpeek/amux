//! Posting time slots and per-account analytics (routed by api/social.rs).
//!
//! A slot schedule is a weekly list of local times for one (platform,
//! account), e.g. weekdays at 09:00 and 13:00, in an IANA time zone or the
//! server's local zone. `POST /api/social/posts` with `scheduled_at: "next"`
//! (or `slot: true`) puts each platform's draft into that account's next free
//! slot: one no queued, held or publishing `social_queue` row already sits in.
//! The pick happens inside the queue write, so two requests racing for the
//! same slot get different ones.
//!
//! - `GET  /api/social/slots` - every account with a schedule.
//! - `GET  /api/social/slots/{platform}/{account}` - one schedule and its next free slot.
//! - `PUT  /api/social/slots/{platform}/{account}` - `{times: ["mon 09:00", ...]}`
//!   or `{days: ["weekdays"], times: ["09:00", "13:00"]}`, `tz?`. An empty list clears it.
//! - `GET  /api/social/analytics?platform=&account=&days=30` - the stored
//!   metrics windows summed per account, with one row per post.
//!
//! The account `_` in a path is the empty account (a platform posting with no
//! named account).

use super::social;
use super::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

/// Day names in slot text, Monday first (jiff's `to_monday_zero_offset`).
pub const DAYS: &[&str] = &["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// How far ahead a free slot is looked for.
pub const HORIZON_DAYS: i64 = 182;

/// Queue states that occupy a slot: the post is still going to go out.
const OCCUPYING: &str = "('queued', 'held', 'publishing')";

/// One weekly slot: a weekday (0 = Monday) and a minute of the local day.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Slot {
    pub day: u8,
    pub minute: u16,
}

impl Slot {
    pub fn text(&self) -> String {
        format!("{} {:02}:{:02}", DAYS[self.day as usize], self.minute / 60, self.minute % 60)
    }
}

/// The days a word names: a day (`mon`, `monday`), `weekdays`, `weekends`,
/// `daily` (also `every day`, `all`).
fn days_of(word: &str) -> Option<Vec<u8>> {
    let w = word.trim().to_ascii_lowercase();
    match w.as_str() {
        "weekdays" | "weekday" => Some((0..5).collect()),
        "weekends" | "weekend" => Some(vec![5, 6]),
        "daily" | "every day" | "everyday" | "all" | "*" => Some((0..7).collect()),
        _ => {
            let full = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
            DAYS.iter()
                .zip(full.iter())
                .position(|(short, long)| w == *short || w == *long || (w.len() >= 3 && long.starts_with(w.as_str())))
                .map(|i| vec![i as u8])
        }
    }
}

/// `HH:MM` (24-hour) as a minute of the day.
fn minute_of(t: &str) -> Option<u16> {
    let (h, m) = t.trim().split_once(':')?;
    let (h, m): (u16, u16) = (h.trim().parse().ok()?, m.trim().parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// One `"<days> HH:MM"` entry (a bare `HH:MM` is every day).
fn parse_entry(entry: &str) -> Result<Vec<Slot>, String> {
    let e = entry.trim();
    let (days, time) = match e.rsplit_once(char::is_whitespace) {
        Some((d, t)) => (days_of(d).ok_or_else(|| format!("{d:?} is not a day (mon..sun, weekdays, weekends, daily)"))?, t),
        None => ((0..7).collect(), e),
    };
    let minute = minute_of(time).ok_or_else(|| format!("{time:?} is not a 24-hour HH:MM time"))?;
    Ok(days.into_iter().map(|day| Slot { day, minute }).collect())
}

fn strings(v: Option<&Value>) -> Result<Vec<String>, String> {
    match v {
        None | Some(Value::Null) => Ok(vec![]),
        // One string may hold several entries: "mon 09:00, tue 13:00".
        Some(Value::String(s)) => Ok(s.split([',', ';', '\n']).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| x.as_str().map(|s| s.trim().to_string()).ok_or_else(|| "times and days are lists of strings".to_string()))
            .filter(|r| r.as_ref().map(|s| !s.is_empty()).unwrap_or(true))
            .collect(),
        Some(_) => Err("times and days are lists of strings".into()),
    }
}

/// A schedule from a request body: `{times: ["mon 09:00", ...]}` or
/// `{days: [...], times: ["09:00", ...]}`. Sorted and deduplicated.
pub fn parse_slots(body: &Value) -> Result<Vec<Slot>, String> {
    let times = strings(body.get("times"))?;
    let days = strings(body.get("days"))?;
    let mut out = Vec::new();
    if days.is_empty() {
        for t in &times {
            out.extend(parse_entry(t)?);
        }
    } else {
        let mut ds = Vec::new();
        for d in &days {
            ds.extend(days_of(d).ok_or_else(|| format!("{d:?} is not a day (mon..sun, weekdays, weekends, daily)"))?);
        }
        for t in &times {
            let minute = minute_of(t).ok_or_else(|| format!("{t:?} is not a 24-hour HH:MM time (the days are given separately)"))?;
            out.extend(ds.iter().map(|&day| Slot { day, minute }));
        }
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// A zone by IANA name; `''` is the server's local zone.
pub fn zone(name: &str) -> Result<jiff::tz::TimeZone, String> {
    let n = name.trim();
    if n.is_empty() || n.eq_ignore_ascii_case("local") {
        return Ok(jiff::tz::TimeZone::system());
    }
    jiff::tz::TimeZone::get(n).map_err(|_| format!("tz {n:?} is not a time zone (use a name like America/New_York, or leave it empty for the server's zone)"))
}

fn zone_label(tz: &jiff::tz::TimeZone) -> String {
    tz.iana_name().map(String::from).unwrap_or_else(|| "server local".into())
}

/// A time as local text in `tz`, for replies and the log.
pub fn local_text(t: i64, tz: &jiff::tz::TimeZone) -> String {
    jiff::Timestamp::from_second(t)
        .map(|ts| ts.to_zoned(tz.clone()).strftime("%a %Y-%m-%d %H:%M %Z").to_string())
        .unwrap_or_default()
}

/// The first slot after `now` whose minute is not in `taken` (epoch minutes),
/// looking `horizon_days` ahead. A slot in a DST gap moves to the next valid time.
pub fn next_free(slots: &[Slot], tz: &jiff::tz::TimeZone, now: i64, taken: &HashSet<i64>, horizon_days: i64) -> Option<i64> {
    if slots.is_empty() {
        return None;
    }
    let today = jiff::Timestamp::from_second(now).ok()?.to_zoned(tz.clone()).date();
    let mut sorted = slots.to_vec();
    sorted.sort_unstable_by_key(|s| s.minute);
    for d in 0..horizon_days {
        let Ok(date) = today.checked_add(jiff::Span::new().days(d)) else { break };
        let wd = date.weekday().to_monday_zero_offset() as u8;
        for s in sorted.iter().filter(|s| s.day == wd) {
            let dt = date.at((s.minute / 60) as i8, (s.minute % 60) as i8, 0, 0);
            let Ok(z) = dt.to_zoned(tz.clone()) else { continue };
            let t = z.timestamp().as_second();
            if t > now && !taken.contains(&t.div_euclid(60)) {
                return Some(t);
            }
        }
    }
    None
}

/// A stored schedule: its slots and zone name, or `None` when the account has none.
pub fn load(conn: &rusqlite::Connection, platform: &str, account: &str) -> Option<(Vec<Slot>, String)> {
    let (times, tz): (String, String) = conn
        .query_row("SELECT times, tz FROM social_slots WHERE platform = ?1 AND account = ?2", rusqlite::params![platform, account], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .ok()?;
    let list: Vec<String> = serde_json::from_str(&times).unwrap_or_default();
    let slots = parse_slots(&json!({"times": list})).unwrap_or_default();
    (!slots.is_empty()).then_some((slots, tz))
}

/// Epoch minutes an account's still-going-out queue rows sit in, from `now` on.
pub fn taken(conn: &rusqlite::Connection, platform: &str, account: &str, now: i64) -> HashSet<i64> {
    let sql = format!("SELECT scheduled_at FROM social_queue WHERE platform = ?1 AND account = ?2 AND scheduled_at >= ?3 AND status IN {OCCUPYING}");
    conn.prepare(&sql)
        .and_then(|mut st| Ok(st.query_map(rusqlite::params![platform, account, now - 60], |r| r.get::<_, i64>(0))?.flatten().map(|t| t.div_euclid(60)).collect()))
        .unwrap_or_default()
}

/// Why an account cannot take a slotted post, or `None` when it can.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    NoSlots,
    BadZone(String),
    Full,
}

impl Refusal {
    /// A stable name for the reply's `refusal` field.
    pub fn kind(&self) -> &'static str {
        match self {
            Refusal::NoSlots => "no_slots",
            Refusal::BadZone(_) => "bad_zone",
            Refusal::Full => "slots_full",
        }
    }

    pub fn message(&self, platform: &str, account: &str) -> String {
        let who = if account.is_empty() { format!("{platform} (no account)") } else { format!("{platform} account {account}") };
        let path_acct = if account.is_empty() { "_" } else { account };
        match self {
            Refusal::NoSlots => format!("{who} has no posting slots; set them with PUT /api/social/slots/{platform}/{path_acct} {{\"times\": [\"weekdays 09:00\"]}}, or give scheduled_at a time"),
            Refusal::BadZone(e) => format!("{who}: {e}"),
            Refusal::Full => format!("every posting slot for {who} in the next {HORIZON_DAYS} days is taken; add slots or give scheduled_at a time"),
        }
    }
}

/// The next free slot for an account. `tz_override` (the request's) wins over
/// the stored zone; neither means the server's zone.
pub fn pick(conn: &rusqlite::Connection, platform: &str, account: &str, tz_override: Option<&str>, now: i64) -> Result<(i64, jiff::tz::TimeZone, usize), Refusal> {
    let (slots, stored_tz) = load(conn, platform, account).ok_or(Refusal::NoSlots)?;
    let tz = zone(tz_override.filter(|t| !t.trim().is_empty()).unwrap_or(&stored_tz)).map_err(Refusal::BadZone)?;
    let t = next_free(&slots, &tz, now, &taken(conn, platform, account, now), HORIZON_DAYS).ok_or(Refusal::Full)?;
    Ok((t, tz, slots.len()))
}

fn path_account(a: &str) -> String {
    if a == "_" { String::new() } else { a.to_string() }
}

fn schedule_json(conn: &rusqlite::Connection, platform: &str, account: &str, now: i64) -> Value {
    let stored: Option<(String, String, i64)> = conn
        .query_row("SELECT times, tz, updated_at FROM social_slots WHERE platform = ?1 AND account = ?2", rusqlite::params![platform, account], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .ok();
    let (times, tz, updated_at) = stored.unwrap_or_else(|| ("[]".into(), String::new(), 0));
    let times: Vec<String> = serde_json::from_str(&times).unwrap_or_default();
    let next = pick(conn, platform, account, None, now).ok();
    let zone_now = zone(&tz).ok();
    json!({
        "platform": platform, "account": account, "times": times, "tz": tz,
        "tz_effective": zone_now.as_ref().map(zone_label),
        "updated_at": if updated_at > 0 { json!(updated_at) } else { Value::Null },
        "next_free": next.as_ref().map(|(t, _, _)| *t),
        "next_free_local": next.as_ref().map(|(t, z, _)| local_text(*t, z)),
    })
}

pub async fn list_slots(State(state): State<AppState>) -> Response {
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return social::err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    };
    let keys: Vec<(String, String)> = conn
        .prepare("SELECT platform, account FROM social_slots ORDER BY platform, account")
        .and_then(|mut st| Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.flatten().collect()))
        .unwrap_or_default();
    let now = social::now();
    let rows: Vec<Value> = keys.iter().map(|(p, a)| schedule_json(&conn, p, a, now)).collect();
    Json(json!({"measured": true, "n_considered": rows.len(), "slots": rows})).into_response()
}

pub async fn get_slots(State(state): State<AppState>, Path((platform, account)): Path<(String, String)>) -> Response {
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return social::err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    };
    Json(schedule_json(&conn, &platform, &path_account(&account), social::now())).into_response()
}

pub async fn put_slots(State(state): State<AppState>, Path((platform, account)): Path<(String, String)>, Json(body): Json<Value>) -> Response {
    if !super::social_publish::PUBLISHERS.contains(&platform.as_str()) {
        return social::err(StatusCode::BAD_REQUEST, format!("{platform} has no publisher; slots are for {}", super::social_publish::PUBLISHERS.join(", ")));
    }
    let account = path_account(&account);
    let slots = match parse_slots(&body) {
        Ok(s) => s,
        Err(e) => return social::err(StatusCode::BAD_REQUEST, e),
    };
    let tz = body.get("tz").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if let Err(e) = zone(&tz) {
        return social::err(StatusCode::BAD_REQUEST, e);
    }
    let texts: Vec<String> = slots.iter().map(Slot::text).collect();
    let n = texts.len();
    let (p, a, t, z) = (platform.clone(), account.clone(), serde_json::to_string(&texts).unwrap_or_else(|_| "[]".into()), tz);
    let written = state
        .store
        .write_async(move |conn| {
            if n == 0 {
                conn.execute("DELETE FROM social_slots WHERE platform = ?1 AND account = ?2", rusqlite::params![p, a])?;
            } else {
                conn.execute(
                    "INSERT INTO social_slots (platform, account, times, tz, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(platform, account) DO UPDATE SET times = ?3, tz = ?4, updated_at = ?5",
                    rusqlite::params![p, a, t, z, social::now()],
                )?;
            }
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    if let Err(e) = written {
        return social::err(StatusCode::INTERNAL_SERVER_ERROR, format!("slots write failed: {e}"));
    }
    tracing::info!(platform = %platform, account = %account, n_slots = n, measured = true, n_considered = n, verdict = "social_slots_set", "social posting slots set");
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return social::err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    };
    let mut reply = schedule_json(&conn, &platform, &account, social::now());
    reply["ok"] = json!(true);
    Json(reply).into_response()
}

// ── Analytics ───────────────────────────────────────────────────────────────

/// The figures summed per account, and the keys each platform reports them
/// under (first present wins): X calls shares retweets, Instagram calls
/// reach what YouTube calls views, and so on.
pub const METRICS: &[(&str, &[&str])] = &[
    ("impressions", &["impressions", "views", "reach"]),
    ("likes", &["likes", "reactions"]),
    ("comments", &["comments", "replies"]),
    ("shares", &["shares", "reposts", "retweets"]),
    ("saves", &["saves", "saved", "bookmarks"]),
];

/// One post's figures from a window's stored metrics: each canonical figure,
/// or null when the platform did not report it.
pub fn normalize(m: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for (name, keys) in METRICS {
        let v = keys.iter().find_map(|k| m.get(*k).and_then(Value::as_i64));
        out.insert((*name).into(), v.map(Value::from).unwrap_or(Value::Null));
    }
    Value::Object(out)
}

/// One account's running totals: posts, measured posts, each figure's sum and
/// how many measured posts reported it.
#[derive(Default)]
struct Tally {
    posts: i64,
    measured: i64,
    sums: BTreeMap<&'static str, i64>,
    seen: BTreeMap<&'static str, i64>,
}

#[derive(Deserialize, Default)]
pub struct AnalyticsQuery {
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub days: Option<i64>,
}

/// Posts made since `now - days`, each with its latest measured window
/// (7d, else 72h, else 24h), and the per-account totals over them.
pub fn analytics(conn: &rusqlite::Connection, q: &AnalyticsQuery, now: i64) -> rusqlite::Result<Value> {
    let days = q.days.unwrap_or(30).clamp(1, 3650);
    let since = now - days * 86_400;
    let platform = q.platform.clone().filter(|s| !s.is_empty());
    let account = q.account.clone().filter(|s| !s.is_empty());
    let mut st = conn.prepare(
        "SELECT id, platform, account, post_id, url, caption, title, posted_at FROM social_posts
         WHERE posted_at >= ?1 AND (?2 IS NULL OR platform = ?2) AND (?3 IS NULL OR account = ?3)
         ORDER BY posted_at DESC LIMIT 5000",
    )?;
    type PostRow = (i64, String, String, String, String, String, String, i64);
    let posts: Vec<PostRow> = st
        .query_map(rusqlite::params![since, platform, account], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
        })?
        .flatten()
        .collect();
    let mut win = conn.prepare("SELECT win, metrics FROM social_post_metrics WHERE post_row = ?1 AND measured = 1")?;
    let mut rows = Vec::new();
    let mut totals: BTreeMap<(String, String), Tally> = BTreeMap::new();
    for (id, plat, acct, post_id, url, caption, title, posted_at) in posts {
        let snaps: BTreeMap<String, Value> = win
            .query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .flatten()
            .map(|(w, m)| (w, serde_json::from_str(&m).unwrap_or(Value::Null)))
            .collect();
        let best = ["7d", "72h", "24h"].iter().find_map(|w| snaps.get(*w).map(|m| (*w, m)));
        let entry = totals.entry((plat.clone(), acct.clone())).or_default();
        entry.posts += 1;
        let figures = best.map(|(_, m)| normalize(m));
        if let Some(f) = &figures {
            entry.measured += 1;
            for (name, _) in METRICS {
                if let Some(n) = f[*name].as_i64() {
                    *entry.sums.entry(*name).or_insert(0) += n;
                    *entry.seen.entry(*name).or_insert(0) += 1;
                }
            }
        }
        let head: String = if caption.trim().is_empty() { title } else { caption }.chars().take(120).collect::<String>().replace('\n', " ");
        rows.push(json!({
            "id": id, "platform": plat, "account": acct, "post_id": post_id, "url": url, "caption_head": head,
            "posted_at": posted_at, "measured": figures.is_some(), "window": best.map(|(w, _)| w),
            "metrics": figures.unwrap_or(Value::Null),
        }));
    }
    let accounts: Vec<Value> = totals
        .into_iter()
        .map(|((plat, acct), Tally { posts: n, measured, sums, seen })| {
            let mut t = serde_json::Map::new();
            for (name, _) in METRICS {
                // A figure no measured post reported is null, never 0.
                t.insert((*name).into(), sums.get(name).copied().map(Value::from).unwrap_or(Value::Null));
            }
            json!({"platform": plat, "account": acct, "posts": n, "measured_posts": measured, "totals": t,
                "reported_by": seen.into_iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<serde_json::Map<_, _>>()})
        })
        .collect();
    Ok(json!({
        "measured": true, "n_considered": rows.len(), "days": days, "since": since,
        "metrics": METRICS.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
        "window_rule": "each post counts its latest measured window: 7d, else 72h, else 24h",
        "accounts": accounts, "posts": rows,
    }))
}

pub async fn analytics_route(State(state): State<AppState>, Query(q): Query<AnalyticsQuery>) -> Response {
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return social::err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    };
    match analytics(&conn, &q, social::now()) {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "measured": false, "why_unmeasured": e.to_string()}))).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../migrations/0134_social_posts.sql")).unwrap();
        conn.execute_batch(include_str!("../../migrations/0138_social_queue.sql")).unwrap();
        conn.execute_batch(include_str!("../../migrations/0192_social_slots.sql")).unwrap();
        conn
    }

    fn at(s: &str, tz: &str) -> i64 {
        let dt: jiff::civil::DateTime = s.parse().unwrap();
        dt.to_zoned(jiff::tz::TimeZone::get(tz).unwrap()).unwrap().timestamp().as_second()
    }

    #[test]
    fn slot_text_parses_in_every_form() {
        let w = parse_slots(&json!({"times": ["weekdays 09:00", "weekdays 13:00"]})).unwrap();
        assert_eq!(w.len(), 10);
        assert_eq!(w[0].text(), "mon 09:00");
        let same = parse_slots(&json!({"days": ["weekdays"], "times": ["13:00", "09:00"]})).unwrap();
        assert_eq!(w, same, "the two shapes agree");
        assert_eq!(parse_slots(&json!({"times": "mon 09:00, Tuesday 13:30"})).unwrap().iter().map(Slot::text).collect::<Vec<_>>(), ["mon 09:00", "tue 13:30"]);
        assert_eq!(parse_slots(&json!({"times": ["08:00"]})).unwrap().len(), 7, "a bare time is every day");
        assert_eq!(parse_slots(&json!({"times": ["mon 9:00", "mon 09:00"]})).unwrap().len(), 1, "duplicates fold");
        assert!(parse_slots(&json!({"times": ["funday 09:00"]})).unwrap_err().contains("not a day"));
        assert!(parse_slots(&json!({"times": ["mon 25:00"]})).unwrap_err().contains("HH:MM"));
        assert!(parse_slots(&json!({"days": ["mon"], "times": ["tue 09:00"]})).is_err());
        assert!(parse_slots(&json!({"times": []})).unwrap().is_empty());
    }

    #[test]
    fn the_next_free_slot_skips_taken_ones_and_wraps_to_next_week() {
        let utc = jiff::tz::TimeZone::UTC;
        let slots = parse_slots(&json!({"times": ["mon 09:00", "mon 13:00"]})).unwrap();
        // 2026-11-30 is a Monday.
        let now = at("2026-11-30T10:00", "UTC");
        assert_eq!(next_free(&slots, &utc, now, &HashSet::new(), HORIZON_DAYS), Some(at("2026-11-30T13:00", "UTC")));
        let taken: HashSet<i64> = [at("2026-11-30T13:00", "UTC") / 60].into();
        assert_eq!(next_free(&slots, &utc, now, &taken, HORIZON_DAYS), Some(at("2026-12-07T09:00", "UTC")), "wraps to next Monday 09:00");
        assert_eq!(next_free(&slots, &utc, at("2026-11-30T13:00", "UTC"), &HashSet::new(), HORIZON_DAYS), Some(at("2026-12-07T09:00", "UTC")),
            "a slot at this very second is past");
        assert_eq!(next_free(&[], &utc, now, &HashSet::new(), HORIZON_DAYS), None);
        let all: HashSet<i64> = (0..30).map(|w| at("2026-12-07T09:00", "UTC") / 60 + w * 7 * 1440).chain([at("2026-11-30T13:00", "UTC") / 60]).collect();
        let mon9 = parse_slots(&json!({"times": ["mon 09:00"]})).unwrap();
        assert_eq!(next_free(&mon9, &utc, now, &all, 28), None, "nothing free inside the horizon");
    }

    #[test]
    fn slots_are_local_to_their_zone() {
        let slots = parse_slots(&json!({"times": ["mon 09:00"]})).unwrap();
        let ny = jiff::tz::TimeZone::get("America/New_York").unwrap();
        // 13:00 UTC on Monday is 08:00 in New York: 09:00 there is still ahead today.
        let now = at("2026-11-30T13:00", "UTC");
        assert_eq!(next_free(&slots, &ny, now, &HashSet::new(), HORIZON_DAYS), Some(at("2026-11-30T14:00", "UTC")));
        assert_eq!(next_free(&slots, &jiff::tz::TimeZone::UTC, now, &HashSet::new(), HORIZON_DAYS), Some(at("2026-12-07T09:00", "UTC")));
        assert!(zone("").is_ok(), "empty is the server's zone");
        assert!(zone("Mars/Olympus").unwrap_err().contains("not a time zone"));
    }

    #[test]
    fn pick_reads_the_queue_and_refuses_an_account_with_no_slots() {
        let conn = db();
        let now = at("2026-11-30T10:00", "UTC");
        assert_eq!(pick(&conn, "x", "amux", None, now).unwrap_err(), Refusal::NoSlots);
        assert!(Refusal::NoSlots.message("x", "amux").contains("PUT /api/social/slots/x/amux"));
        conn.execute("INSERT INTO social_slots (platform, account, times, tz, updated_at) VALUES ('x', 'amux', '[\"mon 13:00\", \"tue 09:00\"]', 'UTC', 1)", []).unwrap();
        let (t, _, n) = pick(&conn, "x", "amux", None, now).unwrap();
        assert_eq!((t, n), (at("2026-11-30T13:00", "UTC"), 2));
        let q = |status: &str, when: i64, account: &str| {
            conn.execute(
                "INSERT INTO social_queue (group_id, platform, account, draft, scheduled_at, next_attempt_at, status, created_at, updated_at) VALUES ('g', 'x', ?1, '{}', ?2, ?2, ?3, 1, 1)",
                rusqlite::params![account, when, status],
            ).unwrap();
        };
        q("cancelled", t, "amux");
        q("queued", t, "other");
        assert_eq!(pick(&conn, "x", "amux", None, now).unwrap().0, t, "a cancelled row and another account's row leave the slot free");
        q("held", t, "amux");
        assert_eq!(pick(&conn, "x", "amux", None, now).unwrap().0, at("2026-12-01T09:00", "UTC"), "a held row takes its slot");
        let (t2, _, _) = pick(&conn, "x", "amux", Some("America/New_York"), now).unwrap();
        assert_eq!(t2, at("2026-11-30T13:00", "America/New_York"), "the request's zone wins over the stored one");
        assert!(matches!(pick(&conn, "x", "amux", Some("Nope/Zone"), now), Err(Refusal::BadZone(_))));
    }

    #[test]
    fn analytics_sums_each_posts_latest_window_per_account() {
        let conn = db();
        let now = 10_000_000;
        let post = |id: i64, platform: &str, account: &str, posted: i64| {
            conn.execute("INSERT INTO social_posts (id, platform, account, post_id, caption, posted_at) VALUES (?1, ?2, ?3, ?4, 'cap', ?5)",
                rusqlite::params![id, platform, account, format!("p{id}"), posted]).unwrap();
        };
        let snap = |id: i64, win: &str, m: Value, measured: i64| {
            conn.execute("INSERT INTO social_post_metrics (post_row, win, fetched_at, metrics, measured, attempts) VALUES (?1, ?2, 1, ?3, ?4, 1)",
                rusqlite::params![id, win, m.to_string(), measured]).unwrap();
        };
        post(1, "x", "amux", now - 86_400 * 8);
        post(2, "x", "amux", now - 86_400 * 2);
        post(3, "instagram", "amux", now - 86_400);
        post(4, "x", "amux", now - 86_400 * 40);
        post(5, "x", "amux", now - 3600);
        snap(1, "24h", json!({"views": 100, "likes": 1, "replies": 1, "retweets": 1}), 1);
        snap(1, "7d", json!({"impressions": 500, "views": 500, "likes": 10, "replies": 2, "retweets": 3, "bookmarks": 4}), 1);
        snap(2, "24h", json!({"impressions": 50, "likes": 5, "comments": 1, "shares": 0}), 1);
        snap(2, "72h", Value::Null, 0);
        snap(3, "24h", json!({"reach": 70, "likes": 7, "comments": 0, "shares": 2, "saves": 3}), 1);
        snap(4, "7d", json!({"impressions": 9999}), 1);
        let v = analytics(&conn, &AnalyticsQuery::default(), now).unwrap();
        assert_eq!(v["n_considered"], 4, "the 40-day-old post is outside 30 days: {v}");
        let x = v["accounts"].as_array().unwrap().iter().find(|a| a["platform"] == "x").unwrap();
        assert_eq!((x["posts"].clone(), x["measured_posts"].clone()), (json!(3), json!(2)), "{x}");
        assert_eq!(x["totals"], json!({"impressions": 550, "likes": 15, "comments": 3, "shares": 3, "saves": 4}), "7d wins over 24h, an unmeasured 72h is ignored");
        let ig = v["accounts"].as_array().unwrap().iter().find(|a| a["platform"] == "instagram").unwrap();
        assert_eq!(ig["totals"]["impressions"], 70, "reach stands in for impressions");
        let p5 = v["posts"].as_array().unwrap().iter().find(|p| p["id"] == 5).unwrap();
        assert_eq!((p5["measured"].clone(), p5["metrics"].clone()), (json!(false), Value::Null), "a post with no window yet is listed, unmeasured");
        let p2 = v["posts"].as_array().unwrap().iter().find(|p| p["id"] == 2).unwrap();
        assert_eq!((p2["window"].clone(), p2["metrics"]["saves"].clone()), (json!("24h"), Value::Null), "a figure the platform did not report is null");
        let only = analytics(&conn, &AnalyticsQuery { platform: Some("instagram".into()), days: Some(90), ..Default::default() }, now).unwrap();
        assert_eq!(only["accounts"].as_array().unwrap().len(), 1);
        let wide = analytics(&conn, &AnalyticsQuery { days: Some(90), ..Default::default() }, now).unwrap();
        assert_eq!(wide["n_considered"], 5);
    }
}
