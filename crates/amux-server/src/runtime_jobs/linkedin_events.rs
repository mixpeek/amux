//! LinkedIn activity as events, so a subscription or an event-triggered
//! schedule can act when something happens on the owner's LinkedIn (owner,
//! 2026-11-15: "can you add linkedin messages to the event subscription";
//! 2026-12-08: "Make sure we can subscribe to linkedin activity in amux
//! schedulers"). LinkedIn sends no notification email to any connected inbox,
//! so `email.received` cannot carry any of it.
//!
//! Three read-only feeds, each its own page read on the AMUX_LINKEDIN_PROFILE browser profile about
//! every 45 minutes (AMUX_LINKEDIN_EVENTS_SECS, default 2700; LinkedIn flags
//! rapid automated activity). Each read starts a browser route, evaluates a
//! text-only script, and stops the route. The job never clicks or types.
//!
//! - `linkedin.message_received`: https://www.linkedin.com/messaging/thread/new/
//!   shows the conversation list beside an empty compose pane, so no
//!   conversation is opened: `/messaging/` itself opens the newest thread,
//!   which marks it read. A new row (read or not) is one event, keyed by
//!   participant names and snippet, so one new message fires once and the next
//!   message in the same conversation fires again. The list carries no thread
//!   or profile link (rows are click targets), so `conversation_url` is the
//!   inbox.
//! - `linkedin.notification`: https://www.linkedin.com/notifications/, one
//!   event per notification card (a comment, reaction or mention on the
//!   owner's posts, a profile view, and so on), with `kind` classified from
//!   the card's text. OPENING THIS PAGE CLEARS LINKEDIN'S UNREAD NOTIFICATION
//!   BADGE, for the owner too: that is LinkedIn's behaviour on any visit, and
//!   it is the cost of reading the feed. AMUX_LINKEDIN_NOTIFICATIONS=0 turns
//!   this feed off.
//! - `linkedin.invitation_received`:
//!   https://www.linkedin.com/mynetwork/invitation-manager/received/, one
//!   event per pending connection invitation. Reading the page accepts and
//!   ignores nothing.
//!
//! The first read of each feed only records what is there: items already
//! listed are history, not news. The notification and invitation selectors
//! are written against visible text and ARIA labels rather than class names,
//! because they were not checked against the live page when written; a read
//! that finds nothing logs `linkedin_events_empty_list` with the feed and the
//! page, so a selector that stopped matching shows up in a log sweep.
//!
//! The last read time is kept on disk per feed, so a server restart (the
//! builder swaps the binary on every deploy) does not read LinkedIn again early.
//!
//! Off until AMUX_LINKEDIN_PROFILE names the profile, with AMUX_LINKEDIN_EVENTS_SECS=0, and in an
//! isolated (e2e) server.
//! Verdicts: linkedin_events_off_no_profile, linkedin_events_emitted, linkedin_events_seeded,
//! linkedin_events_read_failed, linkedin_events_signed_out, linkedin_events_empty_list,
//! linkedin_events_state_unsaved.

use super::registry::ids;
use crate::api::AppState;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const JOB: &str = ids::LINKEDIN_EVENTS;
/// The route's session name: what the browser audit events are attributed to.
const ROUTE_SESSION: &str = "linkedin-events";
/// The browser profile signed in to LinkedIn: AMUX_LINKEDIN_PROFILE. Unset, the job is
/// off: no install shares the author's profile name, and reading with a wrong one only
/// logged a failed read every 45 minutes (reported by an amux user, 2026-12-16).
fn profile() -> Option<String> {
    std::env::var("AMUX_LINKEDIN_PROFILE").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}
const LIST_URL: &str = "https://www.linkedin.com/messaging/thread/new/";
const INBOX_URL: &str = "https://www.linkedin.com/messaging/";
const DEFAULT_SECS: i64 = 2700;
/// How often the loop wakes to check whether a read is due.
const WAKE_SECS: u64 = 300;
const SEEN_CAP: usize = 2000;

/// Reads the conversation list. Text only, no clicks.
const LIST_JS: &str = r#"(() => {
  const t = (e, s) => { const x = e.querySelector(s); return x ? x.textContent.replace(/\s+/g, ' ').trim() : ''; };
  const rows = [...document.querySelectorAll('li[class*=conversation-listitem]')].map(li => {
    const all = li.textContent.replace(/\s+/g, ' ');
    return {
      name: t(li, '.msg-conversation-listitem__participant-names'),
      snippet: t(li, '.msg-conversation-card__message-snippet'),
      time: t(li, 'time'),
      unread: !!li.querySelector('.msg-conversation-card__message-snippet--unread, .notification-badge--show'),
      inmail: /\bInMail\b/.test(all),
      sponsored: /\bSponsored\b/.test(all),
    };
  });
  return JSON.stringify({ href: location.href, rows });
})()"#;

#[derive(Default)]
struct Watch {
    seeded: bool,
    last_read: i64,
    seen: Vec<String>,
}

/// One conversation's latest message: names plus snippet.
pub(crate) fn row_key(row: &Value) -> String {
    use sha2::{Digest, Sha256};
    let text = format!("{}\u{1f}{}", row["name"].as_str().unwrap_or(""), row["snippet"].as_str().unwrap_or(""));
    format!("{:x}", Sha256::digest(text.as_bytes()))[..24].to_string()
}

/// The rows to announce: from someone else and not seen before, read or not.
/// A message the owner already opened on the phone is still news to the
/// worker waiting on that person (it used to need `unread`, so a reply read
/// first never fired and never stopped the sequence). Pure, so the cut is
/// tested without LinkedIn.
pub(crate) fn fresh<'a>(rows: &'a [Value], seen: &[String]) -> Vec<&'a Value> {
    rows.iter()
        .filter(|r| !r["name"].as_str().unwrap_or("").is_empty())
        .filter(|r| !r["snippet"].as_str().unwrap_or("").starts_with("You:"))
        .filter(|r| !seen.contains(&row_key(r)))
        .collect()
}

/// The event body for one row.
pub(crate) fn event_data(row: &Value) -> Value {
    json!({
        "account": profile().unwrap_or_default(),
        "from_name": row["name"],
        "snippet": row["snippet"],
        "time_label": row["time"],
        "is_inmail": row["inmail"].as_bool().unwrap_or(false),
        "sponsored": row["sponsored"].as_bool().unwrap_or(false),
        "conversation_url": INBOX_URL,
        "key": row_key(row),
    })
}

/// Why a read cannot be used, if it cannot: not the list, or a list that has
/// not rendered yet. The first live read (2026-11-15 09:55) evaluated the page
/// before LinkedIn filled it, found 0 rows and seeded on them, which would have
/// announced every conversation already listed as new on the next read.
pub(crate) fn unusable(href: &str, rows: &[Value]) -> Option<&'static str> {
    not_the_list(href).or(if rows.is_empty() { Some("empty list") } else { None })
}

/// Why the page is not the conversation list, if it is not.
pub(crate) fn not_the_list(href: &str) -> Option<&'static str> {
    if href.contains("/login") || href.contains("/checkpoint") || href.contains("/authwall") || href.contains("/uas/") {
        Some("signed out")
    } else if !href.contains("linkedin.com/messaging") {
        Some("not the messaging page")
    } else {
        None
    }
}

// ---- notifications and invitations -------------------------------------------

/// Reads the notification cards. Text and links only, no clicks. Tolerant on
/// purpose: a card is an `article` (or a list item) under the notifications
/// list, found by LinkedIn's `nt-card` naming when it is there and by any
/// list item that carries a time label otherwise.
const NOTIFICATIONS_JS: &str = r#"(() => {
  const clean = s => (s || '').replace(/\s+/g, ' ').trim();
  let cards = [...document.querySelectorAll('article[class*=nt-card], div[class*=nt-card][data-finite-scroll-hotkey-item]')];
  if (!cards.length) {
    const main = document.querySelector('main') || document.body;
    cards = [...main.querySelectorAll('article, li')].filter(c => c.querySelector('time, [class*=time-ago]') && clean(c.textContent).length > 20);
  }
  const rows = cards.map(c => {
    const head = c.querySelector('[class*=nt-card__headline], [class*=headline], p, span[dir]') || c;
    const text = clean(head.textContent).replace(/\s*…?\s*(see more|more)$/i, '');
    const strong = c.querySelector('strong');
    const time = clean((c.querySelector('time, [class*=time-ago], [class*=nt-card__time]') || {}).textContent);
    const link = [...c.querySelectorAll('a[href]')].map(a => a.href).find(h => /linkedin\.com\/(feed|posts|in|me|notifications|analytics|company)/.test(h) && !/\/notifications\/?$/.test(h)) || '';
    return { actor: strong ? clean(strong.textContent) : '', text, time, url: link };
  }).filter(r => r.text);
  const empty = /no new notifications|you.re all caught up/i.test(document.body ? document.body.innerText : '');
  return JSON.stringify({ href: location.href, rows, empty });
})()"#;

/// Reads the pending invitations. Names come from the Accept button's ARIA
/// label ("Accept Jane Doe's invitation"), which LinkedIn keeps stable for
/// screen readers; the button is read, never pressed.
const INVITATIONS_JS: &str = r#"(() => {
  const clean = s => (s || '').replace(/\s+/g, ' ').trim();
  const accepts = [...document.querySelectorAll('button[aria-label^="Accept"]')];
  const rows = accepts.map(b => {
    const label = b.getAttribute('aria-label') || '';
    const m = label.match(/^Accept\s+(.+?)(?:’|')s?\s+invitation/i);
    const card = b.closest('li, [role=listitem], section, article') || b.parentElement;
    const lines = (card ? card.innerText : '').split('\n').map(clean).filter(Boolean)
      .filter(l => !/^(accept|ignore|message|show more|see more)$/i.test(l) && !/mutual connection/i.test(l));
    const name = m ? clean(m[1]) : (lines[0] || '');
    const i = lines.indexOf(name);
    const headline = i >= 0 && lines[i + 1] ? lines[i + 1] : (lines[1] || '');
    const noteEl = card && card.querySelector('[class*=custom-message], blockquote, q');
    const note = noteEl ? clean(noteEl.textContent) : (lines.find(l => /^[“"].+[”"]$/.test(l)) || '');
    return { name, headline, note };
  }).filter(r => r.name);
  const empty = /no pending invitations|no new invitations|you don.t have any (pending )?invitations/i.test(document.body ? document.body.innerText : '');
  return JSON.stringify({ href: location.href, rows, empty });
})()"#;

const NOTIFICATIONS_URL: &str = "https://www.linkedin.com/notifications/";
const INVITATIONS_URL: &str = "https://www.linkedin.com/mynetwork/invitation-manager/received/";

/// What a notification is about, from its text. Pure, so the vocabulary is
/// tested without LinkedIn. `other` is a real answer: a filter on `kind` that
/// LinkedIn's wording moved out from under still sees the event in `text`.
pub(crate) fn notification_kind(text: &str) -> &'static str {
    let t = text.to_lowercase();
    let has = |w: &[&str]| w.iter().any(|x| t.contains(x));
    if has(&["mentioned you", "tagged you", "mentioned your"]) {
        "mention"
    } else if has(&["commented on", "replied to", "replied on", "comment on your"]) {
        "comment"
    } else if has(&["reacted to", "likes your", "liked your", "loves your", "celebrates your", "found your", "supports your", "finds your"]) {
        "reaction"
    } else if has(&["viewed your profile", "profile view", "appeared in", "searches this week", "search appearances"]) {
        "profile_view"
    } else if has(&["reposted", "shared your"]) {
        "repost"
    } else if has(&["endorsed you"]) {
        "endorsement"
    } else if has(&["accepted your invitation"]) {
        "connection_accepted"
    } else if has(&["impressions", "your post is"]) {
        "post_stats"
    } else if has(&["posted", "shared a post", "new post"]) {
        "post"
    } else if has(&["birthday", "work anniversary", "new position", "started a new"]) {
        "milestone"
    } else if has(&["job", "hiring"]) {
        "job"
    } else {
        "other"
    }
}

fn hash24(parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(parts.join("\u{1f}").as_bytes()))[..24].to_string()
}

/// A notification is the same notification while its text and link are the
/// same. The time label is left out: "2h" becomes "3h" on the next read.
pub(crate) fn notification_key(row: &Value) -> String {
    hash24(&[row["text"].as_str().unwrap_or(""), row["url"].as_str().unwrap_or("")])
}

/// An invitation is keyed by who sent it and their note.
pub(crate) fn invitation_key(row: &Value) -> String {
    hash24(&[row["name"].as_str().unwrap_or(""), row["note"].as_str().unwrap_or("")])
}

pub(crate) fn notification_data(row: &Value) -> Value {
    let text = row["text"].as_str().unwrap_or("");
    let mut d = json!({
        "account": profile().unwrap_or_default(),
        "kind": notification_kind(text),
        "actor": row["actor"].as_str().unwrap_or(""),
        "text": text,
        "time_label": row["time"].as_str().unwrap_or(""),
        "key": notification_key(row),
    });
    if let Some(u) = row["url"].as_str().filter(|u| !u.is_empty()) {
        d["url"] = json!(u);
    }
    d
}

pub(crate) fn invitation_data(row: &Value) -> Value {
    json!({
        "account": profile().unwrap_or_default(),
        "name": row["name"].as_str().unwrap_or(""),
        "headline": row["headline"].as_str().unwrap_or(""),
        "note": row["note"].as_str().unwrap_or(""),
        "key": invitation_key(row),
    })
}

/// The three pages the job reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Feed {
    Messages,
    Notifications,
    Invitations,
}

impl Feed {
    const ALL: [Feed; 3] = [Feed::Messages, Feed::Notifications, Feed::Invitations];

    fn name(self) -> &'static str {
        match self {
            Feed::Messages => "messages",
            Feed::Notifications => "notifications",
            Feed::Invitations => "invitations",
        }
    }
    fn url(self) -> &'static str {
        match self {
            Feed::Messages => LIST_URL,
            Feed::Notifications => NOTIFICATIONS_URL,
            Feed::Invitations => INVITATIONS_URL,
        }
    }
    fn script(self) -> &'static str {
        match self {
            Feed::Messages => LIST_JS,
            Feed::Notifications => NOTIFICATIONS_JS,
            Feed::Invitations => INVITATIONS_JS,
        }
    }
    pub(crate) fn event_type(self) -> &'static str {
        match self {
            Feed::Messages => "linkedin.message_received",
            Feed::Notifications => "linkedin.notification",
            Feed::Invitations => "linkedin.invitation_received",
        }
    }
    /// The messages feed keeps its original file, so an upgrade does not
    /// re-seed a watch that has run since 2026-11-15.
    fn state_file(self) -> &'static str {
        match self {
            Feed::Messages => "linkedin-events.json",
            Feed::Notifications => "linkedin-events-notifications.json",
            Feed::Invitations => "linkedin-events-invitations.json",
        }
    }
    fn page_marker(self) -> &'static str {
        match self {
            Feed::Messages => "linkedin.com/messaging",
            Feed::Notifications => "linkedin.com/notifications",
            Feed::Invitations => "linkedin.com/mynetwork/invitation-manager",
        }
    }
    pub(crate) fn key(self, row: &Value) -> String {
        match self {
            Feed::Messages => row_key(row),
            Feed::Notifications => notification_key(row),
            Feed::Invitations => invitation_key(row),
        }
    }
    pub(crate) fn data(self, row: &Value) -> Value {
        match self {
            Feed::Messages => event_data(row),
            Feed::Notifications => notification_data(row),
            Feed::Invitations => invitation_data(row),
        }
    }
    /// The rows worth announcing, before the seen-set cut.
    fn candidates(self, rows: &[Value], seen: &[String]) -> Vec<Value> {
        match self {
            Feed::Messages => fresh(rows, seen).into_iter().cloned().collect(),
            _ => rows.iter().filter(|r| !seen.contains(&self.key(r))).cloned().collect(),
        }
    }
    /// Why a read of this feed cannot be used, if it cannot. An empty list is
    /// usable only when the page itself says there is nothing (no pending
    /// invitations is a normal state); otherwise it is a page that had not
    /// rendered, or selectors that no longer match.
    pub(crate) fn unusable(self, href: &str, rows: &[Value], says_empty: bool) -> Option<&'static str> {
        if self == Feed::Messages {
            return unusable(href, rows);
        }
        if href.contains("/login") || href.contains("/checkpoint") || href.contains("/authwall") || href.contains("/uas/") {
            return Some("signed out");
        }
        if !href.contains(self.page_marker()) {
            return Some("not the expected page");
        }
        if rows.is_empty() && !says_empty {
            return Some("empty list");
        }
        None
    }
    fn enabled(self) -> bool {
        match self {
            Feed::Notifications => crate::config::env_i64("AMUX_LINKEDIN_NOTIFICATIONS", 1) != 0,
            _ => true,
        }
    }
}

fn feed_state_path(home: &Path, feed: Feed) -> PathBuf {
    home.join(feed.state_file())
}

fn load_feed(home: &Path, feed: Feed) -> Watch {
    let v: Value = std::fs::read_to_string(feed_state_path(home, feed))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    Watch {
        seeded: v["seeded"].as_bool().unwrap_or(false),
        last_read: v["last_read"].as_i64().unwrap_or(0),
        seen: v["seen"].as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect()).unwrap_or_default(),
    }
}

fn save_feed(home: &Path, feed: Feed, w: &Watch) -> Result<(), String> {
    let path = feed_state_path(home, feed);
    let tmp = path.with_extension("json.tmp");
    let body = json!({"seeded": w.seeded, "last_read": w.last_read, "seen": w.seen});
    std::fs::write(&tmp, body.to_string()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// One read of a page: rows, plus whether the page says it is empty.
struct PageRead {
    href: String,
    rows: Vec<Value>,
    says_empty: bool,
}

/// Opens the feed's page, reads it, and always stops the route.
async fn read_page(state: &AppState, feed: Feed) -> Result<PageRead, String> {
    use crate::api::browser_routing::run_verb;
    let (code, started) =
        run_verb(state, ROUTE_SESSION, "start", json!({"profile": profile().unwrap_or_default(), "url": feed.url()})).await;
    let read = if code >= 300 || started["ok"].as_bool() == Some(false) {
        Err(format!("start answered {code}: {}", started["error"].as_str().unwrap_or("no error text")))
    } else {
        // The page renders after it loads: read until it has rows, says it is
        // empty, is not the page, or 20 s pass.
        let mut last = Err("the page was never read".to_string());
        for _ in 0..20 {
            let (code, v) = run_verb(state, ROUTE_SESSION, "action", json!({"action": "eval", "script": feed.script()})).await;
            last = match v.pointer("/data/result").and_then(Value::as_str).and_then(|s| serde_json::from_str::<Value>(s).ok()) {
                Some(page) => Ok(PageRead {
                    href: page["href"].as_str().unwrap_or("").to_string(),
                    rows: page["rows"].as_array().cloned().unwrap_or_default(),
                    says_empty: page["empty"].as_bool().unwrap_or(false),
                }),
                None => Err(format!("eval answered {code} with no rows: {}", v["error"].as_str().unwrap_or(""))),
            };
            if matches!(&last, Ok(p) if !p.rows.is_empty() || p.says_empty || feed.unusable(&p.href, &[json!({})], false).is_some()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        last
    };
    let (code, stopped) = run_verb(state, ROUTE_SESSION, "stop", json!({})).await;
    if code >= 300 {
        tracing::warn!(target: "amux::linkedin_events", feed = feed.name(), code, error = stopped["error"].as_str().unwrap_or(""),
            verdict = "linkedin_events_route_not_stopped", "the LinkedIn read's browser route did not stop; the reaper closes it when idle");
    }
    read
}

/// What one read did to a feed's watch: the events to emit. Pure, so seeding
/// and the seen cut are tested without a browser.
fn apply_read(feed: Feed, w: &mut Watch, rows: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    if !w.seeded {
        w.seen = rows.iter().map(|r| feed.key(r)).collect();
        w.seeded = true;
        return out;
    }
    for row in feed.candidates(rows, &w.seen) {
        out.push(feed.data(&row));
    }
    for row in rows {
        let k = feed.key(row);
        if !w.seen.contains(&k) {
            w.seen.push(k);
        }
    }
    let over = w.seen.len().saturating_sub(SEEN_CAP);
    w.seen.drain(..over);
    out
}

async fn tick_feed(state: &AppState, home: &Path, every: i64, feed: Feed) {
    let mut w = load_feed(home, feed);
    let now = chrono::Utc::now().timestamp();
    if now - w.last_read < every {
        return;
    }
    w.last_read = now;
    let page = match read_page(state, feed).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(target: "amux::linkedin_events", feed = feed.name(), error = %e, measured = false,
                verdict = "linkedin_events_read_failed", "a LinkedIn page could not be read; no events from it this time");
            persist_feed(home, feed, &w);
            return;
        }
    };
    if let Some(why) = feed.unusable(&page.href, &page.rows, page.says_empty) {
        let verdict = if why == "empty list" { "linkedin_events_empty_list" } else { "linkedin_events_signed_out" };
        tracing::warn!(target: "amux::linkedin_events", feed = feed.name(), href = %page.href, page = feed.url(), why,
            measured = false, n_considered = 0, verdict,
            "the LinkedIn read did not reach a filled list; nothing seeded or announced this time");
        persist_feed(home, feed, &w);
        return;
    }
    let was_seeded = w.seeded;
    let events = apply_read(feed, &mut w, &page.rows);
    if !was_seeded {
        tracing::info!(target: "amux::linkedin_events", feed = feed.name(), measured = true, n_considered = page.rows.len(),
            verdict = "linkedin_events_seeded", "watching this LinkedIn feed from now; what is already listed does not fire");
    } else {
        for data in &events {
            let key = data["key"].as_str().unwrap_or("").to_string();
            crate::api::session_verbs::emit_event_store(
                &state.store, "", feed.event_type(), Some(data.clone()), Some(if feed == Feed::Messages { format!("linkedin:{key}") } else { format!("linkedin:{}:{key}", feed.name()) }), "linkedin",
            )
            .await;
        }
        tracing::info!(target: "amux::linkedin_events", feed = feed.name(), event_type = feed.event_type(), emitted = events.len(),
            measured = true, n_considered = page.rows.len(), verdict = "linkedin_events_emitted",
            "LinkedIn page read; each new item is one event");
    }
    persist_feed(home, feed, &w);
}

fn persist_feed(home: &Path, feed: Feed, w: &Watch) {
    if let Err(e) = save_feed(home, feed, w) {
        tracing::warn!(target: "amux::linkedin_events", feed = feed.name(), error = %e, verdict = "linkedin_events_state_unsaved",
            "the LinkedIn watch state was not saved; the next read may come early or seed again");
    }
}

pub fn spawn(state: AppState) -> super::PeriodicTask {
    super::spawn_periodic(JOB, WAKE_SECS, move || {
        let state = state.clone();
        async move {
            let every = crate::config::env_i64(&super::per_job_disable_var(JOB), DEFAULT_SECS);
            if every <= 0 || std::env::var("AMUX_ISOLATED").is_ok_and(|v| v == "1") {
                return;
            }
            if profile().is_none() {
                static SAID: std::sync::Once = std::sync::Once::new();
                SAID.call_once(|| tracing::info!(target: "amux::linkedin_events", measured = true, n_considered = 0,
                    verdict = "linkedin_events_off_no_profile",
                    "LinkedIn events are off: set AMUX_LINKEDIN_PROFILE to the browser profile signed in to LinkedIn"));
                return;
            }
            let home = crate::config::amux_home();
            for feed in Feed::ALL {
                if feed.enabled() {
                    tick_feed(&state, &home, every, feed).await;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, snippet: &str, unread: bool) -> Value {
        json!({"name": name, "snippet": snippet, "time": "Nov 14", "unread": unread, "inmail": false, "sponsored": false})
    }

    #[test]
    fn an_unseen_message_from_someone_else_is_news_read_or_not() {
        let rows = vec![
            row("Raj Das", "Thanks, talk Monday", true),
            row("Ben Walsh", "Sounds good", false),
            row("Daria Arzy", "You: see you then", true),
            row("Tanin", "Quick question", true),
        ];
        let seen = vec![row_key(&rows[3])];
        let names: Vec<&str> = fresh(&rows, &seen).iter().map(|r| r["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["Raj Das", "Ben Walsh"], "Ben's message was read first and still fires");
    }

    #[test]
    fn a_new_message_in_the_same_conversation_is_a_new_key() {
        assert_ne!(row_key(&row("Raj Das", "one", true)), row_key(&row("Raj Das", "two", true)));
        assert_eq!(row_key(&row("Raj Das", "one", true)), row_key(&row("Raj Das", "one", false)));
    }

    #[test]
    fn a_list_that_has_not_rendered_is_unmeasured_not_an_empty_inbox() {
        let list = "https://www.linkedin.com/messaging/thread/new/";
        assert_eq!(unusable(list, &[]), Some("empty list"));
        assert_eq!(unusable(list, &[row("a", "b", false)]), None);
        assert_eq!(unusable("https://www.linkedin.com/login", &[row("a", "b", false)]), Some("signed out"));
    }

    #[test]
    fn a_sign_in_page_is_not_read_as_an_empty_inbox() {
        assert_eq!(not_the_list("https://www.linkedin.com/login?session_redirect=x"), Some("signed out"));
        assert_eq!(not_the_list("https://www.linkedin.com/checkpoint/challenge/x"), Some("signed out"));
        assert_eq!(not_the_list("https://www.linkedin.com/feed/"), Some("not the messaging page"));
        assert_eq!(not_the_list("https://www.linkedin.com/messaging/thread/new/"), None);
    }

    #[test]
    fn the_catalog_declares_exactly_the_fields_the_event_carries() {
        let d = event_data(&row("a", "b", true));
        let mut carried: Vec<&str> = d.as_object().unwrap().keys().map(String::as_str).collect();
        let mut declared: Vec<&str> = crate::api::event_subs::DECLARED_FIELDS
            .iter()
            .find(|(t, _)| *t == "linkedin.message_received")
            .map(|(_, f)| f.to_vec())
            .unwrap();
        carried.sort();
        declared.sort();
        assert_eq!(carried, declared, "a filter on a field the event lacks never matches");
    }

    #[test]
    fn the_list_page_opens_no_conversation() {
        // /messaging/ opens the newest thread, which marks it read.
        assert!(LIST_URL.ends_with("/messaging/thread/new/"));
        assert!(!LIST_JS.contains(".click(") && !LIST_JS.contains("dispatchEvent"), "the read never clicks");
    }

    // ---- notifications and invitations (fixtures shaped like the scripts' output) ----

    fn notif(actor: &str, text: &str, url: &str) -> Value {
        json!({"actor": actor, "text": text, "time": "2h", "url": url})
    }

    #[test]
    fn a_notification_is_classified_from_its_text() {
        for (text, kind) in [
            ("Raj Das commented on your post: Great point on retrieval", "comment"),
            ("Ben Walsh and 12 others reacted to your post", "reaction"),
            ("Daria Arzy mentioned you in a comment", "mention"),
            ("5 people viewed your profile", "profile_view"),
            ("You appeared in 41 searches this week", "profile_view"),
            ("Tanin reposted your post", "repost"),
            ("Sam endorsed you for Python", "endorsement"),
            ("Wish Alex a happy birthday", "milestone"),
            ("Something LinkedIn has not said before", "other"),
        ] {
            assert_eq!(notification_kind(text), kind, "{text}");
        }
    }

    #[test]
    fn a_notification_event_carries_the_declared_fields_and_a_url_only_when_linked() {
        let linked = notification_data(&notif("Raj Das", "Raj Das commented on your post", "https://www.linkedin.com/feed/update/urn:li:activity:1/"));
        assert_eq!(linked["kind"], "comment");
        assert_eq!(linked["actor"], "Raj Das");
        assert_eq!(linked["url"], "https://www.linkedin.com/feed/update/urn:li:activity:1/");
        let bare = notification_data(&notif("", "5 people viewed your profile", ""));
        assert!(bare.get("url").is_none(), "no url when the card links none: {bare}");
        let declared: Vec<&str> = crate::api::event_subs::DECLARED_FIELDS
            .iter()
            .find(|(t, _)| *t == "linkedin.notification")
            .map(|(_, f)| f.to_vec())
            .unwrap();
        for k in linked.as_object().unwrap().keys() {
            assert!(declared.contains(&k.as_str()), "{k} is carried but not declared");
        }
    }

    #[test]
    fn a_notification_keeps_its_key_as_its_time_label_ages() {
        let mut a = notif("Raj", "Raj commented on your post", "");
        let k1 = notification_key(&a);
        a["time"] = json!("3h");
        assert_eq!(k1, notification_key(&a));
        assert_ne!(k1, notification_key(&notif("Raj", "Raj reacted to your post", "")));
    }

    #[test]
    fn an_invitation_event_carries_exactly_the_declared_fields() {
        let d = invitation_data(&json!({"name": "Jane Doe", "headline": "CTO at Acme", "note": "Loved your talk"}));
        let mut carried: Vec<&str> = d.as_object().unwrap().keys().map(String::as_str).collect();
        let mut declared: Vec<&str> = crate::api::event_subs::DECLARED_FIELDS
            .iter()
            .find(|(t, _)| *t == "linkedin.invitation_received")
            .map(|(_, f)| f.to_vec())
            .unwrap();
        carried.sort();
        declared.sort();
        assert_eq!(carried, declared);
        assert_eq!(d["name"], "Jane Doe");
        assert_eq!(d["note"], "Loved your talk");
    }

    #[test]
    fn each_feed_seeds_on_its_first_read_then_announces_only_new_items() {
        for (feed, first, second) in [
            (
                Feed::Notifications,
                vec![notif("A", "A commented on your post", "")],
                vec![notif("A", "A commented on your post", ""), notif("B", "B mentioned you in a comment", "")],
            ),
            (
                Feed::Invitations,
                vec![json!({"name": "Jane", "headline": "x", "note": ""})],
                vec![json!({"name": "Jane", "headline": "x", "note": ""}), json!({"name": "Omar", "headline": "y", "note": "hi"})],
            ),
        ] {
            let mut w = Watch::default();
            assert!(apply_read(feed, &mut w, &first).is_empty(), "{feed:?}: the first read is history");
            assert!(w.seeded);
            let out = apply_read(feed, &mut w, &second);
            assert_eq!(out.len(), 1, "{feed:?}: only the new item: {out:?}");
            assert!(apply_read(feed, &mut w, &second).is_empty(), "{feed:?}: a repeat read is quiet");
        }
    }

    #[test]
    fn an_empty_feed_is_usable_only_when_the_page_says_so() {
        let inv = "https://www.linkedin.com/mynetwork/invitation-manager/received/";
        assert_eq!(Feed::Invitations.unusable(inv, &[], false), Some("empty list"));
        assert_eq!(Feed::Invitations.unusable(inv, &[], true), None, "no pending invitations is a real state");
        assert_eq!(Feed::Notifications.unusable("https://www.linkedin.com/feed/", &[notif("a", "b", "")], false), Some("not the expected page"));
        assert_eq!(Feed::Notifications.unusable("https://www.linkedin.com/login", &[], false), Some("signed out"));
        // Messages keep their stricter rule: an empty list is never seeded on.
        assert_eq!(Feed::Messages.unusable("https://www.linkedin.com/messaging/thread/new/", &[], true), Some("empty list"));
    }

    #[test]
    fn the_new_pages_are_read_without_clicking_or_typing() {
        for js in [NOTIFICATIONS_JS, INVITATIONS_JS] {
            assert!(!js.contains(".click(") && !js.contains("dispatchEvent") && !js.contains(".value ="), "the read never acts");
        }
        for feed in Feed::ALL {
            assert!(crate::api::event_subs::meaning(feed.event_type()).is_some(), "{} is in the catalog", feed.event_type());
        }
    }
}
