//! The CRM collects by itself (owner, 2026-12-25: "how do we become the central
//! hub to support every user ... (apps + posthog, emails, customers, etc) and it
//! should be automatically collecting, enriching"; "we have their email so we can
//! auto crm"). Whoever runs amux connects a mailbox and gets a CRM of the people
//! they know, with nobody typed in.
//!
//! SOURCES, each with its own switch (GET /api/crm/hub):
//!   mail        connected work mailboxes. A person is someone we wrote to who
//!               also wrote to us; a newsletter, a robot or a cold send that nobody
//!               answered makes nobody. The first pass reads back 180 days.
//!   calendar    the other people on our meetings, past and coming.
//!   bookings    whoever books a time (api/bookings). A booking also stops their sequences.
//!   signatures  whoever signs a document (api/signatures).
//!   apps        people who signed in to our sites and apps (api/analytics).
//!   posthog     the same from PostHog, when POSTHOG_PERSONAL_API_KEY is set.
//!   websites    a company's own home page: what it says it does, its LinkedIn, where it is.
//! Any other product sends people to POST /api/crm/hub/seen {source, people: [...]}.
//!
//! ONE DOOR. Every source goes through [`see`], which holds the rules:
//!   - one person per address, and the company of the address's domain;
//!   - an address of ours, a robot's, or a shared one (support@) is nobody;
//!   - it fills what is empty and never changes what somebody wrote;
//!   - a person who was deleted is not made again;
//!   - where they were seen is kept per source (`crm_identities`).
//!
//! PRIVATE MAIL STAYS OUT. A free-mail mailbox (gmail.com) is not read, and a
//! correspondent or guest with a free-mail address is not added from mail or
//! calendar, until the owner turns that on for the source (`personal: true`).
//!
//! NOT TWICE. Live mail is captured by crm_agent::capture_events, which stops a
//! sequence when someone replies and takes a message already on the timeline as
//! handled. So this module never writes a recent message, or one from a person in
//! a sequence, onto the timeline of somebody already in the CRM.
//!
//! ANYONE CAN SEND ANALYTICS (the project key is in every page), so a sign-in there
//! only ever adds a person, at most AMUX_CRM_HUB_DAILY_NEW (500) a day per source.
//!
//! Routes (under /api/crm):
//!   GET   /hub                 each source: on, last run, people, what it is doing, its error
//!   PATCH /hub/{source}        {on?, personal?}   owner only
//!   POST  /hub/{source}/run    read it on the next pass
//!   POST  /hub/seen            {source, people: [{email, name?, company?, id?, at?, props?}]}
//!
//! Runs in the crm-watch job after its capture, every AMUX_CRM_HUB_SECS (300; 0 stops it).
//! Verdicts: crm_hub_read, crm_hub_failed, crm_hub_daily_limit, crm_company_enriched, crm_company_unreadable.

use crate::backend::adapter::lazy_re;
use super::crm_accounts::{ev, now_secs};
use super::{internal, AppState};
use crate::db::board_store::next_issue_id;
use crate::db::WriteOutcome;
use crate::integrations::email::GmailClient;
use amux_core::revision::MutationKind;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/hub", get(hub_route))
        .route("/hub/seen", post(seen_route))
        .route("/hub/{source}", patch(switch_route))
        .route("/hub/{source}/run", post(run_route))
}

/// (id, name, seconds between reads, what it does)
const SOURCES: &[(&str, &str, i64, &str)] = &[
    ("mail", "Email", 0, "People you write to who write back, from your connected work mailboxes, with your history."),
    ("calendar", "Calendar", 3600, "The other people on your meetings."),
    ("bookings", "Scheduling", 0, "Whoever books a time with you. A booking also stops their sequences."),
    ("signatures", "Signatures", 0, "Whoever signs a document you sent."),
    ("apps", "Your sites and apps", 0, "People who signed in, from Analytics."),
    ("posthog", "PostHog", 3600, "People PostHog knows by email, and how much they use the product."),
    ("websites", "Company websites", 0, "Fills in a company from its own home page."),
];
const DAY: i64 = 86_400;
const BACK_DAYS: i64 = 180;
const MAIL_PAGE: usize = 250;

fn state_get(conn: &Connection, source: &str) -> Value {
    conn.query_row("SELECT value FROM crm_capture_state WHERE key=?1", [format!("hub:{source}")], |r| r.get::<_, String>(0)).ok()
        .and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_else(|| json!({}))
}

/// Set some keys of a source's state, leaving the rest: the owner may flip its
/// switch while a read is going on.
fn state_merge(conn: &Connection, source: &str, part: &Value) -> rusqlite::Result<()> {
    let mut v = state_get(conn, source);
    for (k, x) in part.as_object().into_iter().flatten() {
        v[k] = x.clone();
    }
    conn.execute("INSERT INTO crm_capture_state (key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [format!("hub:{source}"), v.to_string()])?;
    Ok(())
}

// ---- the one door ----------------------------------------------------------------

/// Somebody a source saw.
#[derive(Debug, Clone, Default)]
pub(crate) struct Seen {
    pub email: String,
    pub name: String,
    pub company: String,
    pub source: String,
    pub key: String,
    pub first: i64,
    pub last: i64,
    pub props: Map<String, Value>,
}

/// Our own addresses and domains: mail among ourselves makes nobody.
#[derive(Debug, Clone, Default)]
pub(crate) struct Ours {
    addresses: HashSet<String>,
    domains: HashSet<String>,
}

fn domain_of(a: &str) -> String {
    a.rsplit_once('@').map(|(_, d)| d.to_lowercase()).unwrap_or_default()
}

fn ours(conn: &Connection) -> rusqlite::Result<Ours> {
    let mut o = Ours::default();
    let mut all = crate::integrations::email::connected_accounts_in(&crate::config::amux_home());
    all.extend(conn.prepare("SELECT address FROM crm_mailboxes")?.query_map([], |r| r.get::<_, String>(0))?.filter_map(Result::ok));
    for a in all {
        let a = a.to_lowercase();
        let d = domain_of(&a);
        if !d.is_empty() && !super::crm_signups::is_free_mail(&d) {
            o.domains.insert(d);
        }
        o.addresses.insert(a);
    }
    Ok(o)
}

impl Ours {
    fn has(&self, a: &str) -> bool {
        // test.acme.io is acme.io's: a test account there is nobody new.
        let d = domain_of(a);
        self.addresses.contains(a) || self.domains.iter().any(|o| d.strip_suffix(o.as_str()).is_some_and(|rest| rest.is_empty() || rest.ends_with('.')))
    }
}

/// An inbox several people read: its company is worth having, it is no person.
fn shared(addr: &str) -> bool {
    let local = addr.split('@').next().unwrap_or("").split('+').next().unwrap_or("");
    ["support", "help", "helpdesk", "info", "sales", "billing", "accounts", "accounting", "admin", "team", "hello", "contact", "office", "security", "privacy", "legal",
        "careers", "jobs", "hr", "marketing", "press", "newsletter", "news", "updates", "feedback", "orders", "invoices", "receipts", "service", "customerservice", "success"].contains(&local)
}

/// "ada.li@acme.io" as "Ada Li" when nothing better is known.
fn name_from(addr: &str) -> String {
    let local = addr.split('@').next().unwrap_or("").split('+').next().unwrap_or("");
    let words: Vec<String> = local.split(['.', '_', '-']).filter(|w| !w.is_empty()).map(|w| {
        let mut c = w.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
    }).collect();
    if words.is_empty() { addr.to_string() } else { words.join(" ") }
}

/// A display name worth keeping: not an address, not "Acme via Docs".
fn real_name(n: &str) -> String {
    let n = n.trim().trim_matches(['"', '\'']).trim();
    if n.contains('@') || n.contains("=?") || n.to_lowercase().contains(" via ") || n.chars().count() > 80 { return String::new(); }
    match n.split_once(',') {
        // "Li, Ada" is Ada Li; "Ada Li, PhD" is not.
        Some((last, first)) if !last.trim().contains(' ') && !first.trim().is_empty() && !first.trim().contains(' ') => format!("{} {}", first.trim(), last.trim()),
        _ => n.to_string(),
    }
}

/// The company a work address belongs to, made when it is new.
fn company_of(conn: &Connection, addr: &str, name: &str, source: &str, now: i64) -> rusqlite::Result<(String, String)> {
    let d = domain_of(addr);
    if d.is_empty() || !d.contains('.') || super::crm_signups::is_free_mail(&d) {
        return Ok(Default::default());
    }
    // mail.acme.io is acme.io, when that one is known.
    for k in d.match_indices('.').map(|(i, _)| i + 1).chain([0]).collect::<std::collections::BTreeSet<_>>() {
        if d[k..].contains('.') {
            if let Ok(a) = conn.query_row("SELECT id, name FROM crm_accounts WHERE lower(domain)=?1 AND deleted IS NULL", [&d[k..]], |r| Ok((r.get(0)?, r.get(1)?))) {
                return Ok(a);
            }
        }
    }
    if conn.query_row("SELECT 1 FROM crm_accounts WHERE lower(domain)=?1 AND deleted IS NOT NULL", [&d], |_| Ok(())).is_ok() {
        return Ok(Default::default());
    }
    let id = next_issue_id(conn, "ACCT")?;
    let name = if name.is_empty() { d.clone() } else { name.to_string() };
    conn.execute("INSERT INTO crm_accounts (id,name,domain,website,source,created,updated) VALUES (?1,?2,?3,?4,?5,?6,?6)",
        rusqlite::params![&id, &name, &d, format!("https://{d}"), source, now])?;
    Ok((id, name))
}

fn new_today(conn: &Connection, source: &str, now: i64) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM crm_contacts WHERE source=?1 AND created>?2", rusqlite::params![format!("hub:{source}"), now - DAY], |r| r.get(0)).unwrap_or(0)
}

/// Put somebody a source saw into the CRM. Returns their id and whether they
/// are new, or None when they are nobody (see the module's rules).
pub(crate) fn see(conn: &Connection, s: &Seen, ours: &Ours, now: i64) -> rusqlite::Result<Option<(String, bool)>> {
    let email = s.email.trim().to_lowercase();
    if email.len() > 254 || email.matches('@').count() != 1 || !super::crm_close::safe_address(&email) || !domain_of(&email).contains('.') || ours.has(&email) || super::crm_agent::automated_sender(&email) {
        return Ok(None);
    }
    let kind = s.source.split(':').next().unwrap_or("").to_string();
    let source = format!("hub:{kind}");
    let company: String = s.company.trim().chars().take(120).collect();
    if shared(&email) {
        company_of(conn, &email, &company, &source, now)?;
        return Ok(None);
    }
    let name = real_name(&s.name);
    let found: Option<(String, String, String, Option<i64>)> = conn
        .query_row("SELECT id, name, account_id, deleted FROM crm_contacts WHERE lower(email)=?1 ORDER BY deleted IS NOT NULL LIMIT 1", [&email], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .ok();
    let (id, made) = match found {
        Some((_, _, _, Some(_))) => return Ok(None),
        Some((id, old, acct, None)) => {
            // Only what is empty, or was a stand-in for a name we did not have.
            let stand_in = old.trim().is_empty() || old.contains('@') || old.eq_ignore_ascii_case(email.split('@').next().unwrap_or("")) || old == name_from(&email);
            if stand_in && !name.is_empty() && name != old {
                conn.execute("UPDATE crm_contacts SET name=?2, updated=?3 WHERE id=?1", rusqlite::params![&id, &name, now])?;
            }
            if acct.is_empty() {
                let (a, n) = company_of(conn, &email, &company, &source, now)?;
                if !a.is_empty() {
                    conn.execute("UPDATE crm_contacts SET account_id=?2, company=CASE WHEN company='' THEN ?3 ELSE company END, updated=?4 WHERE id=?1", rusqlite::params![&id, &a, &n, now])?;
                }
            }
            (id, false)
        }
        None => {
            if new_today(conn, &kind, now) >= crate::config::env_i64("AMUX_CRM_HUB_DAILY_NEW", 500) {
                tracing::warn!(target: "amux::crm", source = %kind, measured = true, n_considered = 1, verdict = "crm_hub_daily_limit", "a source reached its limit of new people for a day; the rest wait");
                return Ok(None);
            }
            let (a, n) = company_of(conn, &email, &company, &source, now)?;
            let id = next_issue_id(conn, "PPL")?;
            conn.execute("INSERT INTO crm_contacts (id,name,company,email,created,updated,account_id,source,external) VALUES (?1,?2,?3,?4,?5,?5,?6,?7,'{}')",
                rusqlite::params![&id, if name.is_empty() { name_from(&email) } else { name }, if n.is_empty() { company } else { n }, &email, now, &a, &source])?;
            (id, true)
        }
    };
    let (first, last) = (if s.first > 0 { s.first } else { now }, if s.last > 0 { s.last } else { now });
    let key = if s.key.is_empty() { email.as_str() } else { s.key.as_str() };
    let old: Option<String> = conn.query_row("SELECT props FROM crm_identities WHERE contact_id=?1 AND source=?2 AND key=?3", [id.as_str(), s.source.as_str(), key], |r| r.get(0)).ok();
    let mut props: Map<String, Value> = old.and_then(|p| serde_json::from_str(&p).ok()).unwrap_or_default();
    // Plain values only, and not many: some of this comes from the open web.
    for (k, v) in s.props.iter().filter(|(k, v)| k.len() <= 60 && !v.is_object() && !v.is_array() && !v.is_null()).take(30) {
        props.insert(k.clone(), match v { Value::String(t) => json!(t.chars().take(300).collect::<String>()), x => x.clone() });
    }
    conn.execute(
        "INSERT INTO crm_identities (contact_id,source,key,first_seen,last_seen,props) VALUES (?1,?2,?3,?4,?5,?6) \
         ON CONFLICT(contact_id,source,key) DO UPDATE SET first_seen=MIN(first_seen,excluded.first_seen), last_seen=MAX(last_seen,excluded.last_seen), props=excluded.props",
        rusqlite::params![&id, &s.source, key, first, last, Value::Object(props).to_string()],
    )?;
    Ok(Some((id, made)))
}

/// Where a person has been seen, newest first.
pub(crate) fn identities(conn: &Connection, id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut rows = super::calendar::query_rows_json(conn, "SELECT source, key, first_seen, last_seen, props FROM crm_identities WHERE contact_id=?1 ORDER BY last_seen DESC", &[&id as &dyn rusqlite::ToSql])?;
    for r in rows.iter_mut() {
        let p: Value = serde_json::from_str(r["props"].as_str().unwrap_or("{}")).unwrap_or_else(|_| json!({}));
        r["props"] = p;
    }
    Ok(rows)
}

fn day(t: i64) -> String {
    chrono::DateTime::from_timestamp(t, 0).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()).unwrap_or_default()
}

/// One line on a person's timeline, dated when it happened.
#[allow(clippy::too_many_arguments)]
fn line(conn: &Connection, contact: &str, kind: &str, dir: &str, at: i64, date: &str, subject: &str, note: &str, key: &str) -> rusqlite::Result<usize> {
    conn.execute("INSERT OR IGNORE INTO crm_interactions (id,contact_id,date,type,notes,created,updated,direction,subject,message_id) VALUES (?1,?2,?3,?4,?5,?6,?6,?7,?8,?9)",
        rusqlite::params![ulid::Ulid::new().to_string(), contact, date, kind, note, at, dir, subject, key])
}

// ---- sources already on this machine -------------------------------------------------

/// What one read did.
#[derive(Debug, Default, Clone)]
struct Did {
    seen: usize,
    made: usize,
    state: Value,
}

fn bookings(conn: &Connection, st: &Value, ours: &Ours, now: i64) -> rusqlite::Result<Did> {
    let from = st["cursor"].as_i64().unwrap_or(0);
    let rows: Vec<(i64, String)> = conn.prepare("SELECT updated_at, body FROM bk_bookings WHERE updated_at>=?1 ORDER BY updated_at LIMIT 500")?
        .query_map([from], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut d = Did { state: json!({}), ..Did::default() };
    for (at, body) in rows {
        let b: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let s = |k: &str| b[k].as_str().unwrap_or("").to_string();
        d.state["cursor"] = json!(at);
        let (made_at, starts) = (b["made"].as_i64().filter(|t| *t > 0).unwrap_or(at), b["starts"].as_i64().unwrap_or(0));
        let key = format!("booking:{}", s("id"));
        d.seen += 1;
        let who = see(conn, &Seen { email: s("email"), name: s("name"), source: "bookings".into(), first: made_at, last: made_at, props: Map::from_iter([("last_booked".to_string(), json!(s("type_name")))]), ..Seen::default() }, ours, now)?;
        let Some((id, made)) = who else { continue };
        d.made += made as usize;
        // Moved or called off: the timeline says what stands.
        conn.execute("DELETE FROM crm_interactions WHERE contact_id=?1 AND message_id=?2", [&id, &key])?;
        if s("status") == "confirmed" && starts > 0 {
            line(conn, &id, "booking", "in", made_at, &day(starts), &format!("Booked {}", s("type_name")), "", &key)?;
            if now - made_at < 2 * DAY {
                super::crm_outbound::on_booking(conn, &id)?;
            }
        }
    }
    Ok(d)
}

fn signatures(conn: &Connection, st: &Value, ours: &Ours, now: i64) -> rusqlite::Result<Did> {
    let from = st["cursor"].as_i64().unwrap_or(0);
    let rows: Vec<(String, i64, String)> = conn.prepare("SELECT id, updated_at, body FROM sig_docs WHERE updated_at>=?1 AND status<>'draft' ORDER BY updated_at LIMIT 200")?
        .query_map([from], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut d = Did { state: json!({}), ..Did::default() };
    for (doc, at, body) in rows {
        d.state["cursor"] = json!(at);
        let b: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let title = b["title"].as_str().unwrap_or("a document").to_string();
        for s in b["signers"].as_array().into_iter().flatten() {
            // Signed means they proved the address is theirs.
            let Some(signed) = s["signed_at"].as_i64().filter(|_| s["state"] == "signed") else { continue };
            d.seen += 1;
            let g = |k: &str| s[k].as_str().unwrap_or("").to_string();
            if let Some((id, made)) = see(conn, &Seen { email: g("email"), name: g("name"), source: "signatures".into(), first: signed, last: signed, props: Map::from_iter([("last_signed".to_string(), json!(title))]), ..Seen::default() }, ours, now)? {
                d.made += made as usize;
                line(conn, &id, "event", "in", signed, &day(signed), &format!("Signed {title}"), "", &format!("signed:{doc}:{}", g("id")))?;
            }
        }
    }
    Ok(d)
}

const NAME_KEYS: &[&str] = &["name", "$name", "full_name", "fullName", "display_name"];

fn person_of(props: &Value) -> (String, String, String) {
    let g = |ks: &[&str]| ks.iter().find_map(|k| props[*k].as_str().map(str::trim).filter(|v| !v.is_empty())).unwrap_or("").to_string();
    let name = g(NAME_KEYS);
    let name = if name.is_empty() { format!("{} {}", g(&["first_name", "firstName", "$first_name"]), g(&["last_name", "lastName", "$last_name"])).trim().to_string() } else { name };
    (g(&["email", "$email"]), name, g(&["company", "company_name", "organization", "org"]))
}

/// People who signed in to our sites and apps, from analytics' own file.
/// Reads those active since last time, oldest first.
fn app_people(db: &super::analytics::Db, from: i64) -> rusqlite::Result<(Vec<Seen>, i64)> {
    let c = db.read()?;
    let rows: Vec<(String, String, i64, i64, String, String)> = c.prepare("SELECT p.project, p.id, p.first, p.last, p.props, COALESCE((SELECT body FROM projects j WHERE j.id=p.project),'{}') FROM people p WHERE p.last>?1 ORDER BY p.last LIMIT 1000")?
        .query_map([from], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut upto = from;
    let mut out = Vec::new();
    for (project, id, first, last, props, body) in rows {
        // A clock ahead of ours would skip everyone after it.
        upto = upto.max(last.min(chrono::Utc::now().timestamp_millis()));
        let p: Value = serde_json::from_str(&props).unwrap_or(Value::Null);
        let (mut email, name, company) = person_of(&p);
        if email.is_empty() && id.contains('@') {
            email = id.clone();
        }
        if email.is_empty() {
            continue;
        }
        let app = serde_json::from_str::<Value>(&body).ok().and_then(|b| b["name"].as_str().map(str::to_string)).filter(|n| !n.is_empty()).unwrap_or(project.clone());
        let events: i64 = c.query_row("SELECT COUNT(*) FROM events WHERE project=?1 AND person=?2", [&project, &id], |r| r.get(0)).unwrap_or(0);
        let mut keep = Map::from_iter([("events".to_string(), json!(events))]);
        for k in ["plan", "role", "$initial_referring_domain", "$initial_utm_source"] {
            if let Some(v) = p.get(k).filter(|v| !v.is_null()) {
                keep.insert(k.trim_start_matches('$').to_string(), v.clone());
            }
        }
        out.push(Seen { email, name, company, source: format!("apps:{app}"), key: id, first: first / 1000, last: last / 1000, props: keep });
    }
    Ok((out, upto))
}

/// One line a visit. It carries no direction: a page opened is not a reply, and must not
/// stop a sequence or count as one.
fn link_visits(conn: &Connection, came: &[(String, String, i64, String)]) -> rusqlite::Result<()> {
    for (contact, visit, at, page) in came {
        if conn.query_row("SELECT 1 FROM crm_contacts WHERE id=?1 AND deleted IS NULL", [contact], |_| Ok(())).is_ok() {
            line(conn, contact, "visit", "", at / 1000, &day(at / 1000), &format!("Opened {page} from a link sent to them"), "", &format!("visit:{visit}"))?;
        }
    }
    Ok(())
}

// ---- PostHog --------------------------------------------------------------------------

/// PostHog's app host for its ingestion host.
fn posthog_api(host: &str) -> String {
    host.trim().trim_end_matches('/').replace(".i.posthog.com", ".posthog.com")
}

const POSTHOG_SQL: &str = "SELECT person.properties.email AS email, any(person.properties.name) AS name, min(timestamp), max(timestamp), \
    countIf(timestamp > now() - INTERVAL 30 DAY), any(person.properties.company) FROM events \
    WHERE timestamp > now() - INTERVAL 90 DAY AND person.properties.email IS NOT NULL AND person.properties.email != '' \
    GROUP BY email ORDER BY max(timestamp) DESC LIMIT 2000";

fn posthog_rows(v: &Value) -> Vec<Seen> {
    let t = |x: &Value| x.as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|d| d.timestamp()).unwrap_or(0);
    v["results"].as_array().into_iter().flatten().filter_map(|r| {
        let g = |i: usize| r[i].as_str().unwrap_or("").to_string();
        (!g(0).is_empty()).then(|| Seen { email: g(0), name: g(1), company: g(5), source: "posthog".into(), first: t(&r[2]), last: t(&r[3]),
            props: Map::from_iter([("events_30d".to_string(), r[4].clone())]), ..Seen::default() })
    }).collect()
}

async fn posthog() -> anyhow::Result<Vec<Seen>> {
    let key = std::env::var("POSTHOG_PERSONAL_API_KEY").unwrap_or_default();
    let host = posthog_api(&std::env::var("POSTHOG_HOST").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "https://us.i.posthog.com".into()));
    let project = crate::config::env_string("AMUX_CRM_POSTHOG_PROJECT", "@current");
    let r = reqwest::Client::builder().timeout(std::time::Duration::from_secs(60)).build()?
        .post(format!("{host}/api/projects/{project}/query/")).bearer_auth(key.trim())
        .json(&json!({ "query": { "kind": "HogQLQuery", "query": POSTHOG_SQL } })).send().await?;
    let status = r.status();
    let v: Value = r.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        anyhow::bail!("PostHog answered {status}: {}", v["detail"].as_str().unwrap_or("").chars().take(160).collect::<String>());
    }
    Ok(posthog_rows(&v))
}

// ---- calendar ----------------------------------------------------------------------------

/// The people on our meetings. `complete` when every account was read, so a
/// meeting that is gone can be taken off the timeline.
fn meetings(conn: &Connection, events: &[Value], ours: &Ours, personal: bool, complete: bool, horizon: i64, now: i64) -> rusqlite::Result<Did> {
    let mut d = Did { state: json!({}), ..Did::default() };
    let mut there: HashSet<(String, String)> = HashSet::new();
    let today = day(now);
    for e in events {
        let s = |k: &str| e[k].as_str().unwrap_or("").to_string();
        if s("status") == "cancelled" || s("self_response") == "declined" || e["all_day"] == json!(true) {
            continue;
        }
        let guests: Vec<Value> = match &e["attendees"] { Value::String(t) => serde_json::from_str(t).unwrap_or_default(), Value::Array(a) => a.clone(), _ => vec![] };
        // A webinar's guest list is an audience, not people we know.
        if guests.len() < 2 || guests.len() > 15 {
            continue;
        }
        let Some(at) = chrono::DateTime::parse_from_rfc3339(&s("start_time")).ok().map(|t| t.timestamp()) else { continue };
        for g in &guests {
            let email = g["email"].as_str().unwrap_or("").to_lowercase();
            if g["self"] == json!(true) || g["resource"] == json!(true) || g["responseStatus"] == "declined" {
                continue;
            }
            let known = conn.query_row("SELECT 1 FROM crm_contacts WHERE lower(email)=?1 AND deleted IS NULL", [&email], |_| Ok(())).is_ok();
            if !known && !personal && super::crm_signups::is_free_mail(&domain_of(&email)) {
                continue;
            }
            d.seen += 1;
            let Some((id, made)) = see(conn, &Seen { email, name: g["displayName"].as_str().unwrap_or("").to_string(), source: "calendar".into(), first: at.min(now), last: at.min(now), ..Seen::default() }, ours, now)? else { continue };
            d.made += made as usize;
            let key = format!("cal:{}", s("event_id"));
            let date = day(at);
            // The same event moves; another record of the same meeting is one meeting.
            conn.execute("DELETE FROM crm_interactions WHERE contact_id=?1 AND message_id=?2 AND date<>?3", [&id, &key, &date])?;
            if conn.query_row("SELECT 1 FROM crm_interactions WHERE contact_id=?1 AND date=?2 AND type IN ('meeting','booking')", [&id, &date], |_| Ok(())).is_err() {
                line(conn, &id, "meeting", "", at.min(now), &date, &s("title"), "", &key)?;
            }
            there.insert((id, key));
        }
    }
    if complete {
        let coming: Vec<(String, String, String)> = conn.prepare("SELECT id, contact_id, message_id FROM crm_interactions WHERE message_id LIKE 'cal:%' AND date>?1 AND date<?2")?
            .query_map([&today, &day(horizon)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
        for (row, c, k) in coming {
            if !there.contains(&(c, k)) {
                conn.execute("DELETE FROM crm_interactions WHERE id=?1", [&row])?;
            }
        }
    }
    Ok(d)
}

// ---- mail ----------------------------------------------------------------------------------

/// `Ada Li <ada@acme.io>, bo@x.io` as (name, address) pairs.
fn named(hdr: &str) -> Vec<(String, String)> {
    let (mut out, mut cur, mut quoted, mut angle) = (Vec::new(), String::new(), false, false);
    let mut take = |t: &str| {
        let t = t.trim();
        let (n, a) = match (t.rfind('<'), t.rfind('>')) { (Some(i), Some(j)) if j > i => (t[..i].trim(), &t[i + 1..j]), _ => ("", t) };
        if a.contains('@') {
            out.push((real_name(n), a.trim().to_lowercase()));
        }
    };
    for c in hdr.chars() {
        match c {
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            ',' if !quoted && !angle => { take(&cur); cur.clear(); continue; }
            _ => {}
        }
        cur.push(c);
    }
    take(&cur);
    out
}

struct Mail { ours: bool, at: i64, subject: String, snippet: String, id: String, people: Vec<(String, String)>, bulk: bool }

fn mail_of(m: &Value, us: &Ours) -> Option<Mail> {
    let s = |k: &str| m[k].as_str().unwrap_or("").to_string();
    let from = named(&s("from")).into_iter().next()?;
    let ours = us.addresses.contains(&from.1) || m["labels"].as_array().is_some_and(|l| l.iter().any(|x| x == "SENT"));
    let people = if ours { named(&s("to")).into_iter().chain(named(&s("cc"))).collect() } else { vec![from] };
    Some(Mail { ours, at: m["internal_date"].as_i64().unwrap_or(0) / 1000, subject: super::crm_agent::unescape_html(&s("subject")), snippet: super::crm_agent::unescape_html(&s("body")),
        id: s("message_id"), people, bulk: m["bulk"] == json!(true) })
}

/// Note who wrote to whom. Nobody is made here.
fn correspond(conn: &Connection, account: &str, mails: &[Mail], us: &Ours, personal: bool) -> rusqlite::Result<usize> {
    let mut n = 0;
    for m in mails {
        // A blast to many is not knowing each of them.
        if m.at <= 0 || !m.ours && m.bulk || m.people.len() > 10 {
            continue;
        }
        for (name, a) in &m.people {
            if us.has(a) || super::crm_agent::automated_sender(a) || !super::crm_close::safe_address(a) || a.len() > 254 {
                continue;
            }
            let known = conn.query_row("SELECT 1 FROM crm_contacts WHERE lower(email)=?1 AND deleted IS NULL", [a], |_| Ok(())).is_ok();
            if !personal && !known && super::crm_signups::is_free_mail(&domain_of(a)) {
                continue;
            }
            let (wrote, heard) = if m.ours { (Some(m.at), None) } else { (None, Some(m.at)) };
            // The name they give themselves wins over the one in our address book.
            n += conn.execute(
                "INSERT INTO crm_correspondents (address,account,name,wrote_at,heard_at) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(address) DO UPDATE SET \
                 name=CASE WHEN excluded.name<>'' AND (name='' OR excluded.heard_at IS NOT NULL) THEN excluded.name ELSE name END, \
                 wrote_at=MAX(COALESCE(wrote_at,excluded.wrote_at),COALESCE(excluded.wrote_at,wrote_at)), heard_at=MAX(COALESCE(heard_at,excluded.heard_at),COALESCE(excluded.heard_at,heard_at))",
                rusqlite::params![a, account, name, wrote, heard])?;
        }
    }
    Ok(n)
}

/// Put one person's mail on their timeline, leaving to live capture what is its.
fn history(conn: &Connection, contact: &str, address: &str, new: bool, mails: &[Mail], now: i64) -> rusqlite::Result<usize> {
    let in_sequence = conn.query_row("SELECT 1 FROM crm_enrollments WHERE contact_id=?1 AND status='active'", [contact], |_| Ok(())).is_ok();
    let mut n = 0;
    for m in mails.iter().filter(|m| m.at > 0 && !m.id.is_empty() && m.people.iter().any(|p| p.1 == address)) {
        let date = day(m.at);
        if m.ours {
            // A send through amux is on the timeline already, under another id.
            let there = conn.query_row("SELECT 1 FROM crm_interactions WHERE contact_id=?1 AND direction='out' AND date=?2 AND subject=?3", [contact, date.as_str(), m.subject.as_str()], |_| Ok(())).is_ok();
            if there {
                continue;
            }
        } else if !new && (in_sequence || m.at > now - 2 * DAY) {
            continue;
        }
        n += line(conn, contact, "email", if m.ours { "out" } else { "in" }, m.at, &date, &m.subject, &m.snippet, &m.id)?;
    }
    Ok(n)
}

/// One pass over the mailboxes: a page of each, then the history of a few
/// people both sides have written to. A mailbox's first read goes back
/// 180 days a page at a time; after that it reads what is new.
async fn mail(state: &AppState, st: &Value, ours_: &Ours, cold: &HashSet<String>) -> anyhow::Result<Did> {
    let client = GmailClient::new_default();
    let personal = st["personal"] == json!(true);
    let now = now_secs();
    let mut boxes = st["accounts"].as_object().cloned().unwrap_or_default();
    let mut errors = Vec::new();
    let mut d = Did::default();
    let accounts: Vec<String> = client.connected_accounts().into_iter().map(|a| a.to_lowercase())
        .filter(|a| !cold.contains(a) && (personal || !super::crm_signups::is_free_mail(&domain_of(a)))).collect();
    if accounts.is_empty() {
        anyhow::bail!("no work mailbox is connected; connect one in Connectors");
    }
    for a in &accounts {
        let b = boxes.get(a).cloned().unwrap_or_else(|| json!({}));
        let from = b["from"].as_i64().unwrap_or(now - BACK_DAYS * DAY);
        let started = b["started"].as_i64().unwrap_or(now);
        let token = b["token"].as_str().map(str::to_string);
        let q = format!("after:{from} -in:chats -in:drafts -category:promotions -category:social -category:forums");
        match client.inbox_messages(a, MAIL_PAGE, &q, 0.0, token.as_deref()).await {
            Ok(r) => {
                let mails: Vec<Mail> = r["messages"].as_array().into_iter().flatten().filter_map(|m| mail_of(m, ours_)).collect();
                let reached = mails.iter().map(|m| m.at).filter(|t| *t > 0).min().unwrap_or(from);
                d.seen += mails.len();
                let (acct, us) = (a.clone(), ours_.clone());
                tx(state, move |c| {
                    correspond(c, &acct, &mails, &us, personal)?;
                    // Someone already settled gets the new messages as they come.
                    for (id, addr) in c.prepare("SELECT p.id, k.address FROM crm_correspondents k JOIN crm_contacts p ON lower(p.email)=k.address AND p.deleted IS NULL WHERE k.settled=1")?
                        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()? {
                        if mails.iter().any(|m| m.people.iter().any(|p| p.1 == addr)) {
                            history(c, &id, &addr, false, &mails, now)?;
                        }
                    }
                    Ok(())
                }).await?;
                boxes.insert(a.clone(), match r["next_page_token"].as_str() {
                    Some(t) => json!({ "from": from, "started": started, "token": t, "reached": reached, "caught_up": b["caught_up"] }),
                    None => json!({ "from": started - 3600, "caught_up": true }),
                });
            }
            // A page token that no longer works starts this window again; every write is repeatable.
            Err(e) => {
                errors.push(format!("{a}: {}", e.chars().take(120).collect::<String>()));
                boxes.insert(a.clone(), json!({ "from": from, "started": started, "caught_up": b["caught_up"] }));
            }
        }
    }
    let due: Vec<(String, String, String, i64)> = rd(state, |c| {
        c.prepare("SELECT address, account, name, MAX(wrote_at,heard_at) FROM crm_correspondents WHERE settled=0 AND wrote_at IS NOT NULL AND heard_at IS NOT NULL ORDER BY 4 DESC LIMIT 15")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect()
    }).await?;
    for (addr, account, name, last) in due {
        let r = match client.inbox_messages(&account, 60, &format!("{{from:{addr} to:{addr} cc:{addr}}} -in:chats -in:drafts"), 0.0, None).await {
            Ok(r) => r,
            Err(e) => { errors.push(format!("{account}: {}", e.chars().take(120).collect::<String>())); continue }
        };
        let mails: Vec<Mail> = r["messages"].as_array().into_iter().flatten().filter_map(|m| mail_of(m, ours_)).collect();
        let first = mails.iter().map(|m| m.at).filter(|t| *t > 0).min().unwrap_or(last);
        let us = ours_.clone();
        d.made += tx(state, move |c| {
            let who = see(c, &Seen { email: addr.clone(), name: name.clone(), source: "mail".into(), first, last, ..Seen::default() }, &us, now)?;
            c.execute("UPDATE crm_correspondents SET settled=1 WHERE address=?1", [&addr])?;
            let Some((id, made)) = who else { return Ok(0) };
            history(c, &id, &addr, made, &mails, now)?;
            Ok(made as usize)
        }).await?;
    }
    d.state = json!({ "accounts": boxes, "error": errors.join("; ") });
    Ok(d)
}

// ---- company websites ------------------------------------------------------------------------

/// An address on the public internet. A company's domain comes from whoever
/// wrote to us, so its name may point anywhere, this machine included.
fn public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => {
            let o = v.octets();
            !(v.is_private() || v.is_loopback() || v.is_link_local() || v.is_unspecified() || v.is_broadcast() || v.is_multicast() || v.is_documentation()
                || o[0] == 0 || o[0] >= 240 || o[0] == 100 && (64..128).contains(&o[1]) || o[0] == 198 && (18..20).contains(&o[1]) || o[0] == 192 && o[1] == 0 && o[2] == 0)
        }
        IpAddr::V6(v) => (v.segments()[0] & 0xe000) == 0x2000 && v.segments()[..2] != [0x2001, 0xdb8] && v.segments()[0] != 0x2002 && v.segments()[..2] != [0x2001, 0],
    }
}

/// A public page over https, following redirects only to other public hosts.
/// Each host is looked up once and that address is the one connected to.
async fn page(url: &str) -> Result<String, String> {
    let mut url = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
    for _ in 0..5 {
        let host = url.host_str().unwrap_or("").to_string();
        if url.scheme() != "https" || url.port().is_some() || host.is_empty() || host.parse::<IpAddr>().is_ok() || host.starts_with('[') {
            return Err(format!("{url} is not a public https page"));
        }
        let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 443)).await.map_err(|e| format!("{host}: {e}"))?.collect();
        if addrs.is_empty() || !addrs.iter().all(|a| public(a.ip())) {
            return Err(format!("{host} is not on the public internet"));
        }
        let c = reqwest::Client::builder().timeout(std::time::Duration::from_secs(12)).redirect(reqwest::redirect::Policy::none()).no_proxy()
            .resolve_to_addrs(&host, &addrs).user_agent("Mozilla/5.0 (compatible; amux CRM)").build().map_err(|e| e.to_string())?;
        let mut r = c.get(url.clone()).send().await.map_err(|e| e.without_url().to_string())?;
        if r.status().is_redirection() {
            let to = r.headers().get("location").and_then(|l| l.to_str().ok()).ok_or("a redirect to nowhere")?;
            url = url.join(to).map_err(|e| e.to_string())?;
            continue;
        }
        if !r.status().is_success() {
            return Err(format!("HTTP {}", r.status()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = r.chunk().await.map_err(|e| e.without_url().to_string())? {
            body.extend_from_slice(&chunk);
            if body.len() > 1_500_000 {
                break;
            }
        }
        return Ok(String::from_utf8_lossy(&body).into_owned());
    }
    Err("too many redirects".into())
}

lazy_re!(META, r"(?is)<meta\s[^>]*>");
lazy_re!(ATTR, r#"(?is)([\w:-]+)\s*=\s*(?:"([^"]*)"|'([^']*)')"#);
lazy_re!(LINKEDIN, r"(?i)https?://(?:[a-z]+\.)?linkedin\.com/company/[\w%.-]+");
lazy_re!(LD, r#"(?is)<script[^>]*application/ld\+json[^>]*>(.*?)</script>"#);

/// What a home page says about its company.
fn about(html: &str) -> Value {
    let mut meta: Map<String, Value> = Map::new();
    for m in META.find_iter(html) {
        let at: std::collections::HashMap<String, String> = ATTR.captures_iter(m.as_str()).map(|c| (c[1].to_lowercase(), c.get(2).or(c.get(3)).map(|x| x.as_str().to_string()).unwrap_or_default())).collect();
        if let (Some(k), Some(v)) = (at.get("property").or(at.get("name")), at.get("content")) {
            meta.entry(k.to_lowercase()).or_insert_with(|| json!(super::crm_agent::unescape_html(v).split_whitespace().collect::<Vec<_>>().join(" ")));
        }
    }
    let g = |k: &str, n: usize| meta.get(k).and_then(Value::as_str).unwrap_or("").chars().take(n).collect::<String>();
    let mut org = Value::Null;
    for c in LD.captures_iter(html) {
        let Ok(v) = serde_json::from_str::<Value>(c[1].trim()) else { continue };
        let all: Vec<Value> = match &v { Value::Array(a) => a.clone(), x => x["@graph"].as_array().cloned().unwrap_or_else(|| vec![x.clone()]) };
        if let Some(o) = all.into_iter().find(|o| ["Organization", "Corporation", "LocalBusiness"].iter().any(|t| o["@type"] == *t || o["@type"].as_array().is_some_and(|a| a.iter().any(|x| x == t)))) {
            org = o;
            break;
        }
    }
    let ad = if org["address"].is_array() { org["address"][0].clone() } else { org["address"].clone() };
    let place: Vec<String> = ["addressLocality", "addressRegion", "addressCountry"].iter().filter_map(|k| ad[*k].as_str().or(ad[*k]["name"].as_str())).map(str::trim).filter(|p| !p.is_empty()).map(str::to_string).collect();
    let size = org["numberOfEmployees"]["value"].as_i64().map(|n| n.to_string()).or_else(|| org["numberOfEmployees"].as_i64().map(|n| n.to_string())).unwrap_or_default();
    let desc = [g("description", 400), g("og:description", 400)].into_iter().find(|d| !d.is_empty()).unwrap_or_default();
    let name = [g("og:site_name", 80), org["name"].as_str().unwrap_or("").chars().take(80).collect()].into_iter().find(|n| !n.is_empty()).unwrap_or_default();
    json!({ "name": name,
        "about": desc, "linkedin": LINKEDIN.find(html).map(|m| m.as_str().to_string()).unwrap_or_default(), "location": place.join(", ").chars().take(120).collect::<String>(), "size": size })
}

/// Fill a company's empty fields from its page. Its name only when the CRM had
/// nothing but the domain.
fn fill_company(conn: &Connection, id: &str, found: Result<&Value, &str>, now: i64) -> rusqlite::Result<bool> {
    let (ext, name, domain): (String, String, String) = conn.query_row("SELECT external, name, domain FROM crm_accounts WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let mut ext: Value = serde_json::from_str(&ext).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));
    ext["enriched_at"] = json!(now);
    let mut filled = false;
    match found {
        Ok(f) => {
            let g = |k: &str| f[k].as_str().unwrap_or("");
            if !g("about").is_empty() {
                ext["about"] = f["about"].clone();
                filled = true;
            }
            if let Some(o) = ext.as_object_mut() {
                o.remove("enrich_error");
            }
            for k in ["linkedin", "location", "size"] {
                if !g(k).is_empty() {
                    filled |= conn.execute(&format!("UPDATE crm_accounts SET {k}=?2, updated=?3 WHERE id=?1 AND trim({k})=''"), rusqlite::params![id, g(k), now])? > 0;
                }
            }
            if !g("name").is_empty() && name.eq_ignore_ascii_case(&domain) {
                conn.execute("UPDATE crm_accounts SET name=?2, updated=?3 WHERE id=?1", rusqlite::params![id, g("name"), now])?;
                conn.execute("UPDATE crm_contacts SET company=?2 WHERE account_id=?1 AND company=?3", rusqlite::params![id, g("name"), name])?;
                filled = true;
            }
        }
        Err(e) => ext["enrich_error"] = json!(e.chars().take(160).collect::<String>()),
    }
    conn.execute("UPDATE crm_accounts SET external=?2 WHERE id=?1", rusqlite::params![id, ext.to_string()])?;
    Ok(filled)
}

/// A few companies that have people and were never read, or not for 90 days.
async fn websites(state: &AppState) -> anyhow::Result<Did> {
    let now = now_secs();
    let due: Vec<(String, String)> = rd(state, move |c| {
        c.prepare("SELECT a.id, a.domain FROM crm_accounts a WHERE a.deleted IS NULL AND a.domain LIKE '%.%' AND COALESCE(CASE WHEN json_valid(a.external) THEN json_extract(a.external,'$.enriched_at') END,0)<?1 \
            AND EXISTS (SELECT 1 FROM crm_contacts p WHERE p.account_id=a.id AND p.deleted IS NULL) ORDER BY a.created DESC LIMIT 6")?
            .query_map([now - 90 * DAY], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    }).await?;
    let mut d = Did { state: json!({}), ..Did::default() };
    let read = futures::future::join_all(due.into_iter().map(|(id, dom)| async move { let r = page(&format!("https://{dom}/")).await.map(|h| about(&h)); (id, dom, r) })).await;
    for (id, dom, r) in read {
        d.seen += 1;
        match &r {
            Ok(_) => tracing::debug!(target: "amux::crm", account = %id, verdict = "crm_company_enriched", "a company was read from its home page"),
            Err(e) => tracing::info!(target: "amux::crm", account = %id, domain = %dom, why = %e, measured = false, n_considered = 1, verdict = "crm_company_unreadable", "a company's home page could not be read"),
        }
        d.made += tx(state, move |c| fill_company(c, &id, r.as_ref().map_err(String::as_str), now)).await? as usize;
    }
    Ok(d)
}

// ---- running ------------------------------------------------------------------------------------

async fn rd<T: Send + 'static>(state: &AppState, f: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static) -> anyhow::Result<T> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<T> { Ok(f(&*store.read()?)?) }).await?
}

async fn tx<T: Send + 'static>(state: &AppState, f: impl Fn(&Connection) -> rusqlite::Result<T> + Send + 'static) -> anyhow::Result<T> {
    let out: Arc<Mutex<Option<T>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    state.store.write_async(move |c| {
        *w.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(f(c)?);
        Ok(WriteOutcome { applied: true, events: vec![] })
    }).await?;
    let v = out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    v.ok_or_else(|| anyhow::anyhow!("the write returned nothing"))
}

/// Whether a source can run at all here, and if not, what is missing.
fn unready(source: &str) -> Option<&'static str> {
    match source {
        "posthog" if std::env::var("POSTHOG_PERSONAL_API_KEY").unwrap_or_default().trim().is_empty() => Some("Add POSTHOG_PERSONAL_API_KEY to amux's settings to read it."),
        "apps" if !crate::config::amux_home().join("analytics.db").exists() => Some("Starts once a site or app sends events to Analytics."),
        _ => None,
    }
}

async fn take(state: &AppState, list: Vec<Seen>, us: &Ours) -> anyhow::Result<Did> {
    let mut d = Did { seen: list.len(), state: json!({}), ..Did::default() };
    // In parts, so one long write does not hold up everyone else's.
    for part in list.chunks(100) {
        let (part, us) = (part.to_vec(), us.clone());
        d.made += tx(state, move |c| part.iter().try_fold(0, |n, s| Ok(n + see(c, s, &us, now_secs())?.is_some_and(|w| w.1) as usize))).await?;
    }
    Ok(d)
}

async fn run(state: &AppState, source: &str, st: &Value, us: &Ours) -> anyhow::Result<Did> {
    let now = now_secs();
    let (s2, u2) = (st.clone(), us.clone());
    match source {
        "mail" => {
            let cold: HashSet<String> = rd(state, |c| c.prepare("SELECT lower(address) FROM crm_mailboxes")?.query_map([], |r| r.get(0))?.collect()).await?;
            mail(state, st, us, &cold).await
        }
        "bookings" => tx(state, move |c| bookings(c, &s2, &u2, now)).await,
        "signatures" => tx(state, move |c| signatures(c, &s2, &u2, now)).await,
        "apps" => {
            let from = st["cursor"].as_i64().unwrap_or(0);
            let (list, upto) = tokio::task::spawn_blocking(move || app_people(&super::analytics::Db::new(&crate::config::amux_home()), from)).await??;
            let mut d = take(state, list, us).await?;
            d.state["cursor"] = json!(upto);
            // Somebody opened a link we sent: it goes on that person's timeline.
            let since = st["visits"].as_i64().unwrap_or(0);
            let came = tokio::task::spawn_blocking(move || super::analytics::links::visits(super::analytics::shared(), since)).await??;
            if let Some(last) = came.last().map(|v| v.2) {
                tx(state, move |c| { link_visits(c, &came)?; Ok(Did::default()) }).await?;
                d.state["visits"] = json!(last);
            }
            Ok(d)
        }
        "posthog" => take(state, posthog().await?, us).await,
        "calendar" => {
            let back = if st["last_ok"].is_null() { BACK_DAYS } else { 14 };
            let at = |t: i64| chrono::DateTime::from_timestamp(t, 0).unwrap_or_default().to_rfc3339();
            let horizon = now + 60 * DAY;
            let (events, ok) = super::gcal::events_between(state, &at(now - back * DAY), &at(horizon)).await;
            let want = super::connectors::google_calendar_accounts(&crate::config::amux_home()).iter().filter(|a| a.1).count();
            if ok == 0 {
                anyhow::bail!("no calendar could be read; connect Google in Connectors");
            }
            let personal = st["personal"] == json!(true);
            // A private account's meetings are private too.
            let events: Vec<Value> = events.into_iter().filter(|e| personal || !super::crm_signups::is_free_mail(&domain_of(e["account_id"].as_str().unwrap_or("")))).collect();
            tx(state, move |c| meetings(c, &events, &u2, personal, ok >= want, horizon, now)).await
        }
        _ => websites(state).await,
    }
}

/// Read every source that is on and due. One at a time, each on its own: a
/// source that fails says so on its card and the rest go on.
pub(crate) async fn tick(state: &AppState) {
    static LAST: AtomicI64 = AtomicI64::new(0);
    let every = crate::config::env_i64("AMUX_CRM_HUB_SECS", 300);
    let now = now_secs();
    if every <= 0 || now - LAST.load(Ordering::Relaxed) < every {
        return;
    }
    LAST.store(now, Ordering::Relaxed);
    let us = match rd(state, ours).await {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!(target: "amux::crm", error = %e, measured = false, n_considered = 0, verdict = "crm_hub_failed", "our own addresses could not be read; nothing is collected");
            return;
        }
    };
    for (id, _, gap, _) in SOURCES {
        let st = match rd(state, |c| Ok(state_get(c, id))).await { Ok(s) => s, Err(_) => continue };
        if st["on"] == json!(false) || unready(id).is_some() || now - st["last_run"].as_i64().unwrap_or(0) < *gap {
            continue;
        }
        let r = run(state, id, &st, &us).await;
        let part = match r {
            Ok(d) => {
                if d.made > 0 {
                    tracing::info!(target: "amux::crm", source = id, made = d.made, measured = true, n_considered = d.seen, verdict = "crm_hub_read", "a source added to the CRM");
                }
                let mut p = d.state;
                p["last_run"] = json!(now);
                p["last_ok"] = json!(now);
                p["seen"] = json!(d.seen);
                p["made"] = json!(d.made);
                if p.get("error").is_none() {
                    p["error"] = json!("");
                }
                (p, d.made > 0)
            }
            Err(e) => {
                tracing::warn!(target: "amux::crm", source = id, error = %e, measured = false, n_considered = 0, verdict = "crm_hub_failed", "a source could not be read");
                (json!({ "last_run": now, "error": e.to_string().chars().take(240).collect::<String>() }), false)
            }
        };
        let (p, changed) = part;
        let res = state.store.write_async(move |c| {
            state_merge(c, id, &p)?;
            // Pages reload when somebody arrived, not on every quiet pass.
            Ok(WriteOutcome { applied: true, events: if changed { vec![ev("crm_contact", "", MutationKind::Created), ev("crm_account", "", MutationKind::Updated)] } else { vec![] } })
        }).await;
        if let Err(e) = res {
            tracing::warn!(target: "amux::crm", source = id, error = %e, measured = false, n_considered = 0, verdict = "crm_hub_failed", "a source's place could not be saved; it reads the same again");
        }
    }
}

async fn hub_route(State(state): State<AppState>) -> Response {
    let r = rd(&state, |c| {
        let mut out = Vec::new();
        for (id, name, _, what) in SOURCES {
            let st = state_get(c, id);
            let people: i64 = c.query_row("SELECT COUNT(DISTINCT contact_id) FROM crm_identities WHERE source=?1 OR source LIKE ?1||':%'", [id], |r| r.get(0))?;
            // How far back the first read of the mailboxes has got.
            let reading: Vec<Value> = st["accounts"].as_object().into_iter().flatten().filter(|(_, b)| b["caught_up"] != json!(true)).map(|(a, b)| json!({ "account": a, "back_to": b["reached"].as_i64().map(day) })).collect();
            out.push(json!({ "id": id, "name": name, "what": what, "on": st["on"] != json!(false), "personal": st["personal"] == json!(true), "can_be_personal": matches!(*id, "mail" | "calendar"),
                "needs": unready(id), "people": people, "last_ok": st["last_ok"], "error": st["error"].as_str().unwrap_or(""), "reading": reading }));
        }
        let companies: i64 = c.query_row("SELECT COUNT(*) FROM crm_accounts WHERE deleted IS NULL AND json_valid(external) AND json_extract(external,'$.about') IS NOT NULL", [], |r| r.get(0))?;
        let others = super::calendar::query_rows_json(c, "SELECT source, COUNT(DISTINCT contact_id) AS people, MAX(last_seen) AS last_seen FROM crm_identities WHERE source LIKE 'in:%' GROUP BY source", &[])?;
        Ok(json!({ "sources": out, "others": others, "companies_enriched": companies, "running": crate::runtime_jobs::crm_watch::enabled() && crate::config::env_i64("AMUX_CRM_HUB_SECS", 300) > 0 }))
    }).await;
    match r { Ok(v) => Json(v).into_response(), Err(e) => internal(e) }
}

fn known(source: &str) -> Option<&'static str> {
    SOURCES.iter().find(|s| s.0 == source).map(|s| s.0)
}

fn no_source() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "error": "no such source" }))).into_response()
}

async fn switch_route(State(state): State<AppState>, headers: HeaderMap, OriginalUri(uri): OriginalUri, Path(source): Path<String>, Json(body): Json<Value>) -> Response {
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "crm_hub_switch_refused", "change what the CRM collects") {
        return *r;
    }
    let Some(id) = known(&source) else { return no_source() };
    let mut p = json!({ "last_run": 0 });
    for k in ["on", "personal"] {
        match body.get(k) { Some(Value::Bool(b)) => p[k] = json!(b), Some(_) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("{k} is true or false") }))).into_response(), None => {} }
    }
    match tx(&state, move |c| state_merge(c, id, &p)).await { Ok(()) => Json(json!({ "ok": true })).into_response(), Err(e) => internal(e) }
}

async fn run_route(State(state): State<AppState>, Path(source): Path<String>) -> Response {
    let Some(id) = known(&source) else { return no_source() };
    match tx(&state, move |c| state_merge(c, id, &json!({ "last_run": 0 }))).await { Ok(()) => Json(json!({ "ok": true, "next": "read on the next pass, within a few minutes" })).into_response(), Err(e) => internal(e) }
}

async fn seen_route(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let refuse = |m: &str| (StatusCode::BAD_REQUEST, Json(json!({ "error": m }))).into_response();
    let source = body["source"].as_str().unwrap_or("").trim().to_lowercase();
    if source.is_empty() || source.len() > 40 || !source.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
        return refuse("source names the product: letters, numbers, - _ .");
    }
    let Some(people) = body["people"].as_array().filter(|p| !p.is_empty() && p.len() <= 1000) else { return refuse("people is a list of 1 to 1000 {email, name?, company?, id?, at?, props?}") };
    let list: Vec<Seen> = people.iter().map(|p| {
        let g = |k: &str| p[k].as_str().unwrap_or("").to_string();
        let at = p["at"].as_i64().unwrap_or(0);
        Seen { email: g("email"), name: g("name"), company: g("company"), source: format!("in:{source}"), key: g("id"), first: at, last: at, props: p["props"].as_object().cloned().unwrap_or_default() }
    }).collect();
    let out: Arc<Mutex<Vec<Value>>> = Arc::default();
    let w = out.clone();
    let res = state.store.write_async(move |c| {
        let us = ours(c)?;
        let mut v = Vec::new();
        for s in &list {
            v.push(match see(c, s, &us, now_secs())? { Some((id, made)) => json!({ "email": s.email, "id": id, "made": made }), None => json!({ "email": s.email, "id": null }) });
        }
        *w.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = v;
        Ok(WriteOutcome { applied: true, events: vec![ev("crm_contact", "", MutationKind::Updated)] })
    }).await;
    if let Err(e) = res {
        return internal(e);
    }
    let people = std::mem::take(&mut *out.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    Json(json!({ "ok": true, "people": people, "note": "id is null for an address that is ours, a robot's, shared, or a person who was deleted" })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        crate::db::migrate::apply_all(&mut c).unwrap();
        c
    }
    fn us() -> Ours {
        Ours { addresses: HashSet::from(["me@us.io".to_string()]), domains: HashSet::from(["us.io".to_string()]) }
    }
    fn person(c: &Connection, email: &str) -> Option<(String, String, String, String)> {
        c.query_row("SELECT p.id, p.name, p.company, COALESCE(a.domain,'') FROM crm_contacts p LEFT JOIN crm_accounts a ON a.id=p.account_id WHERE p.email=?1 AND p.deleted IS NULL", [email], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).ok()
    }
    fn count(c: &Connection, t: &str) -> i64 {
        c.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0)).unwrap()
    }
    fn seen(email: &str, name: &str, source: &str) -> Seen {
        Seen { email: email.into(), name: name.into(), source: source.into(), ..Seen::default() }
    }

    #[test]
    fn one_person_per_address_whoever_saw_them_and_nobody_for_robots_us_or_the_deleted() {
        let c = db();
        let see = |s: Seen| see(&c, &s, &us(), 1000).unwrap();
        let (id, made) = see(seen("Ada.Li@acme.io", "", "mail")).unwrap();
        assert!(made);
        assert_eq!(person(&c, "ada.li@acme.io").unwrap().1, "Ada Li");
        // A better name replaces the stand-in; after that nothing overwrites it.
        assert_eq!(see(seen("ada.li@acme.io", "Li, Adaeze", "calendar")), Some((id.clone(), false)));
        see(seen("ada.li@acme.io", "Somebody Else", "apps:Site"));
        assert_eq!(person(&c, "ada.li@acme.io").unwrap().1, "Adaeze Li");
        assert_eq!(identities(&c, &id).unwrap().len(), 3);
        // Her company's subdomain is her company; a shared inbox is a company with nobody in it.
        see(seen("bo@mail.acme.io", "Bo", "mail"));
        assert_eq!(person(&c, "bo@mail.acme.io").unwrap().3, "acme.io");
        assert_eq!(see(seen("support@globex.com", "Globex", "mail")), None);
        assert_eq!(count(&c, "crm_accounts"), 2);
        for no in ["me@us.io", "colleague@us.io", "e2e@test.us.io", "no-reply@acme.io", "x", "a@b", "a b@acme.io", "a@b@acme.io"] {
            assert_eq!(see(seen(no, "N", "mail")), None, "{no}");
        }
        assert!(!us().has("jo@campus.io"), "a domain that only ends like ours is not ours");
        // Free mail is a person with no company.
        see(seen("kim@gmail.com", "Kim", "bookings"));
        assert_eq!(person(&c, "kim@gmail.com").unwrap().3, "");
        c.execute("UPDATE crm_contacts SET deleted=1 WHERE id=?1", [&id]).unwrap();
        assert_eq!(see(seen("ada.li@acme.io", "Ada", "mail")), None, "the owner removed her");
    }

    fn msg(from: &str, to: &str, at: i64, id: &str, subject: &str, bulk: bool) -> Value {
        json!({ "from": from, "to": to, "cc": "", "internal_date": at * 1000, "message_id": id, "subject": subject, "body": "we&#39;re in", "labels": [], "bulk": bulk })
    }

    #[test]
    fn mail_makes_people_of_those_who_answer_and_leaves_live_replies_to_capture() {
        let c = db();
        let now = 100 * DAY;
        let raw = [
            msg("me@us.io", "\"Li, Ada\" <ada@acme.io>, cold@nobody.io, friend@gmail.com", 10 * DAY, "1", "Hi", false),
            msg("Ada Li <ada@acme.io>", "me@us.io", 11 * DAY, "2", "Re: Hi", false),
            msg("News <news@list.io>", "me@us.io", 11 * DAY, "3", "Weekly", true),
            msg("Pal <friend@gmail.com>", "me@us.io", 11 * DAY, "4", "Lunch", false),
        ];
        let mails: Vec<Mail> = raw.iter().filter_map(|m| mail_of(m, &us())).collect();
        correspond(&c, "me@us.io", &mails, &us(), false).unwrap();
        let two_way = |c: &Connection| -> Vec<(String, String)> { c.prepare("SELECT address, name FROM crm_correspondents WHERE wrote_at IS NOT NULL AND heard_at IS NOT NULL ORDER BY 1").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect() };
        assert_eq!(two_way(&c), [("ada@acme.io".to_string(), "Ada Li".to_string())], "a cold send, a newsletter and a private friend are not people");
        correspond(&c, "me@us.io", &mails, &us(), true).unwrap();
        assert_eq!(two_way(&c).len(), 2, "the owner turned personal on");

        let (id, _) = see(&c, &seen("ada@acme.io", "Ada Li", "mail"), &us(), now).unwrap().unwrap();
        assert_eq!(history(&c, &id, "ada@acme.io", true, &mails, now).unwrap(), 2);
        assert_eq!(history(&c, &id, "ada@acme.io", true, &mails, now).unwrap(), 0, "twice is once");
        let note: (String, i64) = c.query_row("SELECT notes, created FROM crm_interactions WHERE message_id='2'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(note, ("we're in".into(), 11 * DAY), "dated when it was sent, not when it was read");
        // A fresh reply, or any from someone in a sequence, is capture's to write:
        // written here first, capture would skip it and the sequence would go on.
        let fresh: Vec<Mail> = [msg("ada@acme.io", "me@us.io", now - 60, "5", "Re: Hi", false)].iter().filter_map(|m| mail_of(m, &us())).collect();
        assert_eq!(history(&c, &id, "ada@acme.io", false, &fresh, now).unwrap(), 0);
        c.execute("INSERT INTO crm_enrollments (sequence_id,contact_id,created,updated) VALUES ('SEQ-1',?1,1,1)", [&id]).unwrap();
        let old: Vec<Mail> = [msg("ada@acme.io", "me@us.io", now - 9 * DAY, "6", "Re: Hi", false)].iter().filter_map(|m| mail_of(m, &us())).collect();
        assert_eq!(history(&c, &id, "ada@acme.io", false, &old, now).unwrap(), 0);
    }

    #[test]
    fn a_meeting_puts_its_guests_on_the_timeline_once_and_leaves_when_it_is_called_off() {
        let c = db();
        let now = chrono::Local::now().timestamp();
        let ev = |id: &str, at: i64, guests: Value| json!({ "event_id": id, "title": "Demo", "status": "confirmed", "start_time": chrono::DateTime::from_timestamp(at, 0).unwrap().to_rfc3339(), "attendees": guests.to_string() });
        let g = |e: &str| json!({ "email": e });
        let past = ev("e1", now - 5 * DAY, json!([{ "email": "me@us.io", "self": true }, { "email": "ada@acme.io", "displayName": "Ada Li" }, { "email": "no@acme.io", "responseStatus": "declined" }, { "email": "mum@gmail.com" }]));
        let next = ev("e2", now + 5 * DAY, json!([g("me@us.io"), g("ada@acme.io")]));
        let crowd = ev("e3", now, Value::Array((0..40).map(|i| g(&format!("p{i}@big.io"))).collect()));
        let all = [past.clone(), next, crowd];
        let run = |e: &[Value], whole: bool| meetings(&c, e, &us(), false, whole, now + 60 * DAY, now).unwrap();
        assert_eq!(run(&all, true).made, 1);
        run(&all, true);
        assert_eq!((count(&c, "crm_contacts"), count(&c, "crm_interactions")), (1, 2));
        // One account could not be read: its meetings are not taken as gone.
        run(std::slice::from_ref(&past), false);
        assert_eq!(count(&c, "crm_interactions"), 2);
        run(&[past], true);
        assert_eq!(count(&c, "crm_interactions"), 1, "the coming one was called off; the past one happened");
    }

    #[test]
    fn a_booking_stops_the_sequence_and_a_signer_is_a_person() {
        let c = db();
        let now = now_secs();
        let id = see(&c, &seen("ada@acme.io", "Ada", "mail"), &us(), now).unwrap().unwrap().0;
        c.execute("INSERT INTO crm_enrollments (sequence_id,contact_id,created,updated) VALUES ('SEQ-1',?1,1,1)", [&id]).unwrap();
        let b = |st: &str| json!({ "id": "b1", "type_name": "Intro", "starts": now + DAY, "status": st, "name": "Ada", "email": "ada@acme.io", "made": now }).to_string();
        c.execute("INSERT INTO bk_bookings (id,type_id,starts,ends,status,updated_at,body) VALUES ('b1','t',1,2,'confirmed',5,?1)", [b("confirmed")]).unwrap();
        let d = bookings(&c, &json!({}), &us(), now).unwrap();
        assert_eq!((d.seen, d.state["cursor"].as_i64()), (1, Some(5)));
        assert_eq!(c.query_row("SELECT status FROM crm_enrollments", [], |r| r.get::<_, String>(0)).unwrap(), "booked");
        c.execute("UPDATE bk_bookings SET body=?1, updated_at=6", [b("canceled")]).unwrap();
        bookings(&c, &d.state, &us(), now).unwrap();
        assert_eq!(count(&c, "crm_interactions"), 0, "a cancelled booking is not a meeting");
        let doc = json!({ "title": "NDA", "signers": [{ "id": "1", "name": "Cy", "email": "cy@fab.io", "state": "signed", "signed_at": 50 }, { "id": "2", "name": "Di", "email": "di@fab.io", "state": "sent", "signed_at": null }] });
        c.execute("INSERT INTO sig_docs (id,status,updated_at,body,mac) VALUES ('d1','sent',9,?1,'')", [doc.to_string()]).unwrap();
        assert_eq!(signatures(&c, &json!({}), &us(), now).unwrap().made, 1);
        assert!(person(&c, "cy@fab.io").is_some() && person(&c, "di@fab.io").is_none());
    }

    #[test]
    fn people_who_signed_in_come_from_analytics_and_posthog() {
        let dir = tempfile::tempdir().unwrap();
        let db_ = super::super::analytics::Db::new(dir.path());
        db_.write(|c| {
            c.execute("INSERT INTO projects VALUES ('p1','k','{\"name\":\"Site\"}')", [])?;
            c.execute("INSERT INTO people VALUES ('p1','u1',1000,9000,'{\"email\":\"ada@acme.io\",\"first_name\":\"Ada\",\"last_name\":\"Li\",\"plan\":\"pro\"}')", [])?;
            c.execute("INSERT INTO people VALUES ('p1','anon',1000,9500,'{}')", [])?;
            c.execute("INSERT INTO people VALUES ('p1','bo@x.io',1000,8000,'{}')", [])
        }).unwrap();
        let (l, upto) = app_people(&db_, 0).unwrap();
        assert_eq!(l.iter().map(|s| (s.email.as_str(), s.name.as_str(), s.source.as_str())).collect::<Vec<_>>(), [("bo@x.io", "", "apps:Site"), ("ada@acme.io", "Ada Li", "apps:Site")]);
        assert_eq!((l[1].props["plan"].clone(), upto), (json!("pro"), 9500));
        assert!(app_people(&db_, upto).unwrap().0.is_empty());
        assert_eq!(posthog_api("https://us.i.posthog.com/"), "https://us.posthog.com");
        let r = posthog_rows(&json!({ "results": [["ada@acme.io", "Ada", "2026-10-01T00:00:00Z", "2026-12-01T00:00:00Z", 42, null], [null, null, null, null, 1, null]] }));
        assert_eq!((r.len(), r[0].props["events_30d"].clone(), r[0].last > r[0].first), (1, json!(42), true));
    }

    #[test]
    fn a_home_page_fills_what_is_empty_and_only_public_hosts_are_read() {
        let f = about(r#"<head><meta property="og:site_name" content="Acme"><meta content='Robots &amp; belts' name="description">
            <script type="application/ld+json">{"@graph":[{"@type":"WebSite"},{"@type":["Organization"],"name":"Acme Inc","address":{"addressLocality":"Oslo","addressCountry":{"name":"Norway"}},"numberOfEmployees":{"value":40}}]}</script></head>
            <a href="https://www.linkedin.com/company/acme-robots/about">in</a>"#);
        assert_eq!(f, json!({ "name": "Acme", "about": "Robots & belts", "linkedin": "https://www.linkedin.com/company/acme-robots", "location": "Oslo, Norway", "size": "40" }));
        let c = db();
        see(&c, &seen("ada@acme.io", "Ada", "mail"), &us(), 1).unwrap();
        c.execute("UPDATE crm_accounts SET location='Bergen'", []).unwrap();
        let id: String = c.query_row("SELECT id FROM crm_accounts", [], |r| r.get(0)).unwrap();
        assert!(fill_company(&c, &id, Ok(&f), 5).unwrap());
        let row: (String, String, String) = c.query_row("SELECT name, location, size FROM crm_accounts", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(row, ("Acme".into(), "Bergen".into(), "40".into()), "what somebody wrote stays");
        assert_eq!(person(&c, "ada@acme.io").unwrap().2, "Acme");
        fill_company(&c, &id, Err("HTTP 403"), 6).unwrap();
        for no in ["127.0.0.1", "10.0.0.8", "192.168.1.1", "169.254.169.254", "100.100.1.1", "0.0.0.0", "::1", "fd00::1", "fe80::1", "::ffff:127.0.0.1", "2002:7f00:1::"] {
            assert!(!public(no.parse().unwrap()), "{no}");
        }
        assert!(public("93.184.216.34".parse().unwrap()) && public("2606:4700::1111".parse().unwrap()));
    }
}
