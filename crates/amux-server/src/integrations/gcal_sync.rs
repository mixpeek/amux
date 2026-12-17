//! Google Calendar API client.
//!
//! Every call takes a ready access token. Tokens come from the connectors
//! user-grant mint (`api::connectors::google_calendar_token`), which owns
//! refresh and reconnect for the whole Google family, so this module never
//! reads a grant file or a client secret itself.
//! Handles timezone parsing correctly (RFC 3339 with offset preservation).

use chrono::Utc;
use serde::{Deserialize, Serialize};

/// A Google Calendar event shaped for a live read-through response. Built
/// fresh from Google's API on every `GET /api/gcal/events`; never stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub id: String,
    pub event_id: String,
    /// The Google account (email) the event was read from.
    pub account_id: String,
    pub calendar_id: String,
    /// Always "google": tells these apart from amux's own /api/cal-events.
    pub source: String,
    pub title: String,
    pub description: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub all_day: bool,
    pub location: Option<String>,
    pub status: String, // confirmed, tentative, cancelled
    pub synced_at: String,
    pub attendees: Option<String>,  // JSON array of Google attendee objects
    pub organizer: Option<String>,  // organizer's email
    pub html_link: Option<String>,  // "open in Google Calendar" URL
    pub meeting_url: Option<String>, // Meet/conference join URL, if any
    /// The calendar's own name and colors as the account shows them, so the
    /// amux view can look like Google's without a second lookup.
    #[serde(default)]
    pub calendar_name: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub fg_color: Option<String>,
    /// This account's own RSVP: accepted | tentative | declined | needsAction.
    #[serde(default)]
    pub self_response: Option<String>,
    /// The series this occurrence belongs to (an instance of a recurring
    /// event), so an edit can apply to this one or to all of them.
    #[serde(default)]
    pub recurring_event_id: Option<String>,
    /// The event's own color (Google colorId "1".."11"), over the calendar's.
    #[serde(default)]
    pub color_id: Option<String>,
    /// "transparent" shows as free; absent or "opaque" is busy.
    #[serde(default)]
    pub transparency: Option<String>,
    /// default | public | private | confidential
    #[serde(default)]
    pub visibility: Option<String>,
    /// Google's reminders object ({useDefault, overrides:[{method, minutes}]}).
    #[serde(default)]
    pub reminders: Option<serde_json::Value>,
    /// The event's time zone as Google holds it, for the editor.
    #[serde(default)]
    pub time_zone: Option<String>,
    /// Whether this account may edit the event (it organizes it or the
    /// calendar grants writer access); an invite from someone else is RSVP only.
    #[serde(default)]
    pub can_edit: bool,
}

fn untitled() -> String {
    "(No title)".to_string()
}

/// One calendar an account can see, with the presentation Google gives it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarMeta {
    pub account_id: String,
    pub id: String,
    pub name: String,
    pub color: Option<String>,
    pub fg_color: Option<String>,
    /// Shown by default in the account's own Google Calendar.
    pub selected: bool,
    pub primary: bool,
    pub access_role: Option<String>,
}

/// Build a `.../calendars/{calendar_id}[/events[/{event_id}]]` URL with each
/// ID properly percent-encoded as a path segment. Every call site here used
/// to build this with `format!(".../calendars/{}/...", calendar_id)` — plain
/// string interpolation, no encoding — which breaks for any calendar_id
/// containing a character with meaning to a URL. The built-in Google
/// "Holidays in <country>" calendar is exactly this case:
/// `en.ch#holiday@group.v.calendar.google.com` — the unencoded `#` is read
/// as a URL FRAGMENT delimiter, so everything after it (`holiday@group...`)
/// never reached the server at all; the request silently hit a
/// nonexistent `.../calendars/en.ch` resource instead.
fn calendar_events_url(calendar_id: &str, event_id: Option<&str>) -> anyhow::Result<reqwest::Url> {
    // No trailing slash on the base: url's path_segments_mut() treats a
    // trailing "/" as an empty final segment and APPENDS after it rather
    // than replacing it, so calendars/ + .push(id) produced
    // ".../calendars//michael%40floads.io/events" (a doubled slash) —
    // which Google could not parse, and reqwest could not decode the
    // response body for. Every calendar failed identically, not just the
    // ones with special characters, which is what actually gave this away.
    let mut url = reqwest::Url::parse("https://www.googleapis.com/calendar/v3/calendars")?;
    {
        let mut segs = url.path_segments_mut().map_err(|_| anyhow::anyhow!("cannot-be-a-base URL"))?;
        segs.push(calendar_id).push("events");
        if let Some(eid) = event_id {
            segs.push(eid);
        }
    }
    Ok(url)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoogleCalendarEvent {
    pub id: String,
    // Google OMITS summary on an untitled or busy-only event. As a required
    // field every such event failed to parse and was dropped by the
    // filter_map below, so the amux calendar silently showed fewer events
    // than Google's own (2026-10-10 calendar parity work).
    #[serde(default = "untitled")]
    pub summary: String,
    pub description: Option<String>,
    pub start: GoogleDateTime,
    pub end: GoogleDateTime,
    pub location: Option<String>,
    pub status: String, // "confirmed", "tentative", "cancelled"
    // Google's events.list already returns these (no `fields=` restriction on
    // the request) — they were simply never deserialized, so serde silently
    // dropped them and no meeting link/attendees/organizer ever reached the
    // DB or the dashboard.
    #[serde(rename = "htmlLink")]
    pub html_link: Option<String>,
    #[serde(rename = "hangoutLink")]
    pub hangout_link: Option<String>,
    #[serde(rename = "conferenceData")]
    pub conference_data: Option<GoogleConferenceData>,
    pub attendees: Option<Vec<GoogleAttendee>>,
    pub organizer: Option<GoogleOrganizer>,
    #[serde(rename = "recurringEventId", default)]
    pub recurring_event_id: Option<String>,
    #[serde(rename = "colorId", default)]
    pub color_id: Option<String>,
    #[serde(default)]
    pub transparency: Option<String>,
    #[serde(default)]
    pub visibility: Option<String>,
    #[serde(default)]
    pub reminders: Option<serde_json::Value>,
    #[serde(rename = "guestsCanModify", default)]
    pub guests_can_modify: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoogleDateTime {
    #[serde(rename = "dateTime")]
    pub date_time: Option<String>, // RFC 3339 with timezone
    pub date: Option<String>, // YYYY-MM-DD for all-day events
    #[serde(rename = "timeZone")]
    pub time_zone: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoogleConferenceData {
    #[serde(rename = "entryPoints")]
    pub entry_points: Option<Vec<GoogleEntryPoint>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoogleEntryPoint {
    #[serde(rename = "entryPointType")]
    pub entry_point_type: String, // "video" | "phone" | "sip" | "more"
    pub uri: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoogleAttendee {
    pub email: Option<String>,
    #[serde(rename = "displayName")]
    pub display_name: Option<String>,
    #[serde(rename = "responseStatus")]
    pub response_status: Option<String>, // "needsAction" | "declined" | "tentative" | "accepted"
    #[serde(default)]
    pub organizer: bool,
    #[serde(rename = "self", default)]
    pub is_self: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoogleOrganizer {
    pub email: Option<String>,
    #[serde(rename = "self", default)]
    pub is_self: bool,
    #[serde(rename = "displayName")]
    pub display_name: Option<String>,
}

/// Parse Google DateTime to RFC 3339 string, preserving timezone
fn parse_google_datetime(gdt: &GoogleDateTime, all_day: bool) -> Option<String> {
    if let Some(dt_str) = &gdt.date_time {
        // Google returns RFC 3339: "2026-08-25T10:00:00+02:00"
        // Keep it as-is (preserves timezone offset)
        Some(dt_str.clone())
    } else if let Some(date_str) = &gdt.date {
        // All-day events: "2026-08-25", kept ISO so the dashboard calendar
        // parses it (the compact iCal form belonged to a feed that is gone).
        if all_day {
            Some(date_str.clone())
        } else {
            None
        }
    } else {
        None
    }
}

/// The insert URL for a new event. `sendUpdates` is always explicit: `none`
/// unless the caller has already cleared `send_invites` with the owner gate
/// in `api::gcal`, because Google's invitation is an email to the attendees,
/// who are usually outside the company.
pub(crate) fn create_event_url(calendar_id: &str, send_invites: bool) -> anyhow::Result<reqwest::Url> {
    let mut url = calendar_events_url(calendar_id, None)?;
    url.query_pairs_mut().append_pair("sendUpdates", if send_invites { "all" } else { "none" });
    Ok(url)
}


/// Fetch events from every calendar the account can see, within
/// [`SYNC_WINDOW_DAYS`] either side of now. `account_id` is the Google
/// account (email) and is stamped on each event.
pub async fn fetch_calendar_events(access_token: &str, account_id: &str) -> anyhow::Result<Vec<CalendarEvent>> {
    let calendars = fetch_calendar_list(access_token).await?;

    let mut all_events = Vec::new();

    // Fetch events from each calendar
    for calendar_id in calendars {
        match fetch_events_for_calendar(access_token, &calendar_id).await {
            Ok(events) => {
                let event_count = events.len();
                // Convert events to our format
                for event in events {
                    all_events.push(convert_event(&event, account_id, &calendar_id));
                }
                tracing::debug!("Fetched {} events from calendar {}", event_count, calendar_id);
            }
            Err(e) => {
                tracing::warn!("Failed to fetch events from calendar {}: {}", calendar_id, e);
            }
        }
    }

    Ok(all_events)
}

/// Every calendar the account can see, with name, colors and default visibility.
pub async fn fetch_calendar_meta(access_token: &str, account_id: &str) -> anyhow::Result<Vec<CalendarMeta>> {
    let client = reqwest::Client::new();
    let mut out = Vec::new();
    let mut page: Option<String> = None;
    for _ in 0..10 {
        let mut req = client
            .get("https://www.googleapis.com/calendar/v3/users/me/calendarList")
            .header("Authorization", format!("Bearer {access_token}"))
            .query(&[("maxResults", "250")]);
        if let Some(t) = &page {
            req = req.query(&[("pageToken", t.as_str())]);
        }
        let response = req.send().await?;
        let status = response.status();
        let data: serde_json::Value = response.json().await?;
        if !status.is_success() {
            return Err(anyhow::anyhow!("calendarList request failed: {status} {data}"));
        }
        for item in data.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default() {
            let Some(id) = item.get("id").and_then(|v| v.as_str()) else { continue };
            let str_of = |k: &str| item.get(k).and_then(|v| v.as_str()).map(str::to_string);
            out.push(CalendarMeta {
                account_id: account_id.to_string(),
                id: id.to_string(),
                name: str_of("summaryOverride").or_else(|| str_of("summary")).unwrap_or_else(|| id.to_string()),
                color: str_of("backgroundColor"),
                fg_color: str_of("foregroundColor"),
                selected: item.get("selected").and_then(|v| v.as_bool()).unwrap_or(false),
                primary: item.get("primary").and_then(|v| v.as_bool()).unwrap_or(false),
                access_role: str_of("accessRole"),
            });
        }
        page = data.get("nextPageToken").and_then(|v| v.as_str()).map(str::to_string);
        if page.is_none() {
            break;
        }
    }
    Ok(out)
}

/// Events of one calendar in [time_min, time_max): recurring events EXPANDED
/// into their occurrences (singleEvents), ordered, every page followed.
/// Without singleEvents a weekly meeting came back as its series template on
/// the day the series began, so it was missing from every later week.
pub async fn fetch_calendar_window(
    access_token: &str,
    cal: &CalendarMeta,
    time_min: &str,
    time_max: &str,
) -> anyhow::Result<Vec<CalendarEvent>> {
    let client = reqwest::Client::new();
    let url = calendar_events_url(&cal.id, None)?;
    let mut out = Vec::new();
    let mut page: Option<String> = None;
    for _ in 0..20 {
        let mut req = client
            .get(url.clone())
            .header("Authorization", format!("Bearer {access_token}"))
            .query(&[
                ("timeMin", time_min),
                ("timeMax", time_max),
                ("singleEvents", "true"),
                ("orderBy", "startTime"),
                ("maxResults", "2500"),
            ]);
        if let Some(t) = &page {
            req = req.query(&[("pageToken", t.as_str())]);
        }
        let response = req.send().await?;
        let status = response.status();
        let data: serde_json::Value = response.json().await?;
        if !status.is_success() {
            return Err(anyhow::anyhow!("events.list for calendar {} failed: {} {}", cal.id, status, data));
        }
        let mut unparsed = 0usize;
        for item in data.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default() {
            match serde_json::from_value::<GoogleCalendarEvent>(item) {
                Ok(ev) if ev.status == "cancelled" => {}
                Ok(ev) => {
                    let mut e = convert_event(&ev, &cal.account_id, &cal.id);
                    // A writer or owner of the calendar edits its events, unless
                    // the event is an invite organized elsewhere (then RSVP only).
                    let writer = matches!(cal.access_role.as_deref(), Some("owner" | "writer"));
                    let invited = ev.organizer.as_ref().is_some_and(|o| !o.is_self)
                        && ev.attendees.as_ref().is_some_and(|a| a.iter().any(|x| x.is_self));
                    e.can_edit = e.can_edit || (writer && !invited);
                    e.calendar_name = Some(cal.name.clone());
                    e.color = cal.color.clone();
                    e.fg_color = cal.fg_color.clone();
                    out.push(e);
                }
                Err(_) => unparsed += 1,
            }
        }
        if unparsed > 0 {
            tracing::warn!(target: "amux::gcal", calendar = %cal.id, unparsed, verdict = "gcal_event_unparsed",
                "events Google returned that amux could not parse; they are missing from the view");
        }
        page = data.get("nextPageToken").and_then(|v| v.as_str()).map(str::to_string);
        if page.is_none() {
            break;
        }
    }
    Ok(out)
}

/// Fetch list of calendar IDs
async fn fetch_calendar_list(access_token: &str) -> anyhow::Result<Vec<String>> {
    let client = reqwest::Client::new();
    let response = client
        .get("https://www.googleapis.com/calendar/v3/users/me/calendarList")
        .header("Authorization", format!("Bearer {}", access_token))
        .send()
        .await?;

    // Status was never checked here — an error response (e.g. a scope
    // problem) still has a JSON body, .get("items") on it is None, and
    // unwrap_or(&vec![]) silently produced an empty Vec with no error
    // anywhere. Surfacing status + raw item count so a future gap here
    // (fewer calendars synced than the account can actually see) is
    // diagnosable from the log instead of requiring a manual API replay.
    let status = response.status();
    let data: serde_json::Value = response.json().await?;
    if !status.is_success() {
        return Err(anyhow::anyhow!("calendarList request failed: {} {}", status, data));
    }

    let items = data.get("items").and_then(|items| items.as_array()).cloned().unwrap_or_default();
    let calendar_ids: Vec<String> = items
        .iter()
        .filter_map(|item| item.get("id").and_then(|id| id.as_str()).map(|s| s.to_string()))
        .collect();

    tracing::info!(
        "calendarList: {} calendar(s) visible, {} carried an id: {:?}. nextPageToken present: {}",
        items.len(), calendar_ids.len(), calendar_ids,
        data.get("nextPageToken").is_some(),
    );

    Ok(calendar_ids)
}

/// How far back/forward `GET /api/gcal/events` looks on each live call.
pub const SYNC_WINDOW_DAYS: i64 = 90;

/// Fetch events from a specific calendar
async fn fetch_events_for_calendar(access_token: &str, calendar_id: &str) -> anyhow::Result<Vec<GoogleCalendarEvent>> {
    let client = reqwest::Client::new();

    let now = chrono::Utc::now();
    let start_time = (now - chrono::Duration::days(SYNC_WINDOW_DAYS)).to_rfc3339();
    let end_time = (now + chrono::Duration::days(SYNC_WINDOW_DAYS)).to_rfc3339();

    let url = calendar_events_url(calendar_id, None)?;

    let response = client
        .get(url)
        .header("Authorization", format!("Bearer {}", access_token))
        .query(&[("timeMin", start_time.as_str()), ("timeMax", end_time.as_str()), ("maxResults", "250")])
        .send()
        .await?;

    // Same silent-empty-on-error gap as fetch_calendar_list: an error
    // response body still parses as JSON, .get("items") on it is None, and
    // this returned Ok(vec![]) with no trace anywhere that anything had
    // gone wrong for that specific calendar.
    let status = response.status();
    let data: serde_json::Value = response.json().await?;
    if !status.is_success() {
        return Err(anyhow::anyhow!("events.list for calendar {} failed: {} {}", calendar_id, status, data));
    }

    let events: Vec<GoogleCalendarEvent> = data
        .get("items")
        .and_then(|items| items.as_array())
        .unwrap_or(&vec![])
        .iter()
        .filter_map(|item| serde_json::from_value(item.clone()).ok())
        .collect();

    Ok(events)
}

/// Convert Google Calendar event to our CalendarEvent format
pub fn convert_event(
    google_event: &GoogleCalendarEvent,
    account_id: &str,
    calendar_id: &str,
) -> CalendarEvent {
    let all_day = google_event.start.date.is_some();

    // Prefer the modern conferenceData video entry point; hangoutLink is the
    // older/deprecated field Google still populates for many Meet events.
    let meeting_url = google_event
        .conference_data
        .as_ref()
        .and_then(|cd| cd.entry_points.as_ref())
        .and_then(|eps| eps.iter().find(|e| e.entry_point_type == "video"))
        .and_then(|e| e.uri.clone())
        .or_else(|| google_event.hangout_link.clone());

    let attendees = google_event
        .attendees
        .as_ref()
        .and_then(|a| serde_json::to_string(a).ok());
    let self_response = google_event
        .attendees
        .as_ref()
        .and_then(|a| a.iter().find(|x| x.is_self))
        .and_then(|x| x.response_status.clone());

    CalendarEvent {
        id: format!("{}:{}:{}", account_id, calendar_id, google_event.id),
        event_id: google_event.id.clone(),
        account_id: account_id.to_string(),
        calendar_id: calendar_id.to_string(),
        source: "google".to_string(),
        title: google_event.summary.clone(),
        description: google_event.description.clone(),
        start_time: parse_google_datetime(&google_event.start, all_day),
        end_time: parse_google_datetime(&google_event.end, all_day),
        all_day,
        location: google_event.location.clone(),
        status: match google_event.status.as_str() {
            "cancelled" => "cancelled",
            "tentative" => "tentative",
            _ => "confirmed",
        }
        .to_string(),
        synced_at: Utc::now().to_rfc3339(),
        html_link: google_event.html_link.clone(),
        meeting_url,
        organizer: google_event.organizer.as_ref().and_then(|o| o.email.clone()),
        attendees,
        calendar_name: None,
        color: None,
        fg_color: None,
        self_response,
        recurring_event_id: google_event.recurring_event_id.clone(),
        color_id: google_event.color_id.clone(),
        transparency: google_event.transparency.clone(),
        visibility: google_event.visibility.clone(),
        reminders: google_event.reminders.clone(),
        time_zone: google_event.start.time_zone.clone(),
        // Refined by the window read with the calendar's access role.
        can_edit: google_event.organizer.as_ref().is_some_and(|o| o.is_self) || google_event.guests_can_modify,
    }
}

/// Two-way write path (owner, 2026-12-16: the amux calendar becomes the
/// source of truth across every calendar). Each call is one Google request
/// with the account's token; amux keeps no copy, so there is nothing to
/// reconcile. `sendUpdates` is always explicit and decided by the caller's
/// owner gate in `api::gcal`, because Google's update emails go to guests.
async fn google_call(
    token: &str,
    method: reqwest::Method,
    url: reqwest::Url,
    body: Option<&serde_json::Value>,
) -> anyhow::Result<serde_json::Value> {
    let mut req = reqwest::Client::new().request(method.clone(), url).header("Authorization", format!("Bearer {token}"));
    if let Some(b) = body {
        req = req.json(b);
    }
    let resp = req.send().await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow::anyhow!("Google {method} failed: {status} {}", text.chars().take(600).collect::<String>()));
    }
    if text.trim().is_empty() {
        return Ok(serde_json::Value::Null);
    }
    Ok(serde_json::from_str(&text)?)
}

fn with_send_updates(mut url: reqwest::Url, send_updates: bool, conference: bool) -> reqwest::Url {
    url.query_pairs_mut().append_pair("sendUpdates", if send_updates { "all" } else { "none" });
    if conference {
        url.query_pairs_mut().append_pair("conferenceDataVersion", "1");
    }
    url
}

pub async fn get_event(token: &str, calendar_id: &str, event_id: &str) -> anyhow::Result<serde_json::Value> {
    google_call(token, reqwest::Method::GET, calendar_events_url(calendar_id, Some(event_id))?, None).await
}

pub async fn insert_event(token: &str, calendar_id: &str, event: &serde_json::Value, send_updates: bool) -> anyhow::Result<serde_json::Value> {
    let mut url = create_event_url(calendar_id, send_updates)?;
    if event.get("conferenceData").is_some() {
        url.query_pairs_mut().append_pair("conferenceDataVersion", "1");
    }
    google_call(token, reqwest::Method::POST, url, Some(event)).await
}

pub async fn patch_event(token: &str, calendar_id: &str, event_id: &str, patch: &serde_json::Value, send_updates: bool) -> anyhow::Result<serde_json::Value> {
    let conference = patch.get("conferenceData").is_some();
    let url = with_send_updates(calendar_events_url(calendar_id, Some(event_id))?, send_updates, conference);
    google_call(token, reqwest::Method::PATCH, url, Some(patch)).await
}

pub async fn delete_event(token: &str, calendar_id: &str, event_id: &str, send_updates: bool) -> anyhow::Result<()> {
    let url = with_send_updates(calendar_events_url(calendar_id, Some(event_id))?, send_updates, false);
    match google_call(token, reqwest::Method::DELETE, url, None).await {
        Ok(_) => Ok(()),
        // Deleted already (a second press, the whole series removed first, or
        // another device): what was asked for is true, so it is not an error.
        Err(e) if already_deleted(&e.to_string()) => {
            tracing::info!(target: "amux::gcal", verdict = "gcal_event_already_gone", "the event to delete was already deleted on Google");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Google answers a delete of a deleted event 410. A 404 stays an error: it
/// also means the wrong calendar or no access.
fn already_deleted(err: &str) -> bool {
    err.starts_with("Google DELETE failed: 410 ")
}

#[cfg(test)]
mod already_deleted_tests {
    #[test]
    fn only_a_410_on_delete_reads_as_already_deleted() {
        assert!(super::already_deleted("Google DELETE failed: 410 Gone {\"error\":{}}"));
        assert!(!super::already_deleted("Google DELETE failed: 404 Not Found {}"));
        assert!(!super::already_deleted("Google DELETE failed: 403 Forbidden {\"x\":\"410 \"}"));
        assert!(!super::already_deleted("Google PATCH failed: 410 Gone {}"));
    }
}

/// Move an event to another calendar of the same account.
pub async fn move_event(token: &str, calendar_id: &str, event_id: &str, destination: &str, send_updates: bool) -> anyhow::Result<serde_json::Value> {
    let mut url = calendar_events_url(calendar_id, Some(event_id))?;
    url.path_segments_mut().map_err(|_| anyhow::anyhow!("bad url"))?.push("move");
    url.query_pairs_mut().append_pair("destination", destination);
    let url = with_send_updates(url, send_updates, false);
    google_call(token, reqwest::Method::POST, url, None).await
}

/// The friendly event body amux's editor sends, translated to Google's
/// shape. Only keys present are written, so a PATCH changes exactly what the
/// person changed.
///
///   title, description, location, start_time, end_time, all_day, time_zone,
///   recurrence ["RRULE:..."], attendees [email | {email, optional}],
///   reminders {use_default, overrides:[{method, minutes}]}, color_id,
///   busy (bool), visibility, add_meet (bool)
pub fn google_event_body(req: &serde_json::Value) -> serde_json::Value {
    use serde_json::{json, Value};
    let mut ev = serde_json::Map::new();
    let s = |k: &str| req.get(k).and_then(Value::as_str);
    if let Some(v) = s("title") { ev.insert("summary".into(), json!(v)); }
    if let Some(v) = req.get("description") { ev.insert("description".into(), v.clone()); }
    if let Some(v) = req.get("location") { ev.insert("location".into(), v.clone()); }
    let all_day = req.get("all_day").and_then(Value::as_bool).unwrap_or(false);
    let tz = s("time_zone");
    let when = |t: &str| {
        if all_day || (t.len() == 10 && !t.contains('T')) {
            json!({"date": &t[..10.min(t.len())], "dateTime": Value::Null})
        } else {
            let mut o = json!({"dateTime": t, "date": Value::Null});
            if let Some(z) = tz { o["timeZone"] = json!(z); }
            o
        }
    };
    if let Some(t) = s("start_time") { ev.insert("start".into(), when(t)); }
    if let Some(t) = s("end_time") { ev.insert("end".into(), when(t)); }
    if let Some(v) = req.get("recurrence") { ev.insert("recurrence".into(), v.clone()); }
    if let Some(list) = req.get("attendees").and_then(Value::as_array) {
        let a: Vec<Value> = list.iter().filter_map(|x| match x {
            Value::String(e) => Some(json!({"email": e})),
            Value::Object(_) => Some(x.clone()),
            _ => None,
        }).collect();
        ev.insert("attendees".into(), Value::Array(a));
    }
    if let Some(r) = req.get("reminders").filter(|r| r.is_object()) {
        let use_default = r.get("use_default").or_else(|| r.get("useDefault")).and_then(Value::as_bool).unwrap_or(false);
        let overrides = r.get("overrides").cloned().unwrap_or(json!([]));
        ev.insert("reminders".into(), if use_default { json!({"useDefault": true}) } else { json!({"useDefault": false, "overrides": overrides}) });
    }
    if let Some(v) = req.get("color_id") { ev.insert("colorId".into(), v.clone()); }
    if let Some(b) = req.get("busy").and_then(Value::as_bool) {
        ev.insert("transparency".into(), json!(if b { "opaque" } else { "transparent" }));
    }
    if let Some(v) = s("visibility") { ev.insert("visibility".into(), json!(v)); }
    if req.get("add_meet").and_then(Value::as_bool) == Some(true) {
        let id = format!("amux-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default());
        ev.insert("conferenceData".into(), json!({"createRequest": {"requestId": id, "conferenceSolutionKey": {"type": "hangoutsMeet"}}}));
    } else if req.get("add_meet").and_then(Value::as_bool) == Some(false) {
        ev.insert("conferenceData".into(), Value::Null);
    }
    Value::Object(ev)
}

#[cfg(test)]
mod tests {
    /// Parity with Google's own view (2026-10-10): an untitled event must
    /// survive parsing, and the account's own RSVP must come through.
    #[test]
    fn an_untitled_event_parses_and_carries_the_accounts_own_rsvp() {
        let raw = serde_json::json!({
            "id": "e1", "status": "confirmed",
            "start": {"dateTime": "2026-10-10T14:00:00-04:00"},
            "end": {"dateTime": "2026-10-10T15:00:00-04:00"},
            "attendees": [
                {"email": "someone@x.com", "responseStatus": "accepted"},
                {"email": "me@x.com", "responseStatus": "declined", "self": true}
            ]
        });
        let ev: GoogleCalendarEvent = serde_json::from_value(raw).expect("untitled events must parse");
        assert_eq!(ev.summary, "(No title)");
        let c = convert_event(&ev, "me@x.com", "primary");
        assert_eq!(c.self_response.as_deref(), Some("declined"));
        assert_eq!(c.title, "(No title)");
    }

    use super::*;

    #[test]
    fn test_parse_google_datetime_with_timezone() {
        let gdt = GoogleDateTime {
            date_time: Some("2026-08-25T10:00:00+02:00".to_string()),
            date: None,
            time_zone: None,
        };

        let result = parse_google_datetime(&gdt, false);
        assert_eq!(result, Some("2026-08-25T10:00:00+02:00".to_string()));
        // Verify timezone offset is preserved (not stripped)
        assert!(result.unwrap().contains("+02:00"));
    }

    #[test]
    fn test_parse_google_datetime_allday() {
        let gdt = GoogleDateTime {
            date_time: None,
            date: Some("2026-08-25".to_string()),
            time_zone: None,
        };

        let result = parse_google_datetime(&gdt, true);
        assert_eq!(result, Some("2026-08-25".to_string()));
    }

    #[test]
    fn test_convert_event() {
        let google_event = GoogleCalendarEvent {
            id: "evt123".to_string(),
            summary: "Meeting".to_string(),
            description: Some("Team sync".to_string()),
            start: GoogleDateTime {
                date_time: Some("2026-08-25T10:00:00Z".to_string()),
                date: None,
                time_zone: None,
            },
            end: GoogleDateTime {
                date_time: Some("2026-08-25T11:00:00Z".to_string()),
                date: None,
                time_zone: None,
            },
            location: Some("Room 101".to_string()),
            status: "confirmed".to_string(),
            html_link: None,
            hangout_link: None,
            conference_data: None,
            attendees: None,
            organizer: None,
            recurring_event_id: None,
            color_id: None,
            transparency: None,
            visibility: None,
            reminders: None,
            guests_can_modify: false,
        };

        let event = convert_event(&google_event, "someone@example.com", "primary");
        assert_eq!(event.event_id, "evt123");
        assert_eq!(event.account_id, "someone@example.com");
        assert_eq!(event.source, "google");
        assert_eq!(event.title, "Meeting");
        assert_eq!(event.location, Some("Room 101".to_string()));
        assert!(!event.all_day);
        assert_eq!(event.status, "confirmed");
    }

    #[test]
    fn the_editor_body_becomes_googles_shape_and_only_what_was_sent() {
        let b = google_event_body(&serde_json::json!({
            "title": "Standup", "start_time": "2026-12-17T09:00:00", "end_time": "2026-12-17T09:15:00",
            "time_zone": "America/New_York", "recurrence": ["RRULE:FREQ=WEEKLY;BYDAY=MO,WE"],
            "attendees": ["a@x.com", {"email": "b@x.com", "optional": true}],
            "reminders": {"use_default": false, "overrides": [{"method": "popup", "minutes": 10}]},
            "busy": false, "add_meet": true, "color_id": "5"
        }));
        assert_eq!(b["summary"], "Standup");
        assert_eq!(b["start"]["dateTime"], "2026-12-17T09:00:00");
        assert_eq!(b["start"]["timeZone"], "America/New_York");
        assert_eq!(b["attendees"][0]["email"], "a@x.com");
        assert_eq!(b["attendees"][1]["optional"], true);
        assert_eq!(b["reminders"]["overrides"][0]["minutes"], 10);
        assert_eq!(b["transparency"], "transparent");
        assert_eq!(b["colorId"], "5");
        assert_eq!(b["conferenceData"]["createRequest"]["conferenceSolutionKey"]["type"], "hangoutsMeet");
        assert!(b.get("location").is_none() && b.get("description").is_none(), "nothing unsent is written: {b}");
        let d = google_event_body(&serde_json::json!({"start_time": "2026-12-24", "end_time": "2026-12-25", "all_day": true}));
        assert_eq!(d["start"]["date"], "2026-12-24");
        assert!(d["start"]["dateTime"].is_null(), "an all-day move clears the time: {d}");
    }

    #[test]
    fn an_occurrence_carries_its_series_and_whether_this_account_may_edit_it() {
        let raw = serde_json::json!({
            "id": "e1_20261217T140000Z", "status": "confirmed", "recurringEventId": "e1",
            "start": {"dateTime": "2026-12-17T09:00:00-05:00", "timeZone": "America/New_York"},
            "end": {"dateTime": "2026-12-17T09:30:00-05:00"},
            "organizer": {"email": "me@x.com", "self": true}, "colorId": "3", "transparency": "transparent"
        });
        let ev: GoogleCalendarEvent = serde_json::from_value(raw).unwrap();
        let c = convert_event(&ev, "me@x.com", "primary");
        assert_eq!(c.recurring_event_id.as_deref(), Some("e1"));
        assert_eq!(c.time_zone.as_deref(), Some("America/New_York"));
        assert!(c.can_edit, "the organizer edits");
        let invite: GoogleCalendarEvent = serde_json::from_value(serde_json::json!({
            "id": "i1", "status": "confirmed",
            "start": {"dateTime": "2026-12-17T09:00:00-05:00"}, "end": {"dateTime": "2026-12-17T10:00:00-05:00"},
            "organizer": {"email": "them@y.com"}, "attendees": [{"email": "me@x.com", "self": true, "responseStatus": "needsAction"}]
        })).unwrap();
        assert!(!convert_event(&invite, "me@x.com", "primary").can_edit, "someone else's invite is RSVP only");
    }
}
