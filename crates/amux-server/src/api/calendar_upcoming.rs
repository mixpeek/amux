//! `GET /api/cal-events/upcoming`: the owner's next events, from amux's own
//! calendar and every connected Google calendar, in one short list.
//!
//! Owner, 2026-12-07: "In the amux menu for Mac where the icon is put the next
//! calendar I have and when I click it shows the calendar events". The Mac
//! menu bar shows `next` beside the icon and `events` in its menu; anything
//! else that wants "what is on next" reads the same answer.
//!
//! The list is what the Calendar tab shows, minus what is not a meeting for
//! the owner: amux events (daily and weekly repeats expanded) and Google
//! events on calendars the account has turned on (`selected`), without
//! declined or cancelled ones, one row per title and start when a calendar
//! subscribes to another. `next` is the first timed event not yet over.
//!
//! Query: `hours` (default 36, at most 168) and `limit` (default 12, at most 50).
//! The answer carries `measured`, `n_considered` and, per source, whether it
//! was read (`sources.google.ok`), so an empty list says why.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, TimeZone};
use serde_json::{json, Value};

use super::AppState;

#[derive(serde::Deserialize, Default)]
pub struct UpcomingQuery {
    hours: Option<i64>,
    limit: Option<usize>,
}

/// One event, in the shape the menu bar reads.
#[derive(Clone, Debug)]
pub struct Item {
    pub title: String,
    pub start: DateTime<Local>,
    pub end: DateTime<Local>,
    pub all_day: bool,
    pub location: String,
    pub link: String,
    pub source: &'static str,
    pub calendar: String,
}

/// One line of text: a title with a line break in it split the menu bar row
/// ("Bright Lights\nA New York Hanukkah Celebration").
pub fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Item {
    fn to_json(&self, now: DateTime<Local>) -> Value {
        json!({
            "title": one_line(&self.title), "start": self.start.to_rfc3339(), "end": self.end.to_rfc3339(),
            "start_ts": self.start.timestamp(), "end_ts": self.end.timestamp(),
            "all_day": self.all_day, "location": self.location, "link": self.link,
            "source": self.source, "calendar": self.calendar,
            "now": self.start <= now && now < self.end,
        })
    }
}

/// A local wall time ("2026-12-07T15:00:00", "...T07:30") or a date.
pub fn parse_local(s: &str) -> Option<(DateTime<Local>, bool)> {
    let s = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some((dt.with_timezone(&Local), false));
    }
    for f in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(s, f) {
            return Local.from_local_datetime(&n).earliest().map(|d| (d, false));
        }
    }
    let d = NaiveDate::parse_from_str(s.get(..10).unwrap_or(s), "%Y-%m-%d").ok()?;
    Local.from_local_datetime(&d.and_hms_opt(0, 0, 0)?).earliest().map(|d| (d, true))
}

/// The starts of a repeating event inside [from, to]: FREQ=DAILY or WEEKLY,
/// with INTERVAL, BYDAY, COUNT and UNTIL. Any other rule gives its first start.
pub fn occurrences(first: DateTime<Local>, rrule: &str, from: DateTime<Local>, to: DateTime<Local>) -> Vec<DateTime<Local>> {
    let mut freq = "";
    let (mut interval, mut count, mut until, mut byday) = (1i64, None::<usize>, None::<DateTime<Local>>, Vec::<u32>::new());
    for part in rrule.trim_start_matches("RRULE:").split(';') {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        match k {
            "FREQ" => freq = if v == "DAILY" { "d" } else if v == "WEEKLY" { "w" } else { "" },
            "INTERVAL" => interval = v.parse().unwrap_or(1).max(1),
            "COUNT" => count = v.parse().ok(),
            "UNTIL" => until = parse_local(v).map(|x| x.0).or_else(|| {
                NaiveDateTime::parse_from_str(v.trim_end_matches('Z'), "%Y%m%dT%H%M%S").ok()
                    .and_then(|n| Local.from_local_datetime(&n).earliest())
            }).or_else(|| NaiveDate::parse_from_str(v, "%Y%m%d").ok()
                .and_then(|d| Local.from_local_datetime(&d.and_hms_opt(23, 59, 59)?).earliest())),
            "BYDAY" => byday = v.split(',').filter_map(|d| ["MO", "TU", "WE", "TH", "FR", "SA", "SU"].iter()
                .position(|x| d.ends_with(x)).map(|i| i as u32)).collect(),
            _ => {}
        }
    }
    if freq.is_empty() {
        return if first >= from && first <= to { vec![first] } else { vec![] };
    }
    let mut out = Vec::new();
    let mut n = 0usize;
    // Walk calendar dates at the first start's wall-clock time, so a 9:00
    // repeat stays at 9:00 across a daylight-saving change (adding 24 hours
    // put a July series at 8:00 in December). Bounded: two years of days.
    let (first_date, wall) = (first.date_naive(), first.time());
    let mut date = first_date;
    for _ in 0..730 {
        let Some(day) = Local.from_local_datetime(&date.and_time(wall)).earliest() else { date = date.succ_opt().unwrap_or(date); continue };
        if until.is_some_and(|u| day > u) || day > to {
            break;
        }
        let days = (date - first_date).num_days();
        let hit = if freq == "d" {
            days % interval == 0
        } else {
            let week = days.div_euclid(7);
            let wd = day.weekday().num_days_from_monday();
            week % interval == 0 && (if byday.is_empty() { wd == first.weekday().num_days_from_monday() } else { byday.contains(&wd) })
        };
        if hit {
            n += 1;
            if count.is_some_and(|c| n > c) {
                break;
            }
            if day >= from {
                out.push(day);
            }
        }
        match date.succ_opt() { Some(d) => date = d, None => break }
    }
    out
}

/// amux's own events inside the window.
pub fn local_items(rows: &[Value], from: DateTime<Local>, to: DateTime<Local>) -> Vec<Item> {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let mut out = Vec::new();
    for r in rows {
        let Some((start, date_only)) = parse_local(&s(r, "start")) else { continue };
        let all_day = date_only || r.get("all_day").and_then(Value::as_i64).unwrap_or(0) != 0;
        let end = parse_local(&s(r, "end")).map(|x| x.0).filter(|e| *e > start)
            .unwrap_or(start + if all_day { Duration::days(1) } else { Duration::hours(1) });
        let len = end - start;
        let starts = if s(r, "rrule").is_empty() { vec![start] } else { occurrences(start, &s(r, "rrule"), from - len, to) };
        for st in starts {
            if st + len <= from || st > to {
                continue;
            }
            out.push(Item { title: s(r, "title"), start: st, end: st + len, all_day, location: s(r, "location"),
                link: String::new(), source: "amux", calendar: "amux".into() });
        }
    }
    out
}

/// Google events inside the window, from `gcal::list_window`'s answer.
pub fn google_items(v: &Value, from: DateTime<Local>, to: DateTime<Local>) -> Vec<Item> {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let on: std::collections::HashSet<(String, String)> = v["calendars"].as_array().into_iter().flatten()
        .filter(|c| c.get("selected").and_then(Value::as_bool).unwrap_or(true))
        .map(|c| (s(c, "account_id"), s(c, "id"))).collect();
    let mut out = Vec::new();
    for e in v["events"].as_array().into_iter().flatten() {
        if !on.is_empty() && !on.contains(&(s(e, "account_id"), s(e, "calendar_id"))) {
            continue;
        }
        if s(e, "self_response") == "declined" || s(e, "status") == "cancelled" {
            continue;
        }
        let Some((start, date_only)) = parse_local(&s(e, "start_time")) else { continue };
        let all_day = date_only || e.get("all_day").and_then(Value::as_bool).unwrap_or(false);
        let end = parse_local(&s(e, "end_time")).map(|x| x.0).filter(|x| *x > start)
            .unwrap_or(start + if all_day { Duration::days(1) } else { Duration::hours(1) });
        if end <= from || start > to {
            continue;
        }
        let link = [s(e, "meeting_url"), s(e, "html_link")].into_iter().find(|l| !l.is_empty()).unwrap_or_default();
        out.push(Item { title: s(e, "title"), start, end, all_day, location: s(e, "location"), link, source: "google",
            calendar: s(e, "calendar_name") });
    }
    out
}

/// Merge, drop the copy a subscribed calendar makes (same title and start),
/// and sort: timed events by start, a day's all-day events first.
pub fn merge(mut items: Vec<Item>) -> Vec<Item> {
    items.sort_by_key(|i| (i.start, !i.all_day, i.source != "google"));
    let mut seen = std::collections::HashSet::new();
    items.retain(|i| seen.insert((i.title.trim().to_lowercase(), i.start.timestamp() / 60)));
    items
}

/// The first timed event that has not ended.
pub fn next_of(items: &[Item], now: DateTime<Local>) -> Option<&Item> {
    items.iter().find(|i| !i.all_day && i.end > now)
}

pub async fn upcoming(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<UpcomingQuery>) -> Response {
    let now = Local::now();
    let hours = q.hours.unwrap_or(36).clamp(1, 168);
    let limit = q.limit.unwrap_or(12).clamp(1, 50);
    // From the start of today, so an event under way is listed.
    let from = Local.from_local_datetime(&now.date_naive().and_hms_opt(0, 0, 0).unwrap_or_default()).earliest().unwrap_or(now);
    let to = now + Duration::hours(hours);

    let rows = state.store.read().ok().and_then(|c| {
        super::calendar::query_rows_json(&c, "SELECT * FROM cal_events WHERE deleted IS NULL", &[]).ok()
    });
    let local_ok = rows.is_some();
    let mut items = local_items(rows.as_deref().unwrap_or(&[]), from, to);
    let n_local = items.len();

    let targets = super::connectors::google_calendar_accounts(&crate::config::amux_home());
    let g = if targets.is_empty() {
        json!({"events": [], "calendars": []})
    } else {
        super::gcal::list_window(&state, &headers, &targets, &from.to_rfc3339(), &to.to_rfc3339()).await
    };
    let g_items = google_items(&g, from, to);
    let n_google = g_items.len();
    items.extend(g_items);
    let items = merge(items);
    let next = next_of(&items, now).map(|i| i.to_json(now));
    let shown: Vec<Value> = items.iter().filter(|i| i.end > now).take(limit).map(|i| i.to_json(now)).collect();
    tracing::debug!(n_local, n_google, shown = shown.len(), measured = true, n_considered = n_local + n_google,
        verdict = "calendar_upcoming_built", "calendar: the next events, merged");
    Json(json!({
        "measured": local_ok, "n_considered": n_local + n_google,
        "now": now.to_rfc3339(), "until": to.to_rfc3339(),
        "next": next, "events": shown,
        "sources": {
            "amux": {"ok": local_ok, "n": n_local},
            "google": {"accounts": targets.len(), "n": n_google, "outcomes": g.get("accounts").cloned().unwrap_or(Value::Null)},
        },
    })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Local> {
        parse_local(s).unwrap().0
    }

    #[test]
    fn a_weekday_repeat_lands_on_weekdays_only_and_counts_stop_it() {
        // 2026-12-07 is a Monday.
        let first = at("2026-07-13T09:00:00");
        let got = occurrences(first, "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR", at("2026-12-05T00:00"), at("2026-12-08T23:00"));
        assert_eq!(got.iter().map(|d| d.format("%a %d %H:%M").to_string()).collect::<Vec<_>>(), vec!["Mon 07 09:00", "Tue 08 09:00"]);
        let six = occurrences(at("2026-10-25T18:00:00"), "FREQ=WEEKLY;COUNT=6", at("2026-10-01T00:00"), at("2027-01-01T00:00"));
        assert_eq!(six.len(), 6);
        assert!(occurrences(at("2026-10-25T18:00:00"), "FREQ=WEEKLY;COUNT=6", at("2026-12-07T00:00"), at("2026-12-20T00:00")).is_empty(),
            "a series that ended shows nothing");
    }

    #[test]
    fn declined_unselected_and_duplicate_events_are_dropped_and_next_skips_all_day() {
        let now = at("2026-12-07T14:00:00");
        let (from, to) = (at("2026-12-07T00:00"), at("2026-12-09T00:00"));
        // The Google events carry an offset and the local ones do not, so the
        // Google times are built from the same local instants: with a fixed
        // -05:00 the duplicate only matched on a UTC-5 host (CI runs in UTC).
        let t = |s: &str| at(s).to_rfc3339();
        let g = json!({
            "calendars": [{"account_id": "a", "id": "work", "selected": true}, {"account_id": "a", "id": "holidays", "selected": false}],
            "events": [
                {"account_id": "a", "calendar_id": "work", "title": "Doug Tarr", "start_time": t("2026-12-07T15:00:00"), "end_time": t("2026-12-07T15:30:00"), "meeting_url": "https://meet.google.com/x"},
                {"account_id": "a", "calendar_id": "work", "title": "Declined", "start_time": t("2026-12-07T14:30:00"), "self_response": "declined"},
                {"account_id": "a", "calendar_id": "holidays", "title": "Hidden", "start_time": t("2026-12-07T14:10:00")},
                {"account_id": "a", "calendar_id": "work", "title": "Off site", "start_time": "2026-12-07", "end_time": "2026-12-08", "all_day": true},
            ]});
        let local = vec![json!({"title": "Doug Tarr", "start": "2026-12-07T15:00:00", "end": "2026-12-07T15:30:00"}),
                         json!({"title": "Run", "start": "2026-12-07T07:30"})];
        let mut items = google_items(&g, from, to);
        items.extend(local_items(&local, from, to));
        let items = merge(items);
        let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, vec!["Off site", "Run", "Doug Tarr"], "{titles:?}");
        let next = next_of(&items, now).unwrap();
        assert_eq!((next.title.as_str(), next.source, next.link.as_str()), ("Doug Tarr", "google", "https://meet.google.com/x"),
            "the Google copy carries the meeting link; the morning run is over; all-day is not next");
        assert_eq!(next.to_json(now)["title"], "Doug Tarr");
        assert_eq!(one_line("Bright Lights \nA New York  Hanukkah"), "Bright Lights A New York Hanukkah");
    }
}
