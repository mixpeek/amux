//! The CRM's data model after Attio (owner, 2026-12-25: "Reverse engineer
//! Attio's CRM and bake it into amux CRM"; docs/design/crm-attio-apollo.md).
//!
//! OBJECTS are the three amux already has: person, company, deal. This module
//! adds what makes Attio's model more than three fixed tables:
//!   attributes  typed fields anyone can add to an object or to a list. A value
//!               is never overwritten: the old one gets an `active_until`, so
//!               "when did this become Qualified" has an answer.
//!   lists       a process over one object. An entry is a record in the list
//!               with the list's own attributes (its stage, its priority), and
//!               a record can be in a list twice.
//!   views       a saved filter, sort, columns and layout (table or kanban).
//!   connection  first, last and next interaction and how strong the
//!               connection is, worked out from the timeline on every read.
//!   assert      create or update by a matching field, so an import can run twice.
//!
//! Routes (under /api/crm):
//!   GET  /attributes?target=person|company|deal|LIST-n    built-in fields and custom attributes
//!   POST /attributes {target, title, type, options?, multi?, ai_prompt?}
//!   PATCH, DELETE /attributes/{id}      delete archives; the values are kept
//!   GET  /attributes/{id}/todo?view=&limit=   records an AI attribute has no value for, with its prompt
//!   GET  /records/{id}                  custom values, lists and connection of one record (PPL-, ACCT-, DEAL-, ENT-)
//!   PUT  /records/{id}/values {slug: value}   null clears
//!   GET  /records/{id}/history?attribute=slug
//!   PUT  /assert/{object} {match, values}     200 updated, 201 created, 409 when several match
//!   GET, POST /lists; PATCH, DELETE /lists/{id}; POST /lists/{id}/entries {record_ids, values?, again?}
//!   DELETE /entries/{id}                (an entry's values: PUT /records/ENT-n/values)
//!   GET, POST /views; PATCH, DELETE /views/{id}
//!   POST /query {target | view, filter?, sorts?, limit?, offset?, group_by?, calculations?}
//!
//! FILTERS: {field, op, value}, or {and: [...]}, {or: [...]}, {not: ...}. A field
//! or op nobody defined is a 400 that names it, never an empty result.
//!
//! An unknown select or status option is refused, not created (as Attio does),
//! so a worker's typo does not become a stage.
//!
//! Verdicts: crm_query_refused, crm_values_set, crm_assert_ambiguous, crm_record_asserted,
//! crm_list_entries_added.

use super::calendar::query_rows_json;
use super::crm_accounts::{ev, now_secs, source_of};
use super::{internal, AppState};
use crate::db::board_store::next_issue_id;
use crate::db::WriteOutcome;
use amux_core::revision::MutationKind;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/attributes", get(list_attributes).post(create_attribute))
        .route("/attributes/{id}", patch(patch_attribute).delete(archive_attribute))
        .route("/attributes/{id}/todo", get(todo_route))
        .route("/records/{id}", get(record_route))
        .route("/records/{id}/values", put(values_route))
        .route("/records/{id}/history", get(history_route))
        .route("/assert/{object}", put(assert_route))
        .route("/lists", get(list_lists).post(create_list))
        .route("/lists/{id}", patch(patch_list).delete(delete_list))
        .route("/lists/{id}/entries", post(add_entries))
        .route("/entries/{id}", delete(delete_entry))
        .route("/views", get(list_views).post(create_view))
        .route("/views/{id}", patch(patch_view).delete(delete_view))
        .route("/query", post(query_route))
}

pub const OBJECTS: &[&str] = &["person", "company", "deal"];
pub const TYPES: &[&str] = &["text", "number", "currency", "date", "checkbox", "rating", "select", "status", "url", "person", "company", "address"];
const PAGE: usize = 200;
const PAGE_MAX: usize = 5000;

type Refused = (StatusCode, Value);
/// Who an assert matches, then the values its own columns hold and the custom ones.
type Matched = (Vec<String>, Map<String, Value>, Map<String, Value>);

fn bad(msg: impl Into<String>) -> Refused {
    (StatusCode::BAD_REQUEST, json!({ "error": msg.into() }))
}
fn missing(what: &str) -> Refused {
    (StatusCode::NOT_FOUND, json!({ "error": format!("no such {what}") }))
}

fn text(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

/// A write that either changes something (and says what) or is refused.
async fn write<T: Send + 'static>(
    state: &AppState,
    f: impl Fn(&Connection) -> rusqlite::Result<Result<(T, &'static str, String), Refused>> + Send + 'static,
) -> Result<T, Response> {
    let out: Arc<Mutex<Option<Result<T, Refused>>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let (r, outcome) = match f(conn)? {
                Ok((t, kind, id)) => (Ok(t), WriteOutcome { applied: true, events: vec![ev(kind, &id, MutationKind::Updated)] }),
                Err(e) => (Err(e), WriteOutcome { applied: false, events: vec![] }),
            };
            *w.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(r);
            Ok(outcome)
        })
        .await;
    if let Err(e) = res {
        return Err(internal(e));
    }
    let taken = out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    match taken {
        Some(Ok(t)) => Ok(t),
        Some(Err((s, b))) => Err((s, Json(b)).into_response()),
        None => Err(internal(anyhow::anyhow!("the write returned nothing"))),
    }
}

/// A read off the async threads.
async fn read(state: &AppState, f: impl FnOnce(&Connection) -> rusqlite::Result<Result<Value, Refused>> + Send + 'static) -> Response {
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || -> anyhow::Result<Result<Value, Refused>> { Ok(f(&*store.read()?)?) }).await {
        Ok(Ok(Ok(v))) => Json(v).into_response(),
        Ok(Ok(Err((s, b)))) => (s, Json(b)).into_response(),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(anyhow::anyhow!(e)),
    }
}

fn done(r: Result<Value, Response>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => e,
    }
}

// ---- fields ----------------------------------------------------------------------

/// (slug, title, type) of the fields every record of an object has.
fn builtin(object: &str) -> &'static [(&'static str, &'static str, &'static str)] {
    match object {
        "person" => &[
            ("name", "Name", "text"), ("company", "Company", "text"), ("role", "Role", "text"), ("email", "Email", "text"),
            ("phone", "Phone", "text"), ("linkedin", "LinkedIn", "url"), ("location", "Location", "text"), ("status", "Status", "text"),
            ("icp_grade", "ICP grade", "text"), ("tags", "Tags", "tags"), ("source", "Source", "text"), ("account_id", "Company id", "text"),
            ("unsubscribed", "Unsubscribed", "checkbox"), ("bounced", "Bounced", "checkbox"), ("in_sequence", "In a sequence", "checkbox"),
            ("connection", "Connection", "text"), ("connection_score", "Connection score", "number"),
            ("first_interaction", "First interaction", "date"), ("last_interaction", "Last interaction", "date"), ("next_interaction", "Next meeting", "date"),
            ("last_heard", "Last heard from", "date"), ("seen_in", "Seen in", "tags"), ("last_seen", "Last seen", "date"),
            ("created", "Added", "date"), ("updated", "Updated", "date"),
        ],
        "company" => &[
            ("name", "Name", "text"), ("domain", "Domain", "text"), ("about", "About", "text"), ("industry", "Industry", "text"), ("size", "Size", "text"),
            ("location", "Location", "text"), ("linkedin", "LinkedIn", "url"), ("status", "Status", "text"), ("icp_grade", "ICP grade", "text"),
            ("tags", "Tags", "tags"), ("source", "Source", "text"), ("people", "People", "number"), ("open_deals", "Open deals", "number"),
            ("connection", "Connection", "text"), ("connection_score", "Connection score", "number"),
            ("first_interaction", "First interaction", "date"), ("last_interaction", "Last interaction", "date"), ("next_interaction", "Next meeting", "date"),
            ("last_heard", "Last heard from", "date"), ("created", "Added", "date"), ("updated", "Updated", "date"),
        ],
        _ => &[
            ("name", "Title", "text"), ("company", "Company", "text"), ("account_id", "Company id", "text"), ("stage", "Stage", "text"),
            ("stage_since", "In stage since", "date"), ("amount", "Contract value", "currency"), ("mrr_usd", "MRR", "currency"), ("currency", "Currency", "text"),
            ("close_date", "Close date", "date"), ("next_step", "Next step", "text"), ("owner", "Owner", "text"), ("tags", "Tags", "tags"),
            ("source", "Source", "text"), ("created", "Added", "date"), ("updated", "Updated", "date"),
        ],
    }
}

/// The object a target holds: itself, or a live list's.
fn object_of(conn: &Connection, target: &str) -> Option<String> {
    if OBJECTS.contains(&target) {
        return Some(target.to_string());
    }
    conn.query_row("SELECT object FROM crm_lists WHERE id=?1 AND deleted IS NULL", [target], |r| r.get(0)).ok()
}

/// What a record id is: its attribute target, and the record behind a list entry.
fn target_of(conn: &Connection, id: &str) -> Option<(String, String)> {
    let live = |table: &str| conn.query_row(&format!("SELECT 1 FROM {table} WHERE id=?1 AND deleted IS NULL"), [id], |_| Ok(())).is_ok();
    match id.split('-').next().unwrap_or("") {
        "PPL" if live("crm_contacts") => Some(("person".into(), id.into())),
        "ACCT" if live("crm_accounts") => Some(("company".into(), id.into())),
        "DEAL" if live("crm_deals") => Some(("deal".into(), id.into())),
        "ENT" => conn.query_row("SELECT list_id, record_id FROM crm_entries WHERE id=?1 AND deleted IS NULL", [id], |r| Ok((r.get(0)?, r.get(1)?))).ok(),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Attr {
    pub id: String,
    pub target: String,
    pub slug: String,
    pub title: String,
    pub ty: String,
    pub multi: bool,
    pub options: Vec<Value>,
    pub description: String,
    pub ai_prompt: String,
}

impl Attr {
    fn json(&self) -> Value {
        json!({ "id": self.id, "target": self.target, "slug": self.slug, "title": self.title, "type": self.ty, "multi": self.multi,
            "options": self.options, "description": self.description, "ai_prompt": self.ai_prompt, "custom": true })
    }
}

const ATTR_COLS: &str = "id,target,slug,title,type,multi,options,description,ai_prompt";

fn attr_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Attr> {
    Ok(Attr {
        id: r.get(0)?, target: r.get(1)?, slug: r.get(2)?, title: r.get(3)?, ty: r.get(4)?, multi: r.get::<_, i64>(5)? != 0,
        options: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(), description: r.get(7)?, ai_prompt: r.get(8)?,
    })
}

fn attrs(conn: &Connection, target: &str) -> rusqlite::Result<Vec<Attr>> {
    conn.prepare(&format!("SELECT {ATTR_COLS} FROM crm_attributes WHERE target=?1 AND archived IS NULL ORDER BY position, created, id"))?
        .query_map([target], attr_row)?
        .collect()
}

fn attr(conn: &Connection, id: &str) -> Option<Attr> {
    conn.query_row(&format!("SELECT {ATTR_COLS} FROM crm_attributes WHERE id=?1 AND archived IS NULL"), [id], attr_row).ok()
}

/// The attributes a row of `target` carries: the object's, then the list's own.
fn row_attrs(conn: &Connection, target: &str, object: &str) -> rusqlite::Result<Vec<Attr>> {
    let mut v = attrs(conn, object)?;
    if target != object {
        v.extend(attrs(conn, target)?);
    }
    Ok(v)
}

fn slug_of(title: &str) -> String {
    let s: String = title.trim().to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    s.split('_').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("_")
}

/// Options as [{title, target_days?}] from titles or objects, no two alike.
fn options_of(v: Option<&Value>) -> Result<Vec<Value>, String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for o in v.and_then(Value::as_array).into_iter().flatten() {
        let title = o.as_str().map(str::to_string).unwrap_or_else(|| text(o, "title")).trim().to_string();
        if title.is_empty() {
            return Err("an option needs a title".into());
        }
        if !seen.insert(title.to_lowercase()) {
            return Err(format!("option {title:?} is there twice"));
        }
        let mut m = json!({ "title": title });
        match o.get("target_days") {
            None | Some(Value::Null) => {}
            Some(d) => match d.as_i64().filter(|d| (1..=3650).contains(d)) {
                Some(d) => m["target_days"] = json!(d),
                None => return Err(format!("option {title:?}: target_days is a whole number of days")),
            },
        }
        out.push(m);
    }
    Ok(out)
}

/// The stored form of `v` for this attribute. Ok(None) clears it.
fn check(conn: &Connection, a: &Attr, v: &Value) -> Result<Option<Value>, String> {
    if v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()) || v.as_array().is_some_and(Vec::is_empty) {
        return Ok(None);
    }
    if a.multi {
        let items: Vec<Value> = match v {
            Value::Array(l) => l.clone(),
            one => vec![one.clone()],
        };
        let mut out: Vec<Value> = Vec::new();
        for i in &items {
            if let Some(x) = check_one(conn, a, i)? {
                if !out.contains(&x) {
                    out.push(x);
                }
            }
        }
        return Ok(if out.is_empty() { None } else { Some(Value::Array(out)) });
    }
    if v.is_array() {
        return Err(format!("{} holds one value", a.slug));
    }
    check_one(conn, a, v)
}

fn check_one(conn: &Connection, a: &Attr, v: &Value) -> Result<Option<Value>, String> {
    // An address reaches the write already checked by crm_address::verify_values
    // (the routes run it first, since the check is a network call).
    if a.ty == "address" {
        return if super::crm_address::is_stored(v) {
            Ok(Some(v.clone()))
        } else {
            Err(format!("{} is an address; send it through PUT /api/crm/records/<id>/values or /assert, which check it first", a.slug))
        };
    }
    let s = match v {
        Value::String(s) => s.trim().to_string(),
        Value::Null => String::new(),
        Value::Object(_) | Value::Array(_) => return Err(format!("{} takes a plain value", a.slug)),
        x => x.to_string(),
    };
    if s.is_empty() {
        return Ok(None);
    }
    let live = |table: &str| conn.query_row(&format!("SELECT 1 FROM {table} WHERE id=?1 AND deleted IS NULL"), [&s], |_| Ok(())).is_ok();
    Ok(Some(match a.ty.as_str() {
        "number" | "currency" => {
            let n: f64 = s.replace([',', '$'], "").parse().ok().filter(|n: &f64| n.is_finite()).ok_or_else(|| format!("{} is a number, not {s:?}", a.slug))?;
            if n.fract() == 0.0 && n.abs() < 9e15 { json!(n as i64) } else { json!(n) }
        }
        "rating" => json!(s.parse::<i64>().ok().filter(|n| (1..=5).contains(n)).ok_or_else(|| format!("{} is a rating from 1 to 5", a.slug))?),
        "checkbox" => match s.to_lowercase().as_str() {
            "true" | "1" | "yes" => json!(true),
            "false" | "0" | "no" => json!(false),
            _ => return Err(format!("{} is true or false", a.slug)),
        },
        "date" => {
            let d = s.chars().take(10).collect::<String>().parse::<chrono::NaiveDate>().map_err(|_| format!("{} is a date, YYYY-MM-DD", a.slug))?;
            json!(d.format("%Y-%m-%d").to_string())
        }
        "url" => {
            let low = s.to_lowercase();
            if low.contains("://") && !low.starts_with("http://") && !low.starts_with("https://") || low.starts_with("javascript:") || low.starts_with("data:") {
                return Err(format!("{} is an http or https link", a.slug));
            }
            json!(s)
        }
        "select" | "status" => {
            let hit = a.options.iter().find(|o| text(o, "title").eq_ignore_ascii_case(&s));
            match hit {
                Some(o) => o["title"].clone(),
                None => return Err(format!("{} has no option {s:?}; it has: {}", a.slug, a.options.iter().map(|o| text(o, "title")).collect::<Vec<_>>().join(", "))),
            }
        }
        "person" if !live("crm_contacts") => return Err(format!("{}: no person {s}", a.slug)),
        "company" if !live("crm_accounts") => return Err(format!("{}: no company {s}", a.slug)),
        _ => json!(s),
    }))
}

/// Set one value, keeping the one it replaces. Returns whether it changed.
fn set_value(conn: &Connection, a: &Attr, record: &str, v: Option<&Value>, by: &str) -> rusqlite::Result<bool> {
    let cur: Option<String> = conn
        .query_row("SELECT value FROM crm_values WHERE attribute_id=?1 AND record_id=?2 AND active_until IS NULL", [&a.id, record], |r| r.get(0))
        .ok();
    let next = v.map(Value::to_string);
    if cur == next {
        return Ok(false);
    }
    let now = now_secs();
    conn.execute("UPDATE crm_values SET active_until=?3 WHERE attribute_id=?1 AND record_id=?2 AND active_until IS NULL", rusqlite::params![&a.id, record, now])?;
    if let Some(n) = next {
        conn.execute("INSERT INTO crm_values (attribute_id,record_id,value,active_from,by) VALUES (?1,?2,?3,?4,?5)", rusqlite::params![&a.id, record, n, now, by])?;
    }
    Ok(true)
}

/// Set a record's custom values from {slug: value}. All of them or none.
fn set_values(conn: &Connection, id: &str, values: &Map<String, Value>, by: &str) -> rusqlite::Result<Result<Vec<String>, Refused>> {
    let Some((target, _)) = target_of(conn, id) else { return Ok(Err(missing("record"))) };
    let known = attrs(conn, &target)?;
    let mut ready = Vec::new();
    for (slug, v) in values {
        let Some(a) = known.iter().find(|a| &a.slug == slug || &a.id == slug) else {
            return Ok(Err(bad(format!("{target} has no attribute {slug:?}; it has: {}", known.iter().map(|a| a.slug.as_str()).collect::<Vec<_>>().join(", ")))));
        };
        match check(conn, a, v) {
            Ok(x) => ready.push((a, x)),
            Err(e) => return Ok(Err(bad(e))),
        }
    }
    let mut changed = Vec::new();
    for (a, v) in ready {
        if set_value(conn, a, id, v.as_ref(), by)? {
            changed.push(a.slug.clone());
        }
    }
    if !changed.is_empty() {
        let table = match target.as_str() { "person" => "crm_contacts", "company" => "crm_accounts", "deal" => "crm_deals", _ => "crm_entries" };
        conn.execute(&format!("UPDATE {table} SET updated=?2 WHERE id=?1"), rusqlite::params![id, now_secs()])?;
        tracing::info!(target: "amux::crm", record = %id, changed = %changed.join(","), by, measured = true, n_considered = values.len(),
            verdict = "crm_values_set", "a record's attributes were set");
    }
    Ok(Ok(changed))
}

/// A person's or company's custom value as text, for a sequence template.
pub(crate) fn value_text(conn: &Connection, object: &str, slug: &str, record: &str) -> String {
    let v: Option<String> = conn
        .query_row("SELECT v.value FROM crm_values v JOIN crm_attributes a ON a.id=v.attribute_id WHERE a.target=?1 AND a.slug=?2 AND a.archived IS NULL \
                    AND v.record_id=?3 AND v.active_until IS NULL", [object, slug, record], |r| r.get(0))
        .ok();
    v.and_then(|v| serde_json::from_str::<Value>(&v).ok()).map(|v| plain(&v)).unwrap_or_default()
}

fn plain(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(plain).collect::<Vec<_>>().join(", "),
        x => x.to_string(),
    }
}

// ---- connection strength ------------------------------------------------------------

/// What the timeline says about a relationship. Attio publishes its levels and
/// that they come from "response frequency and recency", not a formula; this
/// one is ours. Each contact counts by what it took (a meeting or call 3, a
/// message from them 2, one from us 0.5) and halves every 90 days. With no
/// message or meeting from them it never passes Weak: writing to a stranger
/// forty times is not a relationship.
#[derive(Debug, Clone, Default)]
pub(crate) struct Link {
    score: f64,
    two_way: bool,
    first: String,
    last: String,
    next: String,
    heard: String,
}

const HALF_LIFE_DAYS: f64 = 90.0;

impl Link {
    fn add(&mut self, kind: &str, direction: &str, date: &str, subject: &str, today: chrono::NaiveDate) {
        let met = matches!(kind, "meeting" | "booking" | "call");
        if !met && !matches!(kind, "email" | "dm") {
            return;
        }
        let day: String = date.chars().take(10).collect();
        let Ok(d) = day.parse::<chrono::NaiveDate>() else { return };
        if d > today {
            if met && (self.next.is_empty() || day < self.next) {
                self.next = day;
            }
            return;
        }
        let from_them = direction == "in" && !super::crm_outbound::autoreply_away(&subject.to_lowercase());
        let weight = if met { 3.0 } else if from_them { 2.0 } else { 0.5 };
        self.score += weight * 0.5f64.powf((today - d).num_days() as f64 / HALF_LIFE_DAYS);
        self.two_way |= met || from_them;
        if self.first.is_empty() || day < self.first {
            self.first = day.clone();
        }
        if from_them && day > self.heard {
            self.heard = day.clone();
        }
        if day > self.last {
            self.last = day;
        }
    }

    fn join(&mut self, o: &Link) {
        let early = |a: &str, b: &str| -> String { if a.is_empty() || !b.is_empty() && b < a { b.into() } else { a.into() } };
        self.score += o.score;
        self.two_way |= o.two_way;
        self.first = early(&self.first, &o.first);
        self.next = early(&self.next, &o.next);
        self.last = self.last.clone().max(o.last.clone());
        self.heard = self.heard.clone().max(o.heard.clone());
    }

    /// The score, held under Good until they have answered or met us.
    fn strength(&self) -> f64 {
        if self.two_way { self.score } else { self.score.min(2.0) }
    }

    fn level(&self) -> &'static str {
        match self.strength() {
            s if s <= 0.0 => "No connection",
            s if s < 0.75 => "Very weak",
            s if s < 2.5 => "Weak",
            s if s < 6.0 => "Good",
            s if s < 14.0 => "Strong",
            _ => "Very strong",
        }
    }

    fn fill(&self, o: &mut Map<String, Value>) {
        let d = |s: &str| if s.is_empty() { Value::Null } else { json!(s) };
        o.insert("connection".into(), json!(self.level()));
        o.insert("connection_score".into(), json!((self.strength() * 10.0).round() / 10.0));
        o.insert("first_interaction".into(), d(&self.first));
        o.insert("last_interaction".into(), d(&self.last));
        o.insert("next_interaction".into(), d(&self.next));
        o.insert("last_heard".into(), d(&self.heard));
    }
}

/// The connection of every person (or of `only`), from their timelines.
fn connections(conn: &Connection, only: Option<&str>) -> rusqlite::Result<HashMap<String, Link>> {
    let today = chrono::Local::now().date_naive();
    let mut st = conn.prepare("SELECT contact_id, type, direction, date, subject FROM crm_interactions WHERE (?1='' OR contact_id=?1)")?;
    let mut rows = st.query([only.unwrap_or("")])?;
    let mut out: HashMap<String, Link> = HashMap::new();
    while let Some(r) = rows.next()? {
        let g = |i: usize| -> String { r.get::<_, Option<String>>(i).ok().flatten().unwrap_or_default() };
        out.entry(g(0)).or_default().add(&g(1), &g(2), &g(3), &g(4), today);
    }
    Ok(out)
}

// ---- rows ---------------------------------------------------------------------------

fn day_of(v: &Value) -> Value {
    match v.as_i64().and_then(|t| chrono::DateTime::from_timestamp(t, 0)) {
        Some(d) => json!(d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()),
        None => Value::Null,
    }
}

/// Every live record of an object, with its built-in fields.
fn base_rows(conn: &Connection, object: &str) -> rusqlite::Result<Vec<Value>> {
    let mut rows = query_rows_json(conn, match object {
        "person" => "SELECT c.id, c.name, COALESCE(NULLIF(a.name,''), c.company) AS company, c.role, c.email, c.phone, c.linkedin, c.location, c.status, c.icp_grade, \
            c.source, c.account_id, c.unsubscribed_at IS NOT NULL AS unsubscribed, c.bounced_at IS NOT NULL AS bounced, \
            EXISTS (SELECT 1 FROM crm_enrollments e WHERE e.contact_id=c.id AND e.status='active') AS in_sequence, c.created, c.updated \
            FROM crm_contacts c LEFT JOIN crm_accounts a ON a.id=c.account_id AND a.deleted IS NULL WHERE c.deleted IS NULL",
        "company" => "SELECT a.id, a.name, a.domain, a.industry, a.size, a.location, a.linkedin, a.status, a.icp_grade, a.tags, a.source, \
            CASE WHEN json_valid(a.external) THEN json_extract(a.external,'$.about') END AS about, \
            (SELECT COUNT(*) FROM crm_deals d WHERE d.account_id=a.id AND d.deleted IS NULL AND d.stage NOT IN ('won','lost')) AS open_deals, a.created, a.updated \
            FROM crm_accounts a WHERE a.deleted IS NULL",
        _ => "SELECT d.id, d.title AS name, COALESCE(a.name,'') AS company, d.account_id, d.stage, \
            (SELECT MAX(s.at) FROM crm_deal_stages s WHERE s.deal_id=d.id AND s.to_stage=d.stage) AS stage_since, d.amount, d.mrr_usd, d.currency, d.close_date, \
            d.next_step, d.owner, d.tags, d.source, d.created, d.updated \
            FROM crm_deals d LEFT JOIN crm_accounts a ON a.id=d.account_id WHERE d.deleted IS NULL",
    }, &[])?;
    let mut tags: HashMap<String, Vec<Value>> = HashMap::new();
    let mut people: HashMap<String, (i64, Link)> = HashMap::new();
    let mut links = HashMap::new();
    if object == "person" {
        let mut st = conn.prepare("SELECT contact_id, tag FROM crm_tags ORDER BY tag")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (c, t) = r?;
            tags.entry(c).or_default().push(json!(t));
        }
    }
    // Which product, mailbox or calendar a person was seen in (crm_hub.rs).
    let mut seen: HashMap<String, (Vec<Value>, i64)> = HashMap::new();
    if object == "person" {
        let mut st = conn.prepare("SELECT contact_id, source, MAX(last_seen) FROM crm_identities GROUP BY 1, 2 ORDER BY 2")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))? {
            let (c, s, at) = r?;
            let e = seen.entry(c).or_default();
            e.0.push(json!(s));
            e.1 = e.1.max(at);
        }
    }
    if object != "deal" {
        links = connections(conn, None)?;
    }
    if object == "company" {
        let mut st = conn.prepare("SELECT id, account_id FROM crm_contacts WHERE deleted IS NULL AND account_id<>''")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (c, a) = r?;
            let p = people.entry(a).or_default();
            p.0 += 1;
            if let Some(l) = links.get(&c) {
                p.1.join(l);
            }
        }
    }
    let none = Link::default();
    for r in rows.iter_mut() {
        let id = text(r, "id");
        let Some(o) = r.as_object_mut() else { continue };
        for k in ["created", "updated", "stage_since"] {
            if let Some(v) = o.get(k) {
                let d = day_of(v);
                o.insert(k.into(), d);
            }
        }
        for k in ["unsubscribed", "bounced", "in_sequence"] {
            if let Some(v) = o.get(k) {
                let b = v.as_i64() == Some(1);
                o.insert(k.into(), json!(b));
            }
        }
        match object {
            "person" => {
                o.insert("tags".into(), Value::Array(tags.remove(&id).unwrap_or_default()));
                links.get(&id).unwrap_or(&none).fill(o);
                let (in_, at) = seen.remove(&id).unwrap_or_default();
                o.insert("seen_in".into(), Value::Array(in_));
                o.insert("last_seen".into(), if at > 0 { day_of(&json!(at)) } else { Value::Null });
            }
            _ => {
                let t: Value = o.get("tags").and_then(Value::as_str).and_then(|t| serde_json::from_str(t).ok()).filter(Value::is_array).unwrap_or_else(|| json!([]));
                o.insert("tags".into(), t);
                if object == "company" {
                    let p = people.get(&id);
                    o.insert("people".into(), json!(p.map_or(0, |p| p.0)));
                    p.map_or(&none, |p| &p.1).fill(o);
                }
            }
        }
    }
    Ok(rows)
}

/// Every row of a target: records, or a list's entries with the record's
/// fields beside the entry's own. A status also carries `<slug>.since`, the
/// day it was set. `entry_id` names the entry.
fn rows_of(conn: &Connection, target: &str, object: &str, custom: &[Attr]) -> rusqlite::Result<Vec<Value>> {
    let mut rows = base_rows(conn, object)?;
    if target != object {
        let mut by: HashMap<String, Value> = rows.into_iter().map(|r| (text(&r, "id"), r)).collect();
        let entries: Vec<(String, String, i64)> = conn
            .prepare("SELECT id, record_id, created FROM crm_entries WHERE list_id=?1 AND deleted IS NULL ORDER BY created, id")?
            .query_map([target], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        rows = Vec::with_capacity(entries.len());
        for (eid, rid, at) in entries {
            // An entry whose record was deleted is not shown; it comes back with the record.
            let Some(mut r) = by.get(&rid).cloned() else { continue };
            r["entry_id"] = json!(eid);
            r["added"] = day_of(&json!(at));
            rows.push(r);
        }
        by.clear();
    }
    if custom.is_empty() {
        return Ok(rows);
    }
    let by_id: HashMap<&str, &Attr> = custom.iter().map(|a| (a.id.as_str(), a)).collect();
    let mut vals: HashMap<String, Vec<(&Attr, Value, i64)>> = HashMap::new();
    let marks = vec!["?"; custom.len()].join(",");
    let mut st = conn.prepare(&format!("SELECT attribute_id, record_id, value, active_from FROM crm_values WHERE active_until IS NULL AND attribute_id IN ({marks})"))?;
    let mut q = st.query(rusqlite::params_from_iter(custom.iter().map(|a| a.id.as_str())))?;
    while let Some(r) = q.next()? {
        let (aid, rec, v, at): (String, String, String, i64) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        if let Some(a) = by_id.get(aid.as_str()) {
            vals.entry(rec).or_default().push((a, serde_json::from_str(&v).unwrap_or(Value::Null), at));
        }
    }
    for r in rows.iter_mut() {
        let ids = [text(r, "id"), text(r, "entry_id")];
        for a in custom {
            r[a.slug.as_str()] = Value::Null;
        }
        for (a, v, at) in ids.iter().filter_map(|i| vals.get(i)).flatten() {
            r[a.slug.as_str()] = v.clone();
            if a.ty == "status" {
                r[format!("{}.since", a.slug)] = day_of(&json!(at));
            }
        }
    }
    Ok(rows)
}

// ---- filters -------------------------------------------------------------------------

pub const OPS: &[&str] = &["eq", "ne", "in", "contains", "starts_with", "ends_with", "lt", "lte", "gt", "gte", "empty", "not_empty", "within_days", "older_than_days", "next_days"];

/// Why a filter cannot be run, naming the part that is wrong.
fn filter_error(f: &Value, fields: &HashSet<String>, depth: usize) -> Option<String> {
    let Some(o) = f.as_object() else { return Some("a filter is {field, op, value}, {and: []}, {or: []} or {not: {}}".into()) };
    if o.is_empty() {
        return None;
    }
    if depth > 8 {
        return Some("a filter nests at most 8 deep".into());
    }
    for k in ["and", "or"] {
        if let Some(l) = o.get(k) {
            let Some(l) = l.as_array() else { return Some(format!("{k} is a list of filters")) };
            return l.iter().find_map(|x| filter_error(x, fields, depth + 1));
        }
    }
    if let Some(n) = o.get("not") {
        return filter_error(n, fields, depth + 1);
    }
    let (field, op) = (text(f, "field"), text(f, "op"));
    if !fields.contains(&field) {
        return Some(format!("no field {field:?} here"));
    }
    let op = if op.is_empty() { "eq".to_string() } else { op };
    if !OPS.contains(&op.as_str()) {
        return Some(format!("no op {op:?}; there is {}", OPS.join(", ")));
    }
    let v = f.get("value").unwrap_or(&Value::Null);
    match op.as_str() {
        "empty" | "not_empty" => None,
        "in" if !v.is_array() => Some(format!("{field} in: value is a list")),
        "within_days" | "older_than_days" | "next_days" if num(v).is_none_or(|n| !(0.0..=36500.0).contains(&n)) => Some(format!("{field} {op}: value is a number of days")),
        _ if v.is_null() => Some(format!("{field} {op}: value is missing (use empty or not_empty)")),
        _ => None,
    }
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn blank(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}

/// Numbers as numbers, everything else as text without case. ISO dates sort as text.
fn cmp(a: &Value, b: &Value) -> Ordering {
    match (num(a), num(b)) {
        (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
        _ => plain(a).to_lowercase().cmp(&plain(b).to_lowercase()),
    }
}

fn hits(row: &Value, f: &Value, today: chrono::NaiveDate) -> bool {
    let Some(o) = f.as_object().filter(|o| !o.is_empty()) else { return true };
    if let Some(l) = o.get("and").and_then(Value::as_array) {
        return l.iter().all(|x| hits(row, x, today));
    }
    if let Some(l) = o.get("or").and_then(Value::as_array) {
        return l.is_empty() || l.iter().any(|x| hits(row, x, today));
    }
    if let Some(n) = o.get("not") {
        return !hits(row, n, today);
    }
    let have = row.get(text(f, "field")).unwrap_or(&Value::Null);
    let want = f.get("value").unwrap_or(&Value::Null);
    let op = text(f, "op");
    let op = if op.is_empty() { "eq" } else { op.as_str() };
    let many: Vec<&Value> = match have {
        Value::Array(a) => a.iter().collect(),
        x => vec![x],
    };
    let any = |t: &dyn Fn(&Value) -> bool| many.iter().any(|x| !blank(x) && t(x));
    let low = |v: &Value| plain(v).to_lowercase();
    // A box nobody ticked is unticked, not unknown.
    let same = |x: &Value, w: &Value| cmp(x, w) == Ordering::Equal;
    let eq = |w: &Value| if w == &json!(false) && blank(have) { true } else { any(&|x| same(x, w)) };
    match op {
        "empty" => blank(have),
        "not_empty" => !blank(have),
        "eq" => eq(want),
        "ne" => !eq(want),
        "in" => want.as_array().is_some_and(|l| l.iter().any(&eq)),
        "contains" => any(&|x| low(x).contains(&low(want))),
        "starts_with" => any(&|x| low(x).starts_with(&low(want))),
        "ends_with" => any(&|x| low(x).ends_with(&low(want))),
        "lt" => any(&|x| cmp(x, want) == Ordering::Less),
        "lte" => any(&|x| cmp(x, want) != Ordering::Greater),
        "gt" => any(&|x| cmp(x, want) == Ordering::Greater),
        "gte" => any(&|x| cmp(x, want) != Ordering::Less),
        // Days between the date and today; a date that is not set is only "older".
        "within_days" | "older_than_days" | "next_days" => {
            let n = num(want).unwrap_or(0.0) as i64;
            let age = plain(have).chars().take(10).collect::<String>().parse::<chrono::NaiveDate>().ok().map(|d| (today - d).num_days());
            match (op, age) {
                ("older_than_days", None) => true,
                (_, None) => false,
                ("within_days", Some(a)) => (0..=n).contains(&a),
                ("next_days", Some(a)) => (0..=n).contains(&-a),
                (_, Some(a)) => a > n,
            }
        }
        _ => false,
    }
}

/// What a query asks for, checked against the fields its target has.
#[derive(Debug)]
pub(crate) struct Asked {
    pub target: String,
    pub object: String,
    pub query: Value,
}

/// A request (or a saved view, with the request's own parts over it).
fn asked(conn: &Connection, body: &Value) -> rusqlite::Result<Result<Asked, Refused>> {
    let (mut target, mut query) = (text(body, "target"), json!({}));
    let view = text(body, "view");
    if !view.is_empty() {
        let row: Option<(String, String)> = conn.query_row("SELECT target, query FROM crm_views WHERE id=?1 AND deleted IS NULL", [&view], |r| Ok((r.get(0)?, r.get(1)?))).ok();
        let Some((t, q)) = row else { return Ok(Err(missing("view"))) };
        target = t;
        query = serde_json::from_str(&q).unwrap_or_else(|_| json!({}));
    }
    for k in ["filter", "sorts", "group_by", "calculations", "columns"] {
        if let Some(v) = body.get(k) {
            query[k] = v.clone();
        }
    }
    let Some(object) = object_of(conn, &target) else { return Ok(Err(bad(format!("target is one of {} or a list's id", OBJECTS.join(", "))))) };
    Ok(match query_error(conn, &target, &object, &query)? {
        Some(e) => Err(bad(e)),
        None => Ok(Asked { target, object, query }),
    })
}

fn field_names(target: &str, object: &str, custom: &[Attr]) -> HashSet<String> {
    let mut f: HashSet<String> = builtin(object).iter().map(|b| b.0.to_string()).chain(["id".to_string()]).collect();
    if target != object {
        f.extend(["entry_id".to_string(), "added".to_string()]);
    }
    for a in custom {
        f.insert(a.slug.clone());
        if a.ty == "status" {
            f.insert(format!("{}.since", a.slug));
        }
    }
    f
}

fn query_error(conn: &Connection, target: &str, object: &str, q: &Value) -> rusqlite::Result<Option<String>> {
    let fields = field_names(target, object, &row_attrs(conn, target, object)?);
    let known = |k: &str, f: &str| (!fields.contains(f)).then(|| format!("{k}: no field {f:?} here"));
    if let Some(f) = q.get("filter").filter(|f| !f.is_null()) {
        if let Some(e) = filter_error(f, &fields, 0) {
            return Ok(Some(e));
        }
    }
    for s in q.get("sorts").and_then(Value::as_array).into_iter().flatten() {
        if let Some(e) = known("sorts", &text(s, "field")) {
            return Ok(Some(e));
        }
    }
    for c in q.get("columns").and_then(Value::as_array).into_iter().flatten() {
        if let Some(e) = known("columns", c.as_str().unwrap_or("")) {
            return Ok(Some(e));
        }
    }
    let g = text(q, "group_by");
    if !g.is_empty() {
        if let Some(e) = known("group_by", &g) {
            return Ok(Some(e));
        }
    }
    for (f, c) in q.get("calculations").and_then(Value::as_object).into_iter().flatten() {
        if let Some(e) = known("calculations", f) {
            return Ok(Some(e));
        }
        if !["filled", "empty", "sum", "avg", "min", "max"].contains(&c.as_str().unwrap_or("")) {
            return Ok(Some(format!("calculations: {f} is one of filled, empty, sum, avg, min, max")));
        }
    }
    Ok(None)
}

fn calc(rows: &[Value], field: &str, how: &str) -> Value {
    let vals: Vec<&Value> = rows.iter().filter_map(|r| r.get(field)).filter(|v| !blank(v)).collect();
    let nums: Vec<f64> = vals.iter().filter_map(|v| num(v)).collect();
    let round = |n: f64| json!((n * 100.0).round() / 100.0);
    match how {
        "filled" => json!(vals.len()),
        "empty" => json!(rows.len() - vals.len()),
        // Nothing to add up is null, not a 0 nobody measured.
        _ if how == "sum" || how == "avg" => match nums.len() {
            0 => Value::Null,
            n => round(nums.iter().sum::<f64>() / if how == "avg" { n as f64 } else { 1.0 }),
        },
        "min" => vals.into_iter().min_by(|a, b| cmp(a, b)).cloned().unwrap_or(Value::Null),
        _ => vals.into_iter().max_by(|a, b| cmp(a, b)).cloned().unwrap_or(Value::Null),
    }
}

/// Every row a query matches, sorted. The empty go last whichever way it sorts.
fn matching(conn: &Connection, a: &Asked) -> rusqlite::Result<(Vec<Value>, usize)> {
    let custom = row_attrs(conn, &a.target, &a.object)?;
    let mut rows = rows_of(conn, &a.target, &a.object, &custom)?;
    let considered = rows.len();
    let today = chrono::Local::now().date_naive();
    if let Some(f) = a.query.get("filter").filter(|f| !f.is_null()) {
        rows.retain(|r| hits(r, f, today));
    }
    let order: HashMap<String, Vec<String>> = custom.iter().filter(|c| matches!(c.ty.as_str(), "status" | "select"))
        .map(|c| (c.slug.clone(), c.options.iter().map(|o| text(o, "title")).collect())).collect();
    let mut sorts: Vec<(String, bool)> = a.query.get("sorts").and_then(Value::as_array).into_iter().flatten()
        .map(|s| (text(s, "field"), text(s, "direction") == "desc")).collect();
    if sorts.is_empty() && a.object != "deal" {
        sorts = vec![("last_interaction".into(), true)];
    }
    rows.sort_by(|x, y| {
        for (f, desc) in &sorts {
            let f = if f == "connection" { "connection_score" } else { f.as_str() };
            let (a, b) = (x.get(f).unwrap_or(&Value::Null), y.get(f).unwrap_or(&Value::Null));
            let o = match (blank(a), blank(b)) {
                (true, true) => Ordering::Equal,
                (true, false) => return Ordering::Greater,
                (false, true) => return Ordering::Less,
                // Options sort in the order they were given, as a pipeline reads.
                _ => match order.get(f) {
                    Some(l) => l.iter().position(|t| t == &plain(a)).cmp(&l.iter().position(|t| t == &plain(b))),
                    None => cmp(a, b),
                },
            };
            if o != Ordering::Equal {
                return if *desc { o.reverse() } else { o };
            }
        }
        cmp(&x["name"], &y["name"])
    });
    Ok((rows, considered))
}

pub(crate) fn run(conn: &Connection, body: &Value) -> rusqlite::Result<Result<Value, Refused>> {
    let a = match asked(conn, body)? {
        Ok(a) => a,
        Err(e) => return Ok(Err(e)),
    };
    let (rows, considered) = matching(conn, &a)?;
    let calculations: Map<String, Value> = a.query.get("calculations").and_then(Value::as_object).into_iter().flatten()
        .map(|(f, how)| (f.clone(), calc(&rows, f, how.as_str().unwrap_or("")))).collect();
    let group = text(&a.query, "group_by");
    let mut groups: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    if !group.is_empty() {
        for r in &rows {
            groups.entry(plain(r.get(group.as_str()).unwrap_or(&Value::Null))).or_default().push(r.clone());
        }
    }
    let groups: Vec<Value> = groups.into_iter().map(|(k, g)| {
        let mut o = json!({ "value": k, "count": g.len() });
        if a.object == "deal" {
            o["amount"] = calc(&g, "amount", "sum");
        }
        o
    }).collect();
    let n = |k: &str| body.get(k).and_then(Value::as_u64).map(|n| n as usize);
    let (total, offset, limit) = (rows.len(), n("offset").unwrap_or(0), n("limit").unwrap_or(PAGE).clamp(1, PAGE_MAX));
    let page: Vec<Value> = rows.into_iter().skip(offset).take(limit).collect();
    Ok(Ok(json!({ "target": a.target, "object": a.object, "query": a.query, "total": total, "returned": page.len(), "offset": offset, "rows": page,
        "groups": groups, "calculations": calculations, "measured": true, "n_considered": considered })))
}

/// The people a view or list names, in its order, for a sequence to enroll.
pub(crate) fn people_in(conn: &Connection, id: &str) -> rusqlite::Result<Result<Vec<String>, String>> {
    let body = if id.starts_with("VIEW-") { json!({ "view": id }) } else { json!({ "target": id }) };
    let a = match asked(conn, &body)? {
        Ok(a) => a,
        Err((_, e)) => return Ok(Err(text(&e, "error"))),
    };
    if a.object != "person" {
        return Ok(Err(format!("{id} holds {} records; a sequence enrolls people", a.object)));
    }
    let mut seen = HashSet::new();
    Ok(Ok(matching(conn, &a)?.0.iter().map(|r| text(r, "id")).filter(|i| seen.insert(i.clone())).collect()))
}

async fn query_route(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    read(&state, move |c| {
        let r = run(c, &body)?;
        if let Err((_, e)) = &r {
            tracing::info!(target: "amux::crm", why = %text(e, "error"), measured = false, n_considered = 0, verdict = "crm_query_refused", "a CRM query was refused");
        }
        Ok(r)
    }).await
}

// ---- attributes -----------------------------------------------------------------------

async fn list_attributes(State(state): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let target = q.get("target").cloned().unwrap_or_default();
    read(&state, move |c| {
        let Some(object) = object_of(c, &target) else { return Ok(Err(bad(format!("target is one of {} or a list's id", OBJECTS.join(", "))))) };
        let mut out: Vec<Value> = builtin(&object).iter().map(|(s, t, ty)| json!({ "slug": s, "title": t, "type": ty, "custom": false })).collect();
        if target != object {
            out.push(json!({ "slug": "added", "title": "Added to list", "type": "date", "custom": false }));
        }
        if object == "deal" {
            if let Some(s) = out.iter_mut().find(|x| x["slug"] == "stage") {
                s["options"] = json!(super::crm_accounts::STAGES.iter().map(|t| json!({ "title": t })).collect::<Vec<_>>());
            }
        }
        out.extend(row_attrs(c, &target, &object)?.iter().map(Attr::json));
        Ok(Ok(json!({ "target": target, "object": object, "attributes": out, "types": TYPES, "ops": OPS })))
    }).await
}

/// Make an attribute. A name a row of its target already carries is refused, so
/// a list's own field never hides the record's.
fn new_attribute(conn: &Connection, body: &Value, by: &str) -> rusqlite::Result<Result<Attr, Refused>> {
    let (target, title, ty) = (text(body, "target"), text(body, "title"), text(body, "type"));
    let Some(object) = object_of(conn, &target) else { return Ok(Err(bad(format!("target is one of {} or a list's id", OBJECTS.join(", "))))) };
    if !TYPES.contains(&ty.as_str()) {
        return Ok(Err(bad(format!("type is one of {}", TYPES.join(", ")))));
    }
    let given = text(body, "slug");
    let slug = slug_of(if given.is_empty() { &title } else { &given });
    if title.is_empty() || slug.is_empty() {
        return Ok(Err(bad("title is needed, with a letter or a number in it")));
    }
    let taken = field_names(&target, &object, &row_attrs(conn, &target, &object)?).contains(&slug)
        || target == object && conn.query_row("SELECT 1 FROM crm_attributes a JOIN crm_lists l ON l.id=a.target AND l.deleted IS NULL WHERE l.object=?1 AND a.slug=?2 AND a.archived IS NULL LIMIT 1",
            [&object, &slug], |_| Ok(())).is_ok();
    if taken {
        return Ok(Err((StatusCode::CONFLICT, json!({ "error": format!("there is already a field {slug:?} here"), "code": "duplicate" }))));
    }
    let options = match options_of(body.get("options")) {
        Ok(o) => o,
        Err(e) => return Ok(Err(bad(e))),
    };
    if matches!(ty.as_str(), "select" | "status") && options.is_empty() {
        return Ok(Err(bad(format!("a {ty} needs options"))));
    }
    let multi = body.get("multi").and_then(Value::as_bool).unwrap_or(false);
    if multi && !matches!(ty.as_str(), "select" | "person" | "company") {
        return Ok(Err(bad("only select, person and company hold several values")));
    }
    let now = now_secs();
    let a = Attr { id: next_issue_id(conn, "ATR")?, target, slug, title, ty, multi, options, description: text(body, "description"), ai_prompt: text(body, "ai_prompt") };
    conn.execute(
        "INSERT INTO crm_attributes (id,target,slug,title,type,multi,options,description,ai_prompt,position,source,created,updated) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,(SELECT COUNT(*) FROM crm_attributes WHERE target=?2),?10,?11,?11)",
        rusqlite::params![a.id, a.target, a.slug, a.title, a.ty, a.multi as i64, json!(a.options).to_string(), a.description, a.ai_prompt, by, now],
    )?;
    Ok(Ok(a))
}

async fn create_attribute(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let by = source_of(&json!({}), &headers);
    match write(&state, move |c| Ok(new_attribute(c, &body, &by)?.map(|a| (a.json(), "crm_attribute", a.id)))).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => e,
    }
}

/// Title, description, prompt and options can change; the type and slug cannot,
/// because stored values and saved filters depend on them. `renames` {old: new}
/// carries an option's records along; an option records still use is not removed.
async fn patch_attribute(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let by = source_of(&json!({}), &headers);
    done(write(&state, move |c| {
        let Some(mut a) = attr(c, &id) else { return Ok(Err(missing("attribute"))) };
        if body.get("type").is_some() || body.get("slug").is_some() {
            return Ok(Err(bad("an attribute's type and slug do not change; archive it and add another")));
        }
        if !text(&body, "title").is_empty() {
            a.title = text(&body, "title");
        }
        if body.get("description").is_some() {
            a.description = text(&body, "description");
        }
        if body.get("ai_prompt").is_some() {
            a.ai_prompt = text(&body, "ai_prompt");
        }
        if body.get("options").is_some() {
            a.options = match options_of(body.get("options")) {
                Ok(o) if o.is_empty() && matches!(a.ty.as_str(), "select" | "status") => return Ok(Err(bad(format!("a {} needs options", a.ty)))),
                Ok(o) => o,
                Err(e) => return Ok(Err(bad(e))),
            };
            let renames: HashMap<String, String> = body.get("renames").and_then(Value::as_object).into_iter().flatten()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect();
            let titles: HashSet<String> = a.options.iter().map(|o| text(o, "title")).collect();
            let used: Vec<(String, String)> = c.prepare("SELECT record_id, value FROM crm_values WHERE attribute_id=?1 AND active_until IS NULL")?
                .query_map([&a.id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
            let mut moves = Vec::new();
            for (rec, raw) in used {
                let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                let ren = |x: &Value| x.as_str().and_then(|s| renames.get(s)).map(|n| json!(n)).unwrap_or_else(|| x.clone());
                let next = match &v { Value::Array(l) => Value::Array(l.iter().map(ren).collect()), x => ren(x) };
                let all: Vec<String> = match &next { Value::Array(l) => l.iter().map(plain).collect(), x => vec![plain(x)] };
                if let Some(gone) = all.iter().find(|t| !titles.contains(*t)) {
                    return Ok(Err((StatusCode::CONFLICT, json!({ "error": format!("{rec} still has {gone:?}; move it first, or send renames"), "code": "option_in_use" }))));
                }
                if next != v {
                    moves.push((rec, next));
                }
            }
            // A rename is the same stage under a new name, so its clock keeps running.
            for (rec, next) in moves {
                c.execute("UPDATE crm_values SET value=?3 WHERE attribute_id=?1 AND record_id=?2 AND active_until IS NULL", rusqlite::params![&a.id, &rec, next.to_string()])?;
            }
        }
        c.execute("UPDATE crm_attributes SET title=?2, description=?3, ai_prompt=?4, options=?5, updated=?6 WHERE id=?1",
            rusqlite::params![&a.id, &a.title, &a.description, &a.ai_prompt, json!(a.options).to_string(), now_secs()])?;
        tracing::debug!(target: "amux::crm", attribute = %a.id, by = %by, "an attribute was changed");
        Ok(Ok((a.json(), "crm_attribute", a.id)))
    }).await)
}

async fn archive_attribute(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    done(write(&state, move |c| {
        let n = c.execute("UPDATE crm_attributes SET archived=?2, updated=?2 WHERE id=?1 AND archived IS NULL", rusqlite::params![&id, now_secs()])?;
        Ok(if n == 0 { Err(missing("attribute")) } else { Ok((json!({ "ok": true, "archived": id }), "crm_attribute", id.clone())) })
    }).await)
}

/// The records an AI attribute is still empty for, with what to do. Nothing
/// runs by itself (Attio's do not either): a worker asks for a batch, works
/// each one out and writes it with PUT /records/{id}/values, which records
/// that the worker said so.
async fn todo_route(State(state): State<AppState>, Path(id): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    read(&state, move |c| {
        let Some(a) = attr(c, &id) else { return Ok(Err(missing("attribute"))) };
        let limit = q.get("limit").and_then(|l| l.parse::<usize>().ok()).unwrap_or(25).clamp(1, 200);
        let view = q.get("view").cloned().unwrap_or_default();
        let ask = match asked(c, &if view.is_empty() { json!({ "target": a.target }) } else { json!({ "view": view }) })? {
            Ok(x) => x,
            Err(e) => return Ok(Err(e)),
        };
        if a.target != ask.target && a.target != ask.object {
            return Ok(Err(bad(format!("{view} does not show {}", a.slug))));
        }
        let (rows, _) = matching(c, &ask)?;
        let considered = rows.len();
        let empty: Vec<Value> = rows.into_iter().filter(|r| blank(r.get(a.slug.as_str()).unwrap_or(&Value::Null))).collect();
        let n = empty.len();
        let key = if OBJECTS.contains(&a.target.as_str()) { "id" } else { "entry_id" };
        let records: Vec<Value> = empty.into_iter().take(limit).map(|mut r| {
            if let Some(o) = r.as_object_mut() {
                o.retain(|_, v| !blank(v));
            }
            json!({ "record_id": r[key], "record": r })
        }).collect();
        Ok(Ok(json!({ "attribute": a.json(), "empty": n, "records": records, "measured": true, "n_considered": considered,
            "next": format!("work out {} for each, then PUT /api/crm/records/<record_id>/values {{\"{}\": ...}}", a.title, a.slug) })))
    }).await
}

// ---- records ----------------------------------------------------------------------------

/// A record's attributes with their values, who set them and when.
fn attr_values(conn: &Connection, target: &str, id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut now: HashMap<String, (String, i64, String)> = HashMap::new();
    let mut st = conn.prepare("SELECT attribute_id, value, active_from, by FROM crm_values WHERE record_id=?1 AND active_until IS NULL")?;
    for r in st.query_map([id], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))? {
        let (k, v) = r?;
        now.insert(k, v);
    }
    Ok(attrs(conn, target)?.iter().map(|a| {
        let mut j = a.json();
        let v = now.get(&a.id);
        j["value"] = v.and_then(|v| serde_json::from_str(&v.0).ok()).unwrap_or(Value::Null);
        j["since"] = json!(v.map(|v| v.1));
        j["by"] = json!(v.map(|v| v.2.clone()));
        j
    }).collect())
}

pub(crate) fn record(conn: &Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    let Some((target, rec)) = target_of(conn, id) else { return Ok(None) };
    let mut lists = Vec::new();
    if rec == id {
        let mine: Vec<(String, String, String, i64)> = conn
            .prepare("SELECT e.id, l.id, l.name, e.created FROM crm_entries e JOIN crm_lists l ON l.id=e.list_id AND l.deleted IS NULL WHERE e.record_id=?1 AND e.deleted IS NULL ORDER BY e.created")?
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (eid, lid, name, at) in mine {
            lists.push(json!({ "entry_id": eid, "list_id": lid, "list": name, "added": at, "attributes": attr_values(conn, &lid, &eid)? }));
        }
    }
    let mut link = Link::default();
    match target.as_str() {
        "person" => link = connections(conn, Some(id))?.remove(id).unwrap_or_default(),
        "company" => {
            let people: Vec<String> = conn.prepare("SELECT id FROM crm_contacts WHERE account_id=?1 AND deleted IS NULL")?.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            for p in people {
                if let Some(l) = connections(conn, Some(&p))?.get(&p) {
                    link.join(l);
                }
            }
        }
        _ => {}
    }
    let mut c = Map::new();
    if matches!(target.as_str(), "person" | "company") {
        link.fill(&mut c);
    }
    Ok(Some(json!({ "id": id, "target": target, "record_id": rec, "attributes": attr_values(conn, &target, id)?, "lists": lists,
        "seen": super::crm_hub::identities(conn, id)?, "about": conn.query_row("SELECT json_extract(external,'$.about') FROM crm_accounts WHERE id=?1 AND json_valid(external)", [id], |r| r.get::<_, Option<String>>(0)).ok().flatten(),
        "connection": if c.is_empty() { Value::Null } else { Value::Object(c) } })))
}

async fn record_route(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    read(&state, move |c| Ok(record(c, &id)?.ok_or_else(|| missing("record")))).await
}

async fn values_route(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let by = source_of(&json!({}), &headers);
    let Some(mut values) = body.as_object().cloned() else { return (StatusCode::BAD_REQUEST, Json(json!({ "error": "send {slug: value}" }))).into_response() };
    if let Err(r) = verify_addresses(&state, AddrTarget::Record(id.clone()), &mut values).await {
        return r;
    }
    done(write(&state, move |c| Ok(set_values(c, &id, &values, &by)?.map(|changed| (json!({ "ok": true, "changed": changed }), "crm_value", id.clone())))).await)
}

enum AddrTarget {
    Record(String),
    Object(String),
}

/// Check every address-typed value in `values` against the Census geocoder,
/// replacing each with its checked form (crm_address.rs). Err is the response
/// to send: 400 with the reason an address was refused.
async fn verify_addresses(state: &AppState, target: AddrTarget, values: &mut Map<String, Value>) -> Result<(), Response> {
    let store = state.store.clone();
    let types = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<(String, String, String, bool)>> {
        let conn = store.read()?;
        let object = match target {
            AddrTarget::Record(id) => match target_of(&conn, &id) { Some((t, _)) => t, None => return Ok(vec![]) },
            AddrTarget::Object(o) => o,
        };
        Ok(attrs(&conn, &object)?.into_iter().map(|a| (a.slug, a.id, a.ty, a.multi)).collect())
    })
    .await;
    let types = match types {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => return Err(internal(e)),
        Err(e) => return Err(internal(anyhow::anyhow!(e))),
    };
    if !types.iter().any(|(_, _, ty, _)| ty == "address") {
        return Ok(());
    }
    super::crm_address::verify_values(values, &types)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({ "error": e, "code": "address_unverified" }))).into_response())
}

async fn history_route(State(state): State<AppState>, Path(id): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let slug = q.get("attribute").cloned().unwrap_or_default();
    read(&state, move |c| {
        if target_of(c, &id).is_none() {
            return Ok(Err(missing("record")));
        }
        let mut rows = query_rows_json(c,
            "SELECT a.slug, a.title, v.value, v.active_from, v.active_until, v.by FROM crm_values v JOIN crm_attributes a ON a.id=v.attribute_id \
             WHERE v.record_id=?1 AND (?2='' OR a.slug=?2) ORDER BY v.id DESC LIMIT 500", &[&id as &dyn rusqlite::ToSql, &slug])?;
        for r in rows.iter_mut() {
            let v: Value = serde_json::from_str(r["value"].as_str().unwrap_or("null")).unwrap_or(Value::Null);
            r["value"] = v;
        }
        Ok(Ok(json!({ "id": id, "history": rows, "measured": true, "n_considered": rows.len() })))
    }).await
}

// ---- assert ------------------------------------------------------------------------------

/// Create or update by a matching field, through the routes that already create
/// and update, so their checks (one person per email, a stage's rules) hold.
async fn assert_route(State(state): State<AppState>, headers: HeaderMap, Path(object): Path<String>, Json(body): Json<Value>) -> Response {
    let refuse = |m: String| (StatusCode::BAD_REQUEST, Json(json!({ "error": m }))).into_response();
    let by_field = text(&body, "match");
    let Some(values) = body.get("values").and_then(Value::as_object).cloned() else { return refuse("send {match, values: {...}}".into()) };
    let cols: &[&str] = match object.as_str() {
        "person" => &["email", "linkedin", "name"],
        "company" => &["domain", "name", "linkedin"],
        "deal" => &["title"],
        _ => return refuse(format!("object is one of {}", OBJECTS.join(", "))),
    };
    let mut values = values;
    if let Err(r) = verify_addresses(&state, AddrTarget::Object(object.clone()), &mut values).await {
        return r;
    }
    let key = values.get(&by_field).map(plain).unwrap_or_default().trim().to_string();
    if key.is_empty() {
        return refuse(format!("values has nothing under match {by_field:?}"));
    }
    let key = if object == "company" && by_field == "domain" { super::crm_accounts::norm_domain(&key) } else { key };
    // Split what the object's own columns hold from its custom attributes,
    // check the custom ones, and find who matches: all before anything is written.
    let (obj, vals, col) = (object.clone(), values.clone(), by_field.clone());
    let store = state.store.clone();
    let found = tokio::task::spawn_blocking(move || -> anyhow::Result<Result<Matched, Refused>> {
        let conn = store.read()?;
        let known = attrs(&conn, &obj)?;
        let (mut own, mut custom) = (Map::new(), Map::new());
        for (k, v) in vals {
            match known.iter().find(|a| a.slug == k) {
                Some(a) => {
                    if let Err(e) = check(&conn, a, &v) {
                        return Ok(Err(bad(e)));
                    }
                    custom.insert(k, v);
                }
                None => { own.insert(k, v); }
            }
        }
        let table = match obj.as_str() { "person" => "crm_contacts", "company" => "crm_accounts", _ => "crm_deals" };
        let ids: Vec<String> = if cols.contains(&col.as_str()) {
            conn.prepare(&format!("SELECT id FROM {table} WHERE lower(trim({col}))=lower(?1) AND deleted IS NULL ORDER BY id LIMIT 6"))?.query_map([&key], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        } else if let Some(a) = known.iter().find(|a| a.slug == col) {
            let want = match check(&conn, a, &json!(key)) { Ok(Some(v)) => v.to_string(), Ok(None) => String::new(), Err(e) => return Ok(Err(bad(e))) };
            conn.prepare(&format!("SELECT v.record_id FROM crm_values v JOIN {table} t ON t.id=v.record_id AND t.deleted IS NULL WHERE v.attribute_id=?1 AND v.active_until IS NULL AND v.value=?2 LIMIT 6"))?
                .query_map([&a.id, &want], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        } else {
            return Ok(Err(bad(format!("match is one of {} or a custom attribute", cols.join(", ")))));
        };
        Ok(Ok((ids, own, custom)))
    }).await;
    let (ids, own, custom) = match found {
        Ok(Ok(Ok(x))) => x,
        Ok(Ok(Err((s, b)))) => return (s, Json(b)).into_response(),
        Ok(Err(e)) => return internal(e),
        Err(e) => return internal(anyhow::anyhow!(e)),
    };
    if ids.len() > 1 {
        tracing::info!(target: "amux::crm", object = %object, by = %by_field, measured = true, n_considered = ids.len(), verdict = "crm_assert_ambiguous", "several records match; nothing was written");
        return (StatusCode::CONFLICT, Json(json!({ "error": format!("{} records match on {by_field}; nothing was written", ids.len()), "code": "multiple_match_results", "ids": ids }))).into_response();
    }
    let created = ids.is_empty();
    let own = Json(Value::Object(own));
    let r = match (object.as_str(), ids.first()) {
        ("person", None) => super::crm::create_contact(State(state.clone()), headers.clone(), own).await,
        ("person", Some(id)) => super::crm::patch_contact(State(state.clone()), Path(id.clone()), own).await,
        ("company", None) => super::crm_accounts::create_account(State(state.clone()), headers.clone(), own).await,
        ("company", Some(id)) => super::crm_accounts::patch_account(State(state.clone()), Path(id.clone()), own).await,
        (_, None) => super::crm_accounts::create_deal(State(state.clone()), headers.clone(), own).await,
        (_, Some(id)) => super::crm_accounts::patch_deal(State(state.clone()), headers.clone(), Path(id.clone()), own).await,
    };
    if !r.status().is_success() {
        return r;
    }
    let id = match ids.into_iter().next() {
        Some(id) => id,
        None => {
            let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap_or_default();
            text(&serde_json::from_slice(&b).unwrap_or(Value::Null), "id")
        }
    };
    if !custom.is_empty() {
        let (rid, by) = (id.clone(), source_of(&json!({}), &headers));
        if let Err(e) = write(&state, move |c| Ok(set_values(c, &rid, &custom, &by)?.map(|_| ((), "crm_value", rid.clone())))).await {
            return e;
        }
    }
    tracing::info!(target: "amux::crm", record = %id, created, by = %by_field, measured = true, n_considered = 1, verdict = "crm_record_asserted", "a record was created or updated by its matching field");
    (if created { StatusCode::CREATED } else { StatusCode::OK }, Json(json!({ "id": id, "result": if created { "created" } else { "updated" } }))).into_response()
}

// ---- lists --------------------------------------------------------------------------------

async fn list_lists(State(state): State<AppState>) -> Response {
    read(&state, |c| Ok(Ok(json!(query_rows_json(c,
        "SELECT l.*, (SELECT COUNT(*) FROM crm_entries e WHERE e.list_id=l.id AND e.deleted IS NULL) AS entries FROM crm_lists l WHERE l.deleted IS NULL ORDER BY l.name COLLATE NOCASE", &[])?)))).await
}

/// `stages` gives the list its status attribute, which is what a kanban shows.
async fn create_list(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let by = source_of(&json!({}), &headers);
    let r = write(&state, move |c| {
        let (name, object) = (text(&body, "name"), text(&body, "object"));
        if name.is_empty() || !OBJECTS.contains(&object.as_str()) {
            return Ok(Err(bad(format!("name it, and object is one of {}", OBJECTS.join(", ")))));
        }
        if let Err(e) = options_of(body.get("stages")) {
            return Ok(Err(bad(e)));
        }
        let id = next_issue_id(c, "LIST")?;
        c.execute("INSERT INTO crm_lists (id,name,object,description,source,created,updated) VALUES (?1,?2,?3,?4,?5,?6,?6)",
            rusqlite::params![&id, &name, &object, text(&body, "description"), &by, now_secs()])?;
        let mut stage = Value::Null;
        if body.get("stages").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
            // A deal and a custom field may already be called stage.
            for title in ["Stage", "List stage", "Pipeline stage"] {
                if let Ok(a) = new_attribute(c, &json!({ "target": id, "title": title, "type": "status", "options": body["stages"] }), &by)? {
                    stage = json!(a.slug);
                    break;
                }
            }
        }
        Ok(Ok((json!({ "id": id, "name": name, "object": object, "stage": stage }), "crm_list", id)))
    }).await;
    match r {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => e,
    }
}

async fn patch_list(State(state): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    done(write(&state, move |c| {
        let s = |k: &str| body.get(k).and_then(Value::as_str).map(|s| s.trim().to_string());
        let n = c.execute("UPDATE crm_lists SET name=COALESCE(NULLIF(?2,''),name), description=COALESCE(?3,description), updated=?4 WHERE id=?1 AND deleted IS NULL",
            rusqlite::params![&id, s("name"), s("description"), now_secs()])?;
        Ok(if n == 0 { Err(missing("list")) } else { Ok((json!({ "ok": true }), "crm_list", id.clone())) })
    }).await)
}

/// The list and its views go; the records in it, and its entries' values, stay.
async fn delete_list(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    done(write(&state, move |c| {
        let now = now_secs();
        let n = c.execute("UPDATE crm_lists SET deleted=?2, updated=?2 WHERE id=?1 AND deleted IS NULL", rusqlite::params![&id, now])?;
        if n == 0 {
            return Ok(Err(missing("list")));
        }
        c.execute("UPDATE crm_views SET deleted=?2 WHERE target=?1 AND deleted IS NULL", rusqlite::params![&id, now])?;
        Ok(Ok((json!({ "ok": true }), "crm_list", id.clone())))
    }).await)
}

async fn add_entries(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>, Json(mut body): Json<Value>) -> Response {
    let by = source_of(&json!({}), &headers);
    // A list's own address attributes go through the geocoder like a record's:
    // check_one accepts only the stored shape, and only verify_values makes it.
    if let Some(values) = body.get_mut("values").and_then(Value::as_object_mut) {
        if let Err(r) = verify_addresses(&state, AddrTarget::Object(id.clone()), values).await {
            return r;
        }
    }
    done(write(&state, move |c| {
        let Some(object) = object_of(c, &id).filter(|_| !OBJECTS.contains(&id.as_str())) else { return Ok(Err(missing("list"))) };
        let ids: Vec<String> = body.get("record_ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
        if ids.is_empty() {
            return Ok(Err(bad("send record_ids")));
        }
        let again = body.get("again").and_then(Value::as_bool).unwrap_or(false);
        let own = attrs(c, &id)?;
        // A new entry starts at the first stage unless it is given one.
        let mut values = body.get("values").and_then(Value::as_object).cloned().unwrap_or_default();
        for a in own.iter().filter(|a| a.ty == "status") {
            if !values.contains_key(&a.slug) {
                if let Some(first) = a.options.first() {
                    values.insert(a.slug.clone(), first["title"].clone());
                }
            }
        }
        for (k, v) in &values {
            let e = match own.iter().find(|a| &a.slug == k) { Some(a) => check(c, a, v).err(), None => Some(format!("the list has no attribute {k:?}")) };
            if let Some(e) = e {
                return Ok(Err(bad(e)));
            }
        }
        let (mut added, mut skipped) = (Vec::new(), Vec::new());
        for r in ids {
            if target_of(c, &r).is_none_or(|(t, _)| t != object) {
                skipped.push(json!({ "record_id": r, "why": format!("not a live {object}") }));
                continue;
            }
            let there = c.query_row("SELECT id FROM crm_entries WHERE list_id=?1 AND record_id=?2 AND deleted IS NULL LIMIT 1", [&id, &r], |x| x.get::<_, String>(0)).ok();
            if let Some(e) = there.filter(|_| !again) {
                skipped.push(json!({ "record_id": r, "entry_id": e, "why": "already in the list" }));
                continue;
            }
            let eid = next_issue_id(c, "ENT")?;
            c.execute("INSERT INTO crm_entries (id,list_id,record_id,source,created,updated) VALUES (?1,?2,?3,?4,?5,?5)", rusqlite::params![&eid, &id, &r, &by, now_secs()])?;
            if let Err(e) = set_values(c, &eid, &values, &by)? {
                return Ok(Err(e));
            }
            added.push(json!({ "record_id": r, "entry_id": eid }));
        }
        tracing::info!(target: "amux::crm", list = %id, added = added.len(), skipped = skipped.len(), measured = true, n_considered = added.len() + skipped.len(),
            verdict = "crm_list_entries_added", "records were put in a list");
        Ok(Ok((json!({ "ok": true, "added": added, "skipped": skipped }), "crm_list", id.clone())))
    }).await)
}

async fn delete_entry(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    done(write(&state, move |c| {
        let n = c.execute("UPDATE crm_entries SET deleted=?2, updated=?2 WHERE id=?1 AND deleted IS NULL", rusqlite::params![&id, now_secs()])?;
        Ok(if n == 0 { Err(missing("entry")) } else { Ok((json!({ "ok": true }), "crm_list", id.clone())) })
    }).await)
}

// ---- views --------------------------------------------------------------------------------

fn view_rows(conn: &Connection, id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut rows = query_rows_json(conn, "SELECT * FROM crm_views WHERE deleted IS NULL AND (?1='' OR id=?1) ORDER BY name COLLATE NOCASE", &[&id as &dyn rusqlite::ToSql])?;
    for r in rows.iter_mut() {
        let q: Value = serde_json::from_str(r["query"].as_str().unwrap_or("{}")).unwrap_or_else(|_| json!({}));
        r["query"] = q;
        r["object"] = json!(object_of(conn, r["target"].as_str().unwrap_or("")));
    }
    Ok(rows)
}

async fn list_views(State(state): State<AppState>) -> Response {
    read(&state, |c| Ok(Ok(json!(view_rows(c, "")?)))).await
}

fn query_of(body: &Value) -> Value {
    let mut q = json!({});
    for k in ["filter", "sorts", "columns", "group_by", "calculations"] {
        if let Some(v) = body.get("query").and_then(|q| q.get(k)).filter(|v| !v.is_null()) {
            q[k] = v.clone();
        }
    }
    q
}

/// A kanban needs columns to sort records into: a field with one value each.
fn view_error(conn: &Connection, target: &str, layout: &str, q: &Value) -> rusqlite::Result<Option<String>> {
    let Some(object) = object_of(conn, target) else { return Ok(Some(format!("target is one of {} or a list's id", OBJECTS.join(", ")))) };
    if !["table", "kanban"].contains(&layout) {
        return Ok(Some("layout is table or kanban".into()));
    }
    if layout == "kanban" && text(q, "group_by").is_empty() {
        return Ok(Some("a kanban needs group_by, a status or select field".into()));
    }
    query_error(conn, target, &object, q)
}

async fn create_view(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let by = source_of(&json!({}), &headers);
    let r = write(&state, move |c| {
        let (name, target, mut layout, q) = (text(&body, "name"), text(&body, "target"), text(&body, "layout"), query_of(&body));
        if layout.is_empty() {
            layout = "table".into();
        }
        if name.is_empty() {
            return Ok(Err(bad("name the view")));
        }
        if let Some(e) = view_error(c, &target, &layout, &q)? {
            return Ok(Err(bad(e)));
        }
        let id = next_issue_id(c, "VIEW")?;
        c.execute("INSERT INTO crm_views (id,name,target,layout,query,source,created,updated) VALUES (?1,?2,?3,?4,?5,?6,?7,?7)",
            rusqlite::params![&id, &name, &target, &layout, q.to_string(), &by, now_secs()])?;
        Ok(Ok((view_rows(c, &id)?.pop().unwrap_or(Value::Null), "crm_view", id)))
    }).await;
    match r {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => e,
    }
}

async fn patch_view(State(state): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    done(write(&state, move |c| {
        let Some(v) = view_rows(c, &id)?.pop() else { return Ok(Err(missing("view"))) };
        let or = |k: &str| { let s = text(&body, k); if s.is_empty() { text(&v, k) } else { s } };
        let q = if body.get("query").is_some() { query_of(&body) } else { v["query"].clone() };
        let (name, layout) = (or("name"), or("layout"));
        if let Some(e) = view_error(c, &text(&v, "target"), &layout, &q)? {
            return Ok(Err(bad(e)));
        }
        c.execute("UPDATE crm_views SET name=?2, layout=?3, query=?4, updated=?5 WHERE id=?1", rusqlite::params![&id, name, layout, q.to_string(), now_secs()])?;
        Ok(Ok((view_rows(c, &id)?.pop().unwrap_or(Value::Null), "crm_view", id.clone())))
    }).await)
}

async fn delete_view(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    done(write(&state, move |c| {
        let n = c.execute("UPDATE crm_views SET deleted=?2, updated=?2 WHERE id=?1 AND deleted IS NULL", rusqlite::params![&id, now_secs()])?;
        Ok(if n == 0 { Err(missing("view")) } else { Ok((json!({ "ok": true }), "crm_view", id.clone())) })
    }).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn db() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        crate::db::migrate::apply_all(&mut c).unwrap();
        c
    }

    fn person(c: &Connection, id: &str, name: &str, grade: &str) {
        c.execute("INSERT INTO crm_contacts (id,name,company,icp_grade,created,updated) VALUES (?1,?2,'Acme',?3,1,1)", [id, name, grade]).unwrap();
    }

    fn days_ago(n: i64) -> String {
        (chrono::Local::now().date_naive() - chrono::Duration::days(n)).format("%Y-%m-%d").to_string()
    }

    fn talk(c: &Connection, id: &str, kind: &str, dir: &str, ago: i64, subject: &str) {
        c.execute("INSERT INTO crm_interactions (id,contact_id,date,type,notes,created,updated,direction,subject) VALUES (?1,?2,?3,?4,'',1,1,?5,?6)",
            [&ulid::Ulid::new().to_string(), id, &days_ago(ago), kind, dir, subject]).unwrap();
    }

    fn make(c: &Connection, body: Value) -> Attr {
        new_attribute(c, &body, "owner").unwrap().unwrap()
    }

    fn ids(c: &Connection, q: Value) -> Vec<String> {
        run(c, &q).unwrap().unwrap()["rows"].as_array().unwrap().iter().map(|r| text(r, "id")).collect()
    }

    #[test]
    fn a_value_is_typed_keeps_what_it_replaced_and_is_all_or_nothing() {
        let c = db();
        person(&c, "PPL-1", "Ada", "A");
        make(&c, json!({ "target": "person", "title": "Budget (USD)", "type": "currency" }));
        make(&c, json!({ "target": "person", "title": "Tier", "type": "select", "options": ["Gold", "Silver"] }));
        let set = |v: Value| set_values(&c, "PPL-1", v.as_object().unwrap(), "worker:t").unwrap();
        assert_eq!(set(json!({ "budget_usd": "$12,500", "tier": "gold" })).unwrap().len(), 2);
        // The same value again is no change, so it makes no history.
        assert!(set(json!({ "budget_usd": 12500 })).unwrap().is_empty());
        // One bad value and nothing is written, the good one included.
        let e = set(json!({ "budget_usd": 1, "tier": "Bronze" })).unwrap_err();
        assert!(text(&e.1, "error").contains("Gold, Silver"), "{:?}", e.1);
        assert_eq!(value_text(&c, "person", "budget_usd", "PPL-1"), "12500");
        set(json!({ "tier": "Silver" })).unwrap();
        set(json!({ "tier": null })).unwrap();
        let past: Vec<(String, Option<i64>)> = c.prepare("SELECT value, active_until FROM crm_values v JOIN crm_attributes a ON a.id=v.attribute_id WHERE slug='tier' ORDER BY v.id").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(past.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), ["\"Gold\"", "\"Silver\""]);
        assert!(past.iter().all(|p| p.1.is_some()), "a cleared value is history, not gone");
        // A field the record already has cannot be shadowed.
        assert_eq!(new_attribute(&c, &json!({ "target": "person", "title": "Email", "type": "text" }), "owner").unwrap().unwrap_err().0, StatusCode::CONFLICT);
    }

    #[test]
    fn a_connection_is_strong_when_they_answer_and_never_from_our_mail_alone() {
        let c = db();
        for (id, n) in [("PPL-1", "Met"), ("PPL-2", "Ignored"), ("PPL-3", "Nobody"), ("PPL-4", "Away")] {
            person(&c, id, n, "");
        }
        for d in [1, 5, 9] {
            talk(&c, "PPL-1", "meeting", "", d, "");
        }
        talk(&c, "PPL-1", "meeting", "", -4, "");
        for d in 0..60 {
            talk(&c, "PPL-2", "email", "out", d, "");
        }
        talk(&c, "PPL-4", "email", "in", 1, "Automatic reply: away");
        talk(&c, "PPL-4", "note", "", 0, "");
        let l = connections(&c, None).unwrap();
        assert_eq!(l["PPL-1"].level(), "Strong");
        assert_eq!(l["PPL-1"].next, days_ago(-4));
        assert_eq!(l["PPL-1"].last, days_ago(1), "a meeting still to come is not the last one");
        assert_eq!(l["PPL-2"].level(), "Weak");
        assert_eq!((l["PPL-4"].level(), l["PPL-4"].heard.as_str()), ("Very weak", ""), "an autoreply is not them writing");
        assert_eq!(Link::default().level(), "No connection");
        // It is a field like any other: filter and sort by it.
        assert_eq!(ids(&c, json!({ "target": "person", "sorts": [{ "field": "connection", "direction": "desc" }] })), ["PPL-1", "PPL-2", "PPL-4", "PPL-3"], "sixty unanswered emails do not outrank three meetings");
        assert_eq!(ids(&c, json!({ "target": "person", "filter": { "field": "connection", "op": "eq", "value": "No connection" } })), ["PPL-3"]);
    }

    #[test]
    fn filters_nest_and_a_wrong_field_is_an_error_not_an_empty_answer() {
        let c = db();
        person(&c, "PPL-1", "Ada", "A");
        person(&c, "PPL-2", "Bo", "B");
        person(&c, "PPL-3", "Cy", "A");
        talk(&c, "PPL-1", "call", "", 3, "");
        talk(&c, "PPL-2", "call", "", 40, "");
        c.execute("INSERT INTO crm_tags (contact_id, tag) VALUES ('PPL-3','nab')", []).unwrap();
        let q = |f: Value| ids(&c, json!({ "target": "person", "filter": f, "sorts": [{ "field": "name" }] }));
        assert_eq!(q(json!({ "and": [{ "field": "icp_grade", "op": "eq", "value": "a" }, { "not": { "field": "tags", "op": "contains", "value": "NAB" } }] })), ["PPL-1"]);
        assert_eq!(q(json!({ "or": [{ "field": "tags", "op": "eq", "value": "nab" }, { "field": "last_interaction", "op": "within_days", "value": 7 }] })), ["PPL-1", "PPL-3"]);
        // Never spoken to counts as gone quiet.
        assert_eq!(q(json!({ "field": "last_interaction", "op": "older_than_days", "value": 30 })), ["PPL-2", "PPL-3"]);
        assert_eq!(q(json!({ "field": "unsubscribed", "op": "eq", "value": false })).len(), 3);
        for (f, want) in [(json!({ "field": "grade", "op": "eq", "value": "A" }), "grade"), (json!({ "field": "name", "op": "like", "value": "A" }), "like"),
            (json!({ "and": [{ "field": "name", "op": "eq" }] }), "missing")] {
            let e = run(&c, &json!({ "target": "person", "filter": f })).unwrap().unwrap_err();
            assert!(e.0 == StatusCode::BAD_REQUEST && text(&e.1, "error").contains(want), "{:?}", e.1);
        }
    }

    async fn call(app: &Router, m: &str, p: &str, b: Value) -> (StatusCode, Value) {
        let r = Request::builder().method(m).uri(p).header("content-type", "application/json").header("x-amux-session", "t");
        let res = app.clone().oneshot(r.body(if b.is_null() { Body::empty() } else { Body::from(b.to_string()) }).unwrap()).await.unwrap();
        let s = res.status();
        (s, serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap()).unwrap_or(Value::Null))
    }

    fn app() -> (Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState {
            store: Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap()),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        (routes().merge(super::super::crm::routes()).with_state(state), dir)
    }

    #[tokio::test]
    async fn a_list_is_a_pipeline_a_view_reads_it_and_its_people_can_be_enrolled() {
        let (app, _d) = app();
        let mut who = Vec::new();
        for n in ["Ada Li", "Bo Ray"] {
            who.push(text(&call(&app, "POST", "/contacts", json!({ "name": n })).await.1, "id"));
        }
        let (s, l) = call(&app, "POST", "/lists", json!({ "name": "Design partners", "object": "person", "stages": [{ "title": "Asked", "target_days": 7 }, "Agreed"] })).await;
        assert_eq!(s, StatusCode::CREATED, "{l}");
        let lid = text(&l, "id");
        let add = format!("/lists/{lid}/entries");
        let (_, r) = call(&app, "POST", &add, json!({ "record_ids": [who[0], who[1], "PPL-999"] })).await;
        assert_eq!((r["added"].as_array().unwrap().len(), r["skipped"].as_array().unwrap().len()), (2, 1), "{r}");
        let e0 = text(&r["added"][0], "entry_id");
        // Twice is refused unless asked for; then the same person is in it twice.
        assert_eq!(call(&app, "POST", &add, json!({ "record_ids": [who[0]] })).await.1["added"], json!([]));
        assert_eq!(call(&app, "POST", &add, json!({ "record_ids": [who[0]], "again": true })).await.1["added"].as_array().unwrap().len(), 1);
        assert_eq!(call(&app, "PUT", &format!("/records/{e0}/values"), json!({ "stage": "agreed" })).await.0, StatusCode::OK);
        let (s, v) = call(&app, "POST", "/views", json!({ "name": "Board", "target": lid, "layout": "kanban", "query": { "group_by": "stage" } })).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        let (_, q) = call(&app, "POST", "/query", json!({ "view": v["id"] })).await;
        assert_eq!(q["total"], json!(3));
        assert_eq!(q["groups"], json!([{ "value": "Agreed", "count": 1 }, { "value": "Asked", "count": 2 }]), "{q}");
        assert!(q["rows"].as_array().unwrap().iter().all(|r| r["stage.since"].is_string() && r["name"].is_string()));
        // A kanban with nothing to sort into, and a stage still in use, are refused.
        assert_eq!(call(&app, "POST", "/views", json!({ "name": "x", "target": lid, "layout": "kanban" })).await.0, StatusCode::BAD_REQUEST);
        let (_, at) = call(&app, "GET", &format!("/attributes?target={lid}"), Value::Null).await;
        let stage = at["attributes"].as_array().unwrap().iter().find(|a| a["slug"] == "stage").unwrap()["id"].as_str().unwrap().to_string();
        assert_eq!(call(&app, "PATCH", &format!("/attributes/{stage}"), json!({ "options": ["Asked"] })).await.0, StatusCode::CONFLICT);
        assert_eq!(call(&app, "PATCH", &format!("/attributes/{stage}"), json!({ "options": ["Asked", "Signed"], "renames": { "Agreed": "Signed" } })).await.0, StatusCode::OK);
        let (_, rec) = call(&app, "GET", &format!("/records/{}", who[0]), Value::Null).await;
        assert_eq!(rec["lists"][0]["attributes"][0]["value"], json!("Signed"), "{rec}");
        // Deleting the list takes its views and leaves the people.
        assert_eq!(call(&app, "DELETE", &format!("/lists/{lid}"), Value::Null).await.0, StatusCode::OK);
        assert_eq!(call(&app, "GET", "/views", Value::Null).await.1, json!([]));
        assert_eq!(call(&app, "GET", &format!("/contacts/{}", who[0]), Value::Null).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn assert_makes_once_updates_after_and_writes_nothing_when_unsure() {
        let (app, _d) = app();
        call(&app, "POST", "/attributes", json!({ "target": "person", "title": "Tier", "type": "select", "options": ["Gold"], "ai_prompt": "Gold when they pay" })).await;
        let v = json!({ "match": "email", "values": { "name": "Ada", "email": "Ada@acme.io", "tier": "gold" } });
        let (s, a) = call(&app, "PUT", "/assert/person", v.clone()).await;
        assert_eq!((s, text(&a, "result").as_str()), (StatusCode::CREATED, "created"), "{a}");
        let (s, b) = call(&app, "PUT", "/assert/person", json!({ "match": "email", "values": { "email": "ada@ACME.io", "role": "CTO" } })).await;
        assert_eq!((s, b["id"].clone()), (StatusCode::OK, a["id"].clone()), "{b}");
        // A bad custom value stops it before the person is made.
        assert_eq!(call(&app, "PUT", "/assert/person", json!({ "match": "email", "values": { "name": "Z", "email": "z@z.io", "tier": "Tin" } })).await.0, StatusCode::BAD_REQUEST);
        call(&app, "POST", "/contacts", json!({ "name": "Ada" })).await;
        let (s, m) = call(&app, "PUT", "/assert/person", json!({ "match": "name", "values": { "name": "ada", "role": "x" } })).await;
        assert_eq!((s, m["ids"].as_array().unwrap().len()), (StatusCode::CONFLICT, 2), "{m}");
        let (_, all) = call(&app, "POST", "/query", json!({ "target": "person" })).await;
        assert_eq!(all["total"], json!(2), "z was never made");
        // The AI attribute names who still needs it.
        let (_, at) = call(&app, "GET", "/attributes?target=person", Value::Null).await;
        let id = at["attributes"].as_array().unwrap().iter().find(|a| a["slug"] == "tier").unwrap()["id"].as_str().unwrap().to_string();
        let (_, t) = call(&app, "GET", &format!("/attributes/{id}/todo"), Value::Null).await;
        assert_eq!((t["empty"].clone(), t["records"].as_array().unwrap().len()), (json!(1), 1), "{t}");
    }
}
