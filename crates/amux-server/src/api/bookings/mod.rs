//! Scheduling: pages where people book time on the owner's calendar
//! (docs/design/scheduling.md).
//!
//! - This file: the host's side, `/api/bookings`, and what both sides share.
//! - `public`: the guest's side, `/pub/book`.
//! - `slots`: which times can be booked.
//!
//! ONE BOOKING PER TIME. Google is read first, then the free times are worked out
//! again inside the database write that stores the booking. There is one writer, so
//! two guests asking for the same time cannot both get it.
//!
//! A CALENDAR THAT CANNOT BE READ BOOKS NOTHING. Offering times without it would
//! double-book the owner, so the page says to try again.
//!
//! WHO MAY PUBLISH. A worker drafts event types, hours and polls. Turning a page on,
//! and canceling on a guest, is for a person: both reach people outside.

mod public;
pub mod slots;

use super::AppState;
use crate::db::WriteOutcome;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use slots::{Rules, Schedule, Slot, Taken};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq)]
pub struct No(pub StatusCode, pub &'static str, pub String);
pub type Res<T> = Result<T, No>;

impl No {
    fn bad(code: &'static str, m: impl Into<String>) -> No {
        No(StatusCode::UNPROCESSABLE_ENTITY, code, m.into())
    }
    fn gone(m: impl Into<String>) -> No {
        No(StatusCode::NOT_FOUND, "not_found", m.into())
    }
    fn internal(e: impl std::fmt::Display) -> No {
        tracing::warn!(error = %e, verdict = "booking_internal", measured = true, n_considered = 1, "a scheduling request failed");
        No(StatusCode::INTERNAL_SERVER_ERROR, "internal", "Something went wrong. Try again.".into())
    }
}
impl IntoResponse for No {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.2, "code": self.1 }))).into_response()
    }
}

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Question {
    pub label: String,
    /// line | text | choice | phone
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EventType {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub about: String,
    pub color: String,
    /// meet | phone | place | link
    pub place: String,
    /// The address, number or link, for the kinds that have one.
    pub place_detail: String,
    pub schedule: String,
    #[serde(flatten)]
    pub rules: Rules,
    pub questions: Vec<Question>,
    pub guests: bool,
    /// Where to send the guest after booking; empty shows the confirmation.
    pub then: String,
    pub active: bool,
    /// Bookable by its link, not listed on the landing page.
    pub unlisted: bool,
}
impl Default for EventType {
    fn default() -> Self {
        EventType {
            id: String::new(), slug: String::new(), name: String::new(), about: String::new(), color: "accent".into(),
            place: "meet".into(), place_detail: String::new(), schedule: String::new(), rules: Rules::default(), guests: true,
            questions: vec![Question { label: "Anything that will help prepare for our meeting?".into(), kind: "text".into(), required: false, options: vec![] }],
            then: String::new(), active: false, unlisted: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Booking {
    pub id: String,
    pub type_id: String,
    pub type_name: String,
    pub starts: i64,
    pub ends: i64,
    pub status: String,
    pub name: String,
    pub email: String,
    pub guests: Vec<String>,
    pub tz: String,
    pub answers: Vec<(String, String)>,
    /// Lets the guest change or cancel. Never sent to the dashboard.
    pub key: String,
    pub canceled_by: String,
    pub reason: String,
    /// The time it was moved from.
    pub moved_from: Option<i64>,
    /// none | pending | ok | failed
    pub calendar: String,
    pub calendar_error: String,
    pub event_id: String,
    pub account: String,
    pub meet: String,
    pub via: String,
    pub made: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Poll {
    pub id: String,
    pub name: String,
    pub about: String,
    pub minutes: u32,
    pub tz: String,
    pub times: Vec<i64>,
    pub open: bool,
    /// The time that was chosen.
    pub chosen: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub name: String,
    pub welcome: String,
    /// The Google account bookings are written to. Empty: amux only.
    pub account: String,
    /// Accounts whose events make a time busy. None means every connected one.
    pub check: Option<Vec<String>>,
    /// Google emails the guest an invitation.
    pub invite: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Settings { name: String::new(), welcome: "Welcome to my scheduling page. Pick a meeting to see the times I have.".into(), account: String::new(), check: None, invite: true }
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
pub(super) fn new_id(n: usize) -> String {
    let mut b = [0u8; 20];
    getrandom::fill(&mut b).expect("OS random source");
    hex::encode(b)[..n].to_string()
}

/// This machine's time zone, as a name chrono-tz knows. A container can answer `/UTC`
/// or an empty line, and hours in a zone that doesn't parse offer no times at all.
pub(super) fn host_tz() -> String {
    known_tz(iana_time_zone::get_timezone().unwrap_or_default())
}
fn known_tz(raw: String) -> String {
    match raw.trim().trim_start_matches('/').parse::<chrono_tz::Tz>() {
        Ok(tz) => tz.name().to_string(),
        Err(_) => {
            tracing::warn!(raw = %raw, verdict = "host_time_zone_unknown", measured = true, n_considered = 1, "the machine names no time zone amux knows, so UTC is used");
            "UTC".into()
        }
    }
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

fn parse<T: DeserializeOwned>(s: String) -> rusqlite::Result<T> {
    serde_json::from_str(&s).map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e)))
}
fn all<T: DeserializeOwned>(c: &Connection, sql: &str, p: impl rusqlite::Params) -> rusqlite::Result<Vec<T>> {
    c.prepare(sql)?.query_map(p, |r| parse(r.get(0)?))?.collect()
}
fn one<T: DeserializeOwned>(c: &Connection, sql: &str, p: impl rusqlite::Params) -> rusqlite::Result<Option<T>> {
    c.query_row(sql, p, |r| parse(r.get(0)?)).optional()
}
fn js<T: Serialize>(v: &T) -> rusqlite::Result<String> {
    serde_json::to_string(v).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

const SETTINGS_ID: &str = "_settings";

fn settings(c: &Connection) -> rusqlite::Result<Settings> {
    Ok(one(c, "SELECT body FROM bk_schedules WHERE id=?1", [SETTINGS_ID])?.unwrap_or_default())
}
fn schedules(c: &Connection) -> rusqlite::Result<Vec<Schedule>> {
    all(c, "SELECT body FROM bk_schedules WHERE id<>?1 ORDER BY rowid", [SETTINGS_ID])
}
fn schedule_of(c: &Connection, t: &EventType) -> rusqlite::Result<Schedule> {
    let list = schedules(c)?;
    Ok(list.iter().find(|s| s.id == t.schedule).or_else(|| list.iter().find(|s| s.default)).or_else(|| list.first()).cloned().unwrap_or_default())
}
fn type_by(c: &Connection, key: &str) -> rusqlite::Result<Option<EventType>> {
    one(c, "SELECT body FROM bk_types WHERE id=?1 OR slug=?1", [key])
}
fn put_type(c: &Connection, t: &EventType) -> rusqlite::Result<()> {
    c.execute("INSERT INTO bk_types(id,slug,position,updated_at,body) VALUES(?1,?2,(SELECT COALESCE(MAX(position),0)+1 FROM bk_types),?3,?4)
        ON CONFLICT(id) DO UPDATE SET slug=excluded.slug, updated_at=excluded.updated_at, body=excluded.body", params![t.id, t.slug, now(), js(t)?]).map(|_| ())
}
fn put_schedule(c: &Connection, id: &str, body: String) -> rusqlite::Result<()> {
    c.execute("INSERT INTO bk_schedules(id,updated_at,body) VALUES(?1,?2,?3) ON CONFLICT(id) DO UPDATE SET updated_at=excluded.updated_at, body=excluded.body", params![id, now(), body]).map(|_| ())
}
fn booking(c: &Connection, id: &str) -> rusqlite::Result<Option<Booking>> {
    one(c, "SELECT body FROM bk_bookings WHERE id=?1", [id])
}
fn put_booking(c: &Connection, b: &Booking) -> rusqlite::Result<()> {
    c.execute("INSERT INTO bk_bookings(id,type_id,starts,ends,status,updated_at,body) VALUES(?1,?2,?3,?4,?5,?6,?7)
        ON CONFLICT(id) DO UPDATE SET starts=excluded.starts, ends=excluded.ends, status=excluded.status, updated_at=excluded.updated_at, body=excluded.body",
        params![b.id, b.type_id, b.starts, b.ends, b.status, now(), js(b)?]).map(|_| ())
}
/// Confirmed bookings that touch `[from, to)`, except one being moved.
fn live(c: &Connection, from: i64, to: i64, except: &str) -> rusqlite::Result<Vec<Booking>> {
    all(c, "SELECT body FROM bk_bookings WHERE status='confirmed' AND starts<?2 AND ends>?1 AND id<>?3", params![from, to, except])
}
fn poll(c: &Connection, id: &str) -> rusqlite::Result<Option<Poll>> {
    one(c, "SELECT body FROM bk_polls WHERE id=?1", [id])
}
fn put_poll(c: &Connection, p: &Poll) -> rusqlite::Result<()> {
    c.execute("INSERT INTO bk_polls(id,updated_at,body) VALUES(?1,?2,?3) ON CONFLICT(id) DO UPDATE SET updated_at=excluded.updated_at, body=excluded.body", params![p.id, now(), js(p)?]).map(|_| ())
}
fn votes(c: &Connection, id: &str) -> rusqlite::Result<Vec<Value>> {
    all(c, "SELECT body FROM bk_votes WHERE poll_id=?1 ORDER BY rowid", [id])
}

async fn read<T: Send + 'static>(st: &AppState, f: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static) -> Res<T> {
    st.store.read_async(move |c| Ok(f(c)?)).await.map_err(No::internal)
}
/// Run on the one writer. A refusal from `f` leaves nothing behind.
async fn write<T: Send + 'static>(st: &AppState, f: impl FnOnce(&Connection) -> rusqlite::Result<Res<T>> + Send + 'static) -> Res<T> {
    let out = Arc::new(Mutex::new(None));
    let slot = out.clone();
    st.store.write_async(move |c| {
        let r = f(c)?;
        let applied = r.is_ok();
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
        Ok(WriteOutcome { applied, events: vec![] })
    }).await.map_err(No::internal)?;
    let r = out.lock().unwrap_or_else(|e| e.into_inner()).take();
    r.unwrap_or_else(|| Err(No::internal("the write did not run")))
}

// ---------------------------------------------------------------------------
// Free times
// ---------------------------------------------------------------------------

/// What Google says is busy: `(event id, from, to)`.
type Busy = Vec<(String, i64, i64)>;

async fn busy(st: &AppState, set: &Settings, from: i64, to: i64) -> Res<Busy> {
    if cfg!(test) {
        return Ok(vec![]);   // never the calendar of whoever runs the tests
    }
    let mut accounts = super::connectors::google_calendar_accounts(&crate::config::amux_home());
    accounts.retain(|(a, granted)| match &set.check {
        Some(list) => list.contains(a),
        None => *granted,
    });
    if accounts.is_empty() {
        return Ok(vec![]);
    }
    let iso = |t: i64| chrono::DateTime::from_timestamp(t, 0).unwrap_or_default().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let v = super::gcal::list_window(st, &HeaderMap::new(), &accounts, &iso(from), &iso(to)).await;
    let bad: Vec<&str> = v["accounts"].as_array().into_iter().flatten().filter(|a| a["ok"] != true).filter_map(|a| a["account"].as_str()).collect();
    if !bad.is_empty() {
        tracing::warn!(accounts = %bad.join(","), verdict = "booking_calendar_unread", measured = true, n_considered = accounts.len(), "times are not offered while a calendar cannot be read");
        return Err(No(StatusCode::SERVICE_UNAVAILABLE, "calendar_unread", "The calendar can't be checked right now, so no times are shown. Try again in a minute.".into()));
    }
    Ok(busy_of(&v))
}

/// Events that hold time: not declined, not canceled, not marked free, not all day.
fn busy_of(v: &Value) -> Busy {
    let when = |x: &Value| x.as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|t| t.timestamp());
    v["events"].as_array().into_iter().flatten()
        .filter(|e| e["all_day"] != true && e["status"] != "cancelled" && e["transparency"] != "transparent" && e["self_response"] != "declined")
        .filter_map(|e| Some((e["event_id"].as_str().unwrap_or("").to_string(), when(&e["start_time"])?, when(&e["end_time"])?)))
        .collect()
}

/// The bookable times, from what is in the database now.
fn times(c: &Connection, t: &EventType, from: i64, to: i64, busy: &Busy, except: &str) -> rusqlite::Result<Vec<Slot>> {
    let (a, b) = (from - 2 * 86400, to + 2 * 86400);
    let made = live(c, a, b, except)?;
    // amux's own events are counted as bookings, so seats and moves work.
    let mut own: Vec<String> = made.iter().map(|b| b.event_id.clone()).filter(|e| !e.is_empty()).collect();
    if let Some(x) = booking(c, except)? {
        own.push(x.event_id);
    }
    let busy: Vec<(i64, i64)> = busy.iter().filter(|(id, _, _)| id.is_empty() || !own.contains(id)).map(|(_, a, b)| (*a, *b)).collect();
    let taken: Vec<Taken> = made.iter().map(|b| Taken { starts: b.starts, ends: b.ends, same: b.type_id == t.id }).collect();
    Ok(slots::open(&schedule_of(c, t)?, &t.rules, from, to, now(), &busy, &taken))
}

// ---------------------------------------------------------------------------
// Google Calendar
// ---------------------------------------------------------------------------

/// The address guests use: the booking page's own domain once it works, else this amux's.
fn base(home: &std::path::Path) -> String {
    use super::static_files::{public_links, shared_domains};
    shared_domains::live(home, shared_domains::SCHEDULING).map(|(u, _)| u).or_else(|| public_links::public_url(home)).unwrap_or_default().trim_end_matches('/').to_string()
}
/// What goes in front of an event's name: `/ada/` on a domain of its own, else `/pub/book/`.
fn front(home: &std::path::Path) -> String {
    use super::static_files::shared_domains;
    match shared_domains::live(home, shared_domains::SCHEDULING) {
        Some((_, name)) if !name.is_empty() => format!("/{name}/"),
        Some(_) => "/".into(),
        None => "/pub/book/".into(),
    }
}
/// The guest's side alone, for a domain of its own (static_files/shared_domains.rs).
pub(crate) fn public_routes() -> Router<AppState> {
    public::routes()
}

fn event_body(t: &EventType, b: &Booking, base: &str) -> Value {
    let mut about = vec![format!("{} with {} ({})", t.name, b.name, b.email)];
    about.extend(b.answers.iter().filter(|(_, a)| !a.is_empty()).map(|(q, a)| format!("{q}\n{a}")));
    if !base.is_empty() {
        about.push(format!("Need to change it? {base}/pub/book/m/{}.{}", b.id, b.key));
    }
    let iso = |t: i64| chrono::DateTime::from_timestamp(t, 0).unwrap_or_default().to_rfc3339();
    let mut v = json!({
        "title": format!("{}: {}", t.name, b.name), "description": about.join("\n\n"),
        "start_time": iso(b.starts), "end_time": iso(b.ends),
        "attendees": std::iter::once(&b.email).chain(&b.guests).collect::<Vec<_>>(),
    });
    match t.place.as_str() {
        "meet" => v["add_meet"] = json!(true),
        _ if !t.place_detail.is_empty() => v["location"] = json!(t.place_detail),
        "phone" => v["location"] = json!("Phone call"),
        _ => {}
    }
    crate::integrations::gcal_sync::google_event_body(&v)
}

/// Make the calendar match the booking, and record how that went.
async fn sync_calendar(st: &AppState, id: &str) {
    let key = id.to_string();
    let got = read(st, move |c| {
        let Some(b) = booking(c, &key)? else { return Ok(None) };
        let t = type_by(c, &b.type_id)?.unwrap_or_else(|| EventType { name: b.type_name.clone(), ..Default::default() });
        Ok(Some((b, t, settings(c)?)))
    }).await;
    let Ok(Some((b, t, set))) = got else { return };
    let account = if b.account.is_empty() { set.account.clone() } else { b.account.clone() };
    if account.is_empty() {
        return;
    }
    use crate::integrations::gcal_sync as g;
    let done: Result<(String, String), String> = async {
        let token = super::connectors::google_calendar_token(&account).await.map_err(|v| v["detail"].as_str().unwrap_or("the Google sign-in needs renewing").to_string())?;
        let e = |e: anyhow::Error| e.to_string();
        if b.status == "canceled" {
            if !b.event_id.is_empty() {
                g::delete_event(&token, "primary", &b.event_id, set.invite).await.map_err(e)?;
            }
            return Ok((String::new(), String::new()));
        }
        let body = event_body(&t, &b, &base(&crate::config::amux_home()));
        let v = if b.event_id.is_empty() {
            g::insert_event(&token, "primary", &body, set.invite).await.map_err(e)?
        } else {
            let times = json!({"start": body["start"], "end": body["end"]});
            g::patch_event(&token, "primary", &b.event_id, &times, set.invite).await.map_err(e)?
        };
        Ok((v["id"].as_str().unwrap_or("").to_string(), v["hangoutLink"].as_str().unwrap_or("").to_string()))
    }.await;
    if let Err(e) = &done {
        tracing::warn!(booking = %b.id, account = %account, error = %e, verdict = "booking_calendar_failed", measured = true, n_considered = 1, "the booking is kept, but its calendar event was not written");
    }
    let id = b.id.clone();
    let kept = write(st, move |c| {
        let Some(mut b) = booking(c, &id)? else { return Ok(Ok(())) };
        match done {
            Ok((event, meet)) => {
                (b.calendar, b.calendar_error, b.account) = ("ok".into(), String::new(), account);
                if !event.is_empty() {
                    b.event_id = event;
                }
                if !meet.is_empty() {
                    b.meet = meet;
                }
            }
            Err(e) => (b.calendar, b.calendar_error) = ("failed".into(), e),
        }
        put_booking(c, &b)?;
        Ok(Ok(()))
    }).await;
    if let Err(e) = kept {
        tracing::warn!(booking = %b.id, error = %e.2, verdict = "booking_calendar_result_lost", measured = true, n_considered = 1, "the calendar was asked, but its answer was not saved on the booking");
    }
}

// ---------------------------------------------------------------------------
// The host's side
// ---------------------------------------------------------------------------

/// The worker asking, or None for a person.
fn worker(h: &HeaderMap) -> Option<String> {
    (!super::standing_approvals::is_owner_request(h) && !super::org::is_verified_local_member(h)).then(|| super::email::hdr_lane(h)).flatten()
}
fn person(h: &HeaderMap, what: &str) -> Res<()> {
    match worker(h) {
        None => Ok(()),
        Some(w) => {
            tracing::info!(worker = %w, verdict = "booking_needs_person", measured = true, n_considered = 1, "a worker's scheduling change waits for a person");
            Err(No(StatusCode::FORBIDDEN, "person_only", format!("{what} is for a person. Your draft is saved: they can finish it in Craft > Scheduling.")))
        }
    }
}

pub fn routes() -> Router<AppState> {
    let host = Router::new()
        .route("/", get(overview))
        .route("/settings", axum::routing::put(set_settings))
        .route("/types", post(new_type))
        .route("/types/{id}", axum::routing::patch(edit_type).delete(drop_type))
        .route("/types/{id}/link", post(new_link))
        .route("/schedules", post(new_schedule))
        .route("/schedules/{id}", axum::routing::put(edit_schedule).delete(drop_schedule))
        .route("/meetings", get(meetings))
        .route("/meetings/{id}/cancel", post(cancel))
        .route("/meetings/{id}/calendar", post(retry_calendar))
        .route("/polls", post(new_poll))
        .route("/polls/{id}", axum::routing::patch(edit_poll).delete(drop_poll));
    Router::new().nest("/api/bookings", host).merge(public::routes())
}

fn clean_slug(s: &str) -> String {
    let mut out = String::new();
    for ch in s.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.truncate(60);
    out.trim_matches('-').to_string()
}

fn check_type(t: &mut EventType) -> Res<()> {
    t.name = t.name.trim().chars().take(120).collect();
    if t.name.is_empty() {
        return Err(No::bad("name", "Give the event a name."));
    }
    t.slug = clean_slug(if t.slug.is_empty() { &t.name } else { &t.slug });
    if t.slug.is_empty() || ["a", "m", "api", "poll"].contains(&t.slug.as_str()) {
        return Err(No::bad("slug", "Pick another link name."));
    }
    let r = &t.rules;
    if !(5..=720).contains(&r.minutes) || !(5..=720).contains(&r.every) {
        return Err(No::bad("minutes", "A meeting is 5 minutes to 12 hours long."));
    }
    if r.before > 720 || r.after > 720 || r.days > 360 || r.notice > 525_600 || !(1..=1000).contains(&r.seats) {
        return Err(No::bad("limits", "One of the limits is out of range."));
    }
    if !["meet", "phone", "place", "link"].contains(&t.place.as_str()) {
        return Err(No::bad("place", "Pick where you will meet."));
    }
    if !t.then.is_empty() && !t.then.starts_with("https://") {
        return Err(No::bad("then", "The page to send guests to starts with https://"));
    }
    t.about.truncate(t.about.char_indices().nth(4000).map_or(t.about.len(), |(i, _)| i));
    t.questions.retain(|q| !q.label.trim().is_empty());
    if t.questions.len() > 10 {
        return Err(No::bad("questions", "Ask at most 10 questions."));
    }
    Ok(())
}

/// Everything the Scheduling app shows, in one read.
/// An event type or a poll as an artifact (artifact_address.rs).
fn artifact_of((id, name, about): (&str, &str, &str), modified: i64, minutes: u32, state: &str, href: Option<String>, more: Vec<Value>) -> Value {
    let mut facts = vec![json!(["Length", format!("{minutes} minutes")]), json!(["Status", state])];
    if !about.is_empty() {
        facts.push(json!(["About", about]));
    }
    facts.extend(more);
    json!({"address": format!("scheduling:{id}"), "kind": "booking", "name": name, "sub": format!("{minutes} minutes, {state}"),
        "modified": modified, "facts": facts, "href": href.unwrap_or_else(|| "/?via=link#view=craft&open=scheduling".into()), "open": {"app": "scheduling"}})
}

fn artifact_rows(c: &Connection, base: &str, id: Option<&str>) -> rusqlite::Result<Vec<Value>> {
    let link = |on: bool, tail: String| (on && !base.is_empty()).then(|| format!("{base}/pub/book/{tail}"));
    let mut out = Vec::new();
    let mut q = c.prepare("SELECT updated_at,body FROM bk_types WHERE ?1 IS NULL OR id=?1 ORDER BY position LIMIT 500")?;
    for r in q.query_map([id], |r| Ok((r.get::<_, i64>(0)?, parse::<EventType>(r.get(1)?)?)))? {
        let (at, t) = r?;
        let href = link(t.active, t.slug.clone());
        let more = href.iter().map(|h| json!(["Link", h])).collect();
        out.push(artifact_of((&t.id, &t.name, &t.about), at, t.rules.minutes, if t.active { "open for booking" } else { "off" }, href, more));
    }
    let mut q = c.prepare("SELECT updated_at,body FROM bk_polls WHERE ?1 IS NULL OR id=?1 ORDER BY updated_at DESC LIMIT 500")?;
    for r in q.query_map([id], |r| Ok((r.get::<_, i64>(0)?, parse::<Poll>(r.get(1)?)?)))? {
        let (at, p) = r?;
        let n = votes(c, &p.id)?.len();
        out.push(artifact_of((&p.id, &p.name, &p.about), at, p.minutes, if p.open { "voting open" } else { "voting closed" }, None, vec![json!(["Votes", n.to_string()])]));
    }
    Ok(out)
}

pub(crate) async fn artifacts(st: &AppState) -> Res<Vec<Value>> {
    let base = base(&crate::config::amux_home());
    read(st, move |c| artifact_rows(c, &base, None)).await
}

pub(crate) async fn artifact(st: &AppState, id: String) -> Res<Value> {
    let base = base(&crate::config::amux_home());
    read(st, move |c| artifact_rows(c, &base, Some(&id))).await?.pop().ok_or_else(|| No::gone("That booking page is gone."))
}

async fn overview(State(st): State<AppState>, h: HeaderMap) -> Res<Json<Value>> {
    let home = crate::config::amux_home();
    let accounts: Vec<Value> = super::connectors::google_calendar_accounts(&home).into_iter().map(|(a, ok)| json!({"account": a, "calendar": ok})).collect();
    let mut v = read(&st, |c| {
        let polls: Vec<Poll> = all(c, "SELECT body FROM bk_polls ORDER BY updated_at DESC", [])?;
        let polls = polls.into_iter().map(|p| Ok(json!({"poll": p, "votes": votes(c, &p.id)?}))).collect::<rusqlite::Result<Vec<_>>>()?;
        let links: Vec<Value> = c.prepare("SELECT id,type_id,created_at,used_by FROM bk_links ORDER BY created_at DESC LIMIT 200")?
            .query_map([], |r| Ok(json!({"id": r.get::<_, String>(0)?, "type": r.get::<_, String>(1)?, "made": r.get::<_, i64>(2)?, "used_by": r.get::<_, Option<String>>(3)?})))?.collect::<rusqlite::Result<_>>()?;
        let upcoming: i64 = c.query_row("SELECT COUNT(*) FROM bk_bookings WHERE status='confirmed' AND ends>?1", [now()], |r| r.get(0))?;
        Ok(json!({
            "types": all::<EventType>(c, "SELECT body FROM bk_types ORDER BY position", [])?, "schedules": schedules(c)?,
            "settings": settings(c)?, "polls": polls, "links": links, "upcoming": upcoming,
        }))
    }).await?;
    v["accounts"] = json!(accounts);
    v["base"] = json!(base(&home));
    v["front"] = json!(front(&home));
    v["person"] = json!(worker(&h).is_none());
    Ok(Json(v))
}

async fn set_settings(State(st): State<AppState>, h: HeaderMap, Json(s): Json<Settings>) -> Res<Json<Value>> {
    person(&h, "Changing which calendar bookings use")?;
    write(&st, move |c| { put_schedule(c, SETTINGS_ID, js(&s)?)?; Ok(Ok(Json(json!({"settings": s})))) }).await
}

fn free_slug(c: &Connection, t: &mut EventType) -> rusqlite::Result<()> {
    let stem = t.slug.clone();
    for n in 2.. {
        let used: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM bk_types WHERE slug=?1 AND id<>?2)", [&t.slug, &t.id], |r| r.get(0))?;
        if !used {
            break;
        }
        t.slug = format!("{stem}-{n}");
    }
    Ok(())
}

async fn new_type(State(st): State<AppState>, h: HeaderMap, Json(mut t): Json<EventType>) -> Res<Json<Value>> {
    t.id = new_id(12);
    check_type(&mut t)?;
    if t.active {
        person(&h, "Turning on a booking page")?;
    }
    write(&st, move |c| {
        // The first event type brings the hours it needs.
        if schedules(c)?.is_empty() {
            let tz = host_tz();
            let s = Schedule { id: new_id(12), tz, default: true, ..Default::default() };
            put_schedule(c, &s.id, js(&s)?)?;
        }
        free_slug(c, &mut t)?;
        put_type(c, &t)?;
        Ok(Ok(Json(json!({"type": t}))))
    }).await
}

/// Merge the sent fields into the record.
fn merged<T: Serialize + DeserializeOwned>(old: &T, patch: &Value) -> Res<T> {
    let mut v = json!(old);
    if let (Some(o), Some(p)) = (v.as_object_mut(), patch.as_object()) {
        o.extend(p.iter().filter(|(k, _)| *k != "id").map(|(k, x)| (k.clone(), x.clone())));
    }
    serde_json::from_value(v).map_err(|e| No::bad("shape", format!("That change does not fit: {e}")))
}

async fn edit_type(State(st): State<AppState>, h: HeaderMap, AxPath(id): AxPath<String>, Json(p): Json<Value>) -> Res<Json<Value>> {
    let by_person = person(&h, "Changing a booking page that is on");
    write(&st, move |c| {
        let Some(old) = type_by(c, &id)? else { return Ok(Err(No::gone("That event type is gone."))) };
        let mut t: EventType = match merged(&old, &p) { Ok(t) => t, Err(e) => return Ok(Err(e)) };
        if let Err(e) = check_type(&mut t) {
            return Ok(Err(e));
        }
        if old.active || t.active {
            if let Err(e) = by_person {
                return Ok(Err(e));
            }
        }
        let asked = t.slug.clone();
        free_slug(c, &mut t)?;
        if asked != t.slug {
            return Ok(Err(No::bad("slug", "Another event already uses that link.")));
        }
        put_type(c, &t)?;
        Ok(Ok(Json(json!({"type": t}))))
    }).await
}

async fn drop_type(State(st): State<AppState>, h: HeaderMap, AxPath(id): AxPath<String>) -> Res<Json<Value>> {
    person(&h, "Deleting an event type")?;
    write(&st, move |c| {
        let n = c.execute("DELETE FROM bk_types WHERE id=?1", [&id])?;
        c.execute("DELETE FROM bk_links WHERE type_id=?1", [&id])?;
        Ok(if n == 0 { Err(No::gone("That event type is gone.")) } else { Ok(Json(json!({"ok": true}))) })
    }).await
}

async fn new_link(State(st): State<AppState>, h: HeaderMap, AxPath(id): AxPath<String>) -> Res<Json<Value>> {
    person(&h, "Making a booking link")?;
    write(&st, move |c| {
        let Some(t) = type_by(c, &id)? else { return Ok(Err(No::gone("That event type is gone."))) };
        let link = new_id(24);
        c.execute("INSERT INTO bk_links(id,type_id,created_at) VALUES(?1,?2,?3)", params![link, t.id, now()])?;
        Ok(Ok(Json(json!({"id": link, "path": format!("{}{}?once={link}", front(&crate::config::amux_home()), t.slug)}))))
    }).await
}

async fn new_schedule(State(st): State<AppState>, Json(mut s): Json<Schedule>) -> Res<Json<Value>> {
    s.id = new_id(12);
    s.default = false;
    save_schedule(&st, s).await
}
async fn edit_schedule(State(st): State<AppState>, h: HeaderMap, AxPath(id): AxPath<String>, Json(mut s): Json<Schedule>) -> Res<Json<Value>> {
    person(&h, "Changing the hours people can book")?;
    s.id = id;
    save_schedule(&st, s).await
}
async fn save_schedule(st: &AppState, mut s: Schedule) -> Res<Json<Value>> {
    if let Some(p) = s.problem() {
        return Err(No::bad("hours", p));
    }
    for d in s.weekly.iter_mut().chain(s.dates.values_mut()) {
        d.sort_unstable();
    }
    write(st, move |c| {
        if s.default {
            for mut o in schedules(c)?.into_iter().filter(|o| o.default && o.id != s.id) {
                o.default = false;
                put_schedule(c, &o.id, js(&o)?)?;
            }
        }
        put_schedule(c, &s.id, js(&s)?)?;
        Ok(Ok(Json(json!({"schedule": s}))))
    }).await
}
async fn drop_schedule(State(st): State<AppState>, h: HeaderMap, AxPath(id): AxPath<String>) -> Res<Json<Value>> {
    person(&h, "Deleting hours")?;
    write(&st, move |c| {
        let list = schedules(c)?;
        if list.len() < 2 || list.iter().any(|s| s.id == id && s.default) {
            return Ok(Err(No::bad("default", "The default hours stay. Make another set the default first.")));
        }
        c.execute("DELETE FROM bk_schedules WHERE id=?1", [&id])?;
        Ok(Ok(Json(json!({"ok": true}))))
    }).await
}

#[derive(Deserialize, Default)]
struct MeetingsQuery {
    /// upcoming | past | canceled
    #[serde(default)]
    show: String,
}

async fn meetings(State(st): State<AppState>, Query(q): Query<MeetingsQuery>) -> Res<Json<Value>> {
    read(&st, move |c| {
        let t = now();
        let sql = match q.show.as_str() {
            "past" => "SELECT body FROM bk_bookings WHERE status='confirmed' AND ends<=?1 ORDER BY starts DESC LIMIT 500",
            "canceled" => "SELECT body FROM bk_bookings WHERE status='canceled' AND ?1>0 ORDER BY updated_at DESC LIMIT 500",
            _ => "SELECT body FROM bk_bookings WHERE status='confirmed' AND ends>?1 ORDER BY starts LIMIT 500",
        };
        let mut list: Vec<Value> = all(c, sql, [t])?;
        for b in &mut list {
            b.as_object_mut().map(|o| o.remove("key"));
        }
        Ok(Json(json!({"meetings": list})))
    }).await
}

#[derive(Deserialize, Default)]
struct Reason {
    #[serde(default)]
    reason: String,
}

async fn cancel(State(st): State<AppState>, h: HeaderMap, AxPath(id): AxPath<String>, Json(r): Json<Reason>) -> Res<Json<Value>> {
    person(&h, "Canceling on a guest")?;
    cancel_booking(&st, id, "host", r.reason).await?;
    Ok(Json(json!({"ok": true})))
}

async fn cancel_booking(st: &AppState, id: String, by: &'static str, reason: String) -> Res<()> {
    let key = id.clone();
    write(st, move |c| {
        let Some(mut b) = booking(c, &key)? else { return Ok(Err(No::gone("That meeting is gone."))) };
        if b.status == "canceled" {
            return Ok(Ok(()));
        }
        (b.status, b.canceled_by, b.reason) = ("canceled".into(), by.into(), reason.chars().take(1000).collect());
        put_booking(c, &b)?;
        Ok(Ok(()))
    }).await?;
    sync_calendar(st, &id).await;
    Ok(())
}

async fn retry_calendar(State(st): State<AppState>, h: HeaderMap, AxPath(id): AxPath<String>) -> Res<Json<Value>> {
    person(&h, "Writing to the calendar")?;
    sync_calendar(&st, &id).await;
    let b = read(&st, move |c| booking(c, &id)).await?.ok_or_else(|| No::gone("That meeting is gone."))?;
    Ok(Json(json!({"calendar": b.calendar, "error": b.calendar_error})))
}

fn check_poll(p: &mut Poll) -> Res<()> {
    p.times.sort_unstable();
    p.times.dedup();
    if p.name.trim().is_empty() || p.times.is_empty() || p.times.len() > 60 || !(5..=720).contains(&p.minutes) {
        return Err(No::bad("poll", "A poll needs a name, a length and 1 to 60 times."));
    }
    Ok(())
}
async fn new_poll(State(st): State<AppState>, h: HeaderMap, Json(mut p): Json<Poll>) -> Res<Json<Value>> {
    person(&h, "Opening a poll")?;
    (p.id, p.open, p.chosen) = (new_id(24), true, None);
    check_poll(&mut p)?;
    write(&st, move |c| { put_poll(c, &p)?; Ok(Ok(Json(json!({"poll": p})))) }).await
}
async fn edit_poll(State(st): State<AppState>, h: HeaderMap, AxPath(id): AxPath<String>, Json(v): Json<Value>) -> Res<Json<Value>> {
    person(&h, "Changing a poll")?;
    write(&st, move |c| {
        let Some(old) = poll(c, &id)? else { return Ok(Err(No::gone("That poll is gone."))) };
        let mut p: Poll = match merged(&old, &v) { Ok(p) => p, Err(e) => return Ok(Err(e)) };
        if let Err(e) = check_poll(&mut p) {
            return Ok(Err(e));
        }
        if p.chosen.is_some_and(|t| !p.times.contains(&t)) {
            return Ok(Err(No::bad("chosen", "Pick one of the poll's times.")));
        }
        p.open = p.open && p.chosen.is_none();
        put_poll(c, &p)?;
        Ok(Ok(Json(json!({"poll": p}))))
    }).await
}
async fn drop_poll(State(st): State<AppState>, h: HeaderMap, AxPath(id): AxPath<String>) -> Res<Json<Value>> {
    person(&h, "Deleting a poll")?;
    write(&st, move |c| {
        c.execute("DELETE FROM bk_votes WHERE poll_id=?1", [&id])?;
        c.execute("DELETE FROM bk_polls WHERE id=?1", [&id])?;
        Ok(Ok(Json(json!({"ok": true}))))
    }).await
}

#[cfg(test)]
mod tests;
