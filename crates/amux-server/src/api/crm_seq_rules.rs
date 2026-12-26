//! Sequence rules after Apollo (owner, 2026-12-25: "Do the same with Apollo
//! for sequencing"; docs/design/crm-attio-apollo.md). The engine that plans,
//! approves and sends is crm_outbound.rs, crm_seq_approval.rs and crm_sender.rs;
//! this module holds what Apollo has and that engine did not.
//!
//! A/B VARIANTS. An email step may carry `variants: [{key, template}]` beside
//! its own `template`, which is variant A. Each person planned for the step gets
//! the variant fewest people have had, so the split stays even, and each step
//! draws afresh. `off: ["B"]` stops giving one out and keeps its results. The
//! texts are part of the approved version, so changing any asks again.
//!
//! PAUSE A PERSON. `paused_until` on the enrollment holds that person's touches
//! until that day and then lets them go, with nothing to resume. It is read by
//! crm_seq_approval::paused_hold, the one gate every send passes.
//!   - An out-of-office reply that says when they are back pauses them until
//!     the day after. One that names no day changes nothing, as before.
//!   - `rules.account_reply` acts when someone at the same company replies:
//!     `pause` for `account_reply_days` (30), or `stop`. Default `none`.
//!
//! WHO MAY ENTER. `rules.one_per_company` and `rules.skip_active_elsewhere`
//! refuse an enrollment and say which person or sequence is in the way.
//!
//! TEMPLATES. `{role|your team}` is a fallback, `{#if role}as {role}{#else}hello{#endif}`
//! a condition (also `{#if company == "Acme"}`), and `{person.slug}` and
//! `{company.slug}` a custom attribute (crm_model.rs). A custom attribute that is
//! empty with no fallback leaves the text unwritten, for its worker, rather
//! than sending a sentence with a hole in it.
//!
//! Routes (under /api/crm):
//!   POST   /sequences/{id}/people/{contact}/pause {until?, why?}   no date: until resumed
//!   DELETE /sequences/{id}/people/{contact}/pause   only the owner lifts the owner's pause
//!   GET    /sequences/{id}/results   per variant, and what is wrong with the sequence
//!
//! Verdicts: crm_variant_picked, crm_enrollment_paused, crm_enrollment_resumed,
//! crm_paused_until_back, crm_account_reply_applied, crm_enroll_refused_company,
//! crm_enroll_refused_active_elsewhere, crm_template_field_missing.

use super::crm_accounts::{ev, now_secs, source_of};
use super::{internal, AppState};
use crate::db::WriteOutcome;
use amux_core::revision::MutationKind;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/sequences/{id}/people/{contact}/pause", post(pause_route).delete(resume_route))
        .route("/sequences/{id}/results", get(results_route))
}

/// Paused with no day to come back.
pub(crate) const OPEN_ENDED: &str = "9999-12-31";

// ---- templates --------------------------------------------------------------------

static IF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?s)\{#if ([\w.]+)(?:\s*==\s*"([^"]*)")?\}(.*?)(?:\{#else\}(.*?))?\{#endif\}"#).expect("static pattern"));
static FALLBACK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{([\w.]+)\|([^{}]*)\}").expect("static pattern"));
static CUSTOM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{((?:person|company)\.\w+)\}").expect("static pattern"));

/// Fields a condition or a fallback can name, beside person.* and company.*.
const FIELDS: &[&str] = &["first_name", "name", "company", "role", "signal", "deal", "next_step", "asset_url"];

/// Conditions and fallbacks worked out with `get`; plain `{field}`s are left.
pub(crate) fn resolve(t: &str, get: &dyn Fn(&str) -> String) -> String {
    if !t.contains("{#if") && !t.contains('|') {
        return t.to_string();
    }
    let t = IF.replace_all(t, |c: &regex::Captures<'_>| {
        let v = get(&c[1]);
        let yes = match c.get(2) {
            Some(want) => v.trim().eq_ignore_ascii_case(want.as_str().trim()),
            None => !v.trim().is_empty(),
        };
        if yes { c[3].to_string() } else { c.get(4).map(|m| m.as_str().to_string()).unwrap_or_default() }
    });
    FALLBACK.replace_all(&t, |c: &regex::Captures<'_>| {
        let v = get(&c[1]);
        if v.trim().is_empty() { c[2].trim().to_string() } else { v }
    }).into_owned()
}

/// `{person.slug}` and `{company.slug}` filled in.
pub(crate) fn fill_custom(t: &str, get: &dyn Fn(&str) -> String) -> String {
    if t.contains("{person.") || t.contains("{company.") { CUSTOM.replace_all(t, |c: &regex::Captures<'_>| get(&c[1])).into_owned() } else { t.to_string() }
}

/// The custom fields a resolved template still names.
pub(crate) fn custom_fields(t: &str) -> Vec<String> {
    CUSTOM.captures_iter(t).map(|c| c[1].to_string()).collect()
}

/// Why a template would not fill as its writer meant, if it would not.
pub(crate) fn template_error(t: &str) -> Option<String> {
    let known = |f: &str| FIELDS.contains(&f) || f.strip_prefix("person.").or_else(|| f.strip_prefix("company.")).is_some_and(|s| !s.is_empty());
    for c in IF.captures_iter(t).chain(FALLBACK.captures_iter(t)) {
        if !known(&c[1]) {
            return Some(format!("{{{}}} cannot have a condition or fallback; use one of {}, person.<attribute> or company.<attribute>", &c[1], FIELDS.join(", ")));
        }
    }
    if IF.captures_iter(t).any(|c| c[3].contains("{#if") || c.get(4).is_some_and(|m| m.as_str().contains("{#if"))) {
        return Some("a condition cannot hold another condition".into());
    }
    let left = IF.replace_all(t, "");
    ["{#if", "{#else}", "{#endif}"].iter().any(|k| left.contains(k)).then(|| "write a condition as {#if field}...{#else}...{#endif}".into())
}

// ---- variants ----------------------------------------------------------------------

/// A step's texts by key: A is its own template.
pub(crate) fn variants(step: &Value) -> Vec<(String, String)> {
    let more = step.get("variants").and_then(Value::as_array).cloned().unwrap_or_default();
    if more.is_empty() {
        return vec![];
    }
    let t = |v: &Value| v.get("template").and_then(Value::as_str).unwrap_or("").to_string();
    std::iter::once(("A".to_string(), t(step))).chain(more.iter().map(|v| (v["key"].as_str().unwrap_or("").to_string(), t(v)))).collect()
}

fn is_off(step: &Value, key: &str) -> bool {
    step.get("off").and_then(Value::as_array).is_some_and(|a| a.iter().any(|k| k == key))
}

/// The text of variant `key`, or the step's own.
pub(crate) fn template_of(step: &Value, key: &str) -> String {
    variants(step).into_iter().find(|v| v.0 == key).map(|v| v.1).unwrap_or_else(|| step.get("template").and_then(Value::as_str).unwrap_or("").to_string())
}

/// Check a step's variants, and give each one with no key the next letter.
/// `used` holds letters with results on this step, so a new text never takes over
/// an old one's numbers.
pub(crate) fn settle_variants(step: &mut Value, n: usize, used: &HashSet<String>) -> Result<(), String> {
    let list = match step.get("variants") {
        None => return Ok(()),
        Some(Value::Array(a)) if a.is_empty() => {
            if let Some(o) = step.as_object_mut() {
                o.remove("variants");
                o.remove("off");
            }
            return Ok(());
        }
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return Err(format!("step {n}: variants is a list of {{template}}")),
    };
    if step["channel"] != "email" {
        return Err(format!("step {n}: only an email step can be A/B tested"));
    }
    if list.len() > 4 {
        return Err(format!("step {n}: at most five texts, A to E"));
    }
    if step.get("template").and_then(Value::as_str).is_none_or(|t| t.trim().is_empty()) {
        return Err(format!("step {n}: variant A is the step's own template; write it first"));
    }
    let mut keys: HashSet<String> = HashSet::from(["A".to_string()]);
    let given: HashSet<String> = list.iter().filter_map(|v| v["key"].as_str().map(str::to_string)).collect();
    let mut out = Vec::new();
    for v in &list {
        let t = v.get("template").and_then(Value::as_str).unwrap_or("");
        if t.trim().is_empty() {
            return Err(format!("step {n}: a variant needs its own text"));
        }
        if let Some(e) = template_error(t) {
            return Err(format!("step {n}: {e}"));
        }
        let key = match v["key"].as_str().filter(|k| !k.is_empty()) {
            Some(k) if k.len() == 1 && k.as_bytes()[0].is_ascii_uppercase() => k.to_string(),
            Some(k) => return Err(format!("step {n}: variant key {k:?} is one capital letter")),
            None => ('B'..='Z').map(|c| c.to_string()).find(|k| !keys.contains(k) && !given.contains(k) && !used.contains(k))
                .ok_or_else(|| format!("step {n}: no letter left for another variant"))?,
        };
        if !keys.insert(key.clone()) {
            return Err(format!("step {n}: two variants are called {key}"));
        }
        out.push(json!({ "key": key, "template": t }));
    }
    let off: Vec<String> = step.get("off").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter(|k| keys.contains(*k)).map(str::to_string).collect();
    if off.len() >= keys.len() {
        return Err(format!("step {n}: at least one variant stays on"));
    }
    step["variants"] = json!(out);
    if let Some(o) = step.as_object_mut() {
        if off.is_empty() { o.remove("off"); } else { o.insert("off".into(), json!(off)); }
    }
    Ok(())
}

/// [`settle_variants`] over a sequence's steps, reading what each step has sent.
pub(crate) fn settle_steps(conn: &Connection, seq: &str, steps: &str) -> rusqlite::Result<Result<String, String>> {
    let mut v: Vec<Value> = serde_json::from_str(steps).unwrap_or_default();
    for (i, s) in v.iter_mut().enumerate() {
        let used: HashSet<String> = conn.prepare("SELECT DISTINCT variant FROM crm_touches WHERE sequence=?1 AND step=?2 AND variant<>''")?
            .query_map(rusqlite::params![seq, i as i64 + 1], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        if let Err(e) = settle_variants(s, i + 1, &used) {
            return Ok(Err(e));
        }
    }
    Ok(Ok(Value::Array(v).to_string()))
}

/// The variant the next person on this step gets: the one fewest have had.
/// '' when the step is not tested.
pub(crate) fn pick(conn: &Connection, seq: &str, n: usize, step: &Value) -> String {
    let on: Vec<String> = variants(step).into_iter().map(|v| v.0).filter(|k| !is_off(step, k)).collect();
    let had = |k: &str| -> i64 {
        conn.query_row("SELECT COUNT(*) FROM crm_touches WHERE sequence=?1 AND step=?2 AND variant=?3 AND deleted IS NULL AND status NOT IN ('skipped','failed')",
            rusqlite::params![seq, n as i64, k], |r| r.get(0)).unwrap_or(0)
    };
    let Some(k) = on.into_iter().min_by_key(|k| had(k)) else { return String::new() };
    tracing::debug!(target: "amux::crm", sequence = %seq, step = n, variant = %k, verdict = "crm_variant_picked", "an A/B variant was given");
    k
}

// ---- rules -------------------------------------------------------------------------

/// Rules from a request, with every default left out ('' when all are), so a
/// sequence nobody gave rules keeps the version it was approved at.
pub(crate) fn rules_of(v: Option<&Value>) -> Result<Option<String>, String> {
    let Some(v) = v else { return Ok(None) };
    let Some(o) = v.as_object() else { return Err("rules is an object".into()) };
    let mut out = json!({});
    for (k, x) in o {
        match k.as_str() {
            "account_reply" => match x.as_str() {
                Some("none") => {}
                Some(p @ ("pause" | "stop")) => out[k] = json!(p),
                _ => return Err("rules.account_reply is none, pause or stop".into()),
            },
            "account_reply_days" => match x.as_i64().filter(|n| (1..=365).contains(n)) {
                Some(30) => {}
                Some(n) => out[k] = json!(n),
                None => return Err("rules.account_reply_days is 1 to 365".into()),
            },
            "one_per_company" | "skip_active_elsewhere" => match x.as_bool() {
                Some(true) => out[k] = json!(true),
                Some(false) => {}
                None => return Err(format!("rules.{k} is true or false")),
            },
            _ => return Err(format!("no rule {k:?}; there is account_reply, account_reply_days, one_per_company, skip_active_elsewhere")),
        }
    }
    Ok(Some(if out.as_object().is_some_and(|o| o.is_empty()) { String::new() } else { out.to_string() }))
}

pub(crate) fn rules(conn: &Connection, seq: &str) -> Value {
    conn.query_row("SELECT rules FROM crm_sequences WHERE id=?1", [seq], |r| r.get::<_, String>(0)).ok()
        .and_then(|r| serde_json::from_str(&r).ok()).unwrap_or_else(|| json!({}))
}

fn account(conn: &Connection, contact: &str) -> String {
    conn.query_row("SELECT account_id FROM crm_contacts WHERE id=?1", [contact], |r| r.get(0)).unwrap_or_default()
}

/// Why this sequence's own rules keep a person out.
pub(crate) fn enroll_refusal(conn: &Connection, seq: &str, rules: &Value, contact: &str) -> Option<(&'static str, String)> {
    if rules["skip_active_elsewhere"] == json!(true) {
        if let Ok(other) = conn.query_row("SELECT e.sequence_id FROM crm_enrollments e JOIN crm_sequences s ON s.id=e.sequence_id AND s.deleted IS NULL \
            WHERE e.contact_id=?1 AND e.sequence_id<>?2 AND e.status='active' LIMIT 1", [contact, seq], |r| r.get::<_, String>(0)) {
            return Some(("crm_enroll_refused_active_elsewhere", format!("they are active in {other}")));
        }
    }
    let acct = account(conn, contact);
    if rules["one_per_company"] == json!(true) && !acct.is_empty() {
        if let Ok(who) = conn.query_row("SELECT c.name FROM crm_enrollments e JOIN crm_contacts c ON c.id=e.contact_id AND c.deleted IS NULL \
            WHERE e.sequence_id=?1 AND c.account_id=?2 AND e.contact_id<>?3 AND e.status IN ('active','replied','booked') LIMIT 1",
            [seq, acct.as_str(), contact], |r| r.get::<_, String>(0)) {
            return Some(("crm_enroll_refused_company", format!("{who} at the same company is already in it")));
        }
    }
    None
}

// ---- pausing a person ----------------------------------------------------------------

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// (until, why) while this person is paused in this sequence.
pub(crate) fn person_paused(conn: &Connection, seq: &str, contact: &str) -> Option<(String, String)> {
    let r: (String, String) = conn.query_row("SELECT paused_until, paused_why FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2", [seq, contact], |r| Ok((r.get(0)?, r.get(1)?))).ok()?;
    (!r.0.is_empty() && r.0 > today()).then_some(r)
}

/// The pause as a reason a touch is held.
pub(crate) fn touch_paused(conn: &Connection, touch: &str) -> Option<(String, String)> {
    let (seq, contact): (String, String) = conn.query_row("SELECT sequence, contact_id FROM crm_touches WHERE id=?1", [touch], |r| Ok((r.get(0)?, r.get(1)?))).ok()?;
    if seq.is_empty() {
        return None;
    }
    let (until, why) = person_paused(conn, &seq, &contact)?;
    let when = if until == OPEN_ENDED { "until someone resumes them".to_string() } else { format!("until {until}") };
    Some((until, format!("this person is paused in {seq} {when}{}", if why.is_empty() { String::new() } else { format!(": {why}") })))
}

/// Pause an active person. A pause already set for longer is kept.
fn pause(conn: &Connection, seq: &str, contact: &str, until: &str, why: &str, by: &str) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE crm_enrollments SET paused_until=?3, paused_why=?4, paused_by=?5, updated=?6 WHERE sequence_id=?1 AND contact_id=?2 AND status='active' AND paused_until<?3",
        rusqlite::params![seq, contact, until, why, by, now_secs()],
    )?;
    if n > 0 {
        tracing::info!(target: "amux::crm", sequence = %seq, contact = %contact, until = %until, by = %by, measured = true, n_considered = 1,
            verdict = "crm_enrollment_paused", "a person was paused in a sequence: {why}");
    }
    Ok(n > 0)
}

/// An out-of-office reply: pause the person everywhere they are active until
/// the day after they say they are back. Returns that day.
pub(crate) fn on_away(conn: &Connection, contact: &str, text: &str) -> rusqlite::Result<Option<String>> {
    let Some(back) = return_date(text, chrono::Local::now().date_naive()) else { return Ok(None) };
    let until = (back + chrono::Duration::days(1)).format("%Y-%m-%d").to_string();
    let seqs: Vec<String> = conn.prepare("SELECT sequence_id FROM crm_enrollments WHERE contact_id=?1 AND status='active'")?
        .query_map([contact], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let mut n = 0;
    for s in &seqs {
        n += pause(conn, s, contact, &until, &format!("out of office, back {}", back.format("%Y-%m-%d")), "system:out-of-office")? as usize;
    }
    if n > 0 {
        tracing::info!(target: "amux::crm", contact = %contact, until = %until, sequences = n, measured = true, n_considered = seqs.len(),
            verdict = "crm_paused_until_back", "an out-of-office reply named a return day; their sequences wait for it");
    }
    Ok(Some(until))
}

/// Someone replied: apply each of their sequences' rule for colleagues in it.
pub(crate) fn on_account_reply(conn: &Connection, contact: &str, seqs: &[String]) -> rusqlite::Result<usize> {
    let acct = account(conn, contact);
    if acct.is_empty() {
        return Ok(0);
    }
    let who: String = conn.query_row("SELECT name FROM crm_contacts WHERE id=?1", [contact], |r| r.get(0)).unwrap_or_default();
    let mut n = 0;
    for seq in seqs {
        let r = rules(conn, seq);
        let what = r["account_reply"].as_str().unwrap_or("none");
        if what == "none" {
            continue;
        }
        let others: Vec<String> = conn.prepare("SELECT e.contact_id FROM crm_enrollments e JOIN crm_contacts c ON c.id=e.contact_id WHERE e.sequence_id=?1 AND e.status='active' AND c.account_id=?2 AND c.id<>?3")?
            .query_map([seq.as_str(), acct.as_str(), contact], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let why = format!("{who} at the same company replied");
        for o in &others {
            if what == "stop" {
                let now = now_secs();
                conn.execute("UPDATE crm_enrollments SET status='stopped', updated=?3 WHERE sequence_id=?1 AND contact_id=?2", rusqlite::params![seq, o, now])?;
                conn.execute("UPDATE crm_touches SET status='skipped', result=?4, updated=?3 WHERE sequence=?1 AND contact_id=?2 AND deleted IS NULL AND status IN ('planned','drafted','approved')",
                    rusqlite::params![seq, o, now, format!("stopped: {why}")])?;
            } else {
                let until = chrono::Local::now().date_naive() + chrono::Duration::days(r["account_reply_days"].as_i64().unwrap_or(30));
                pause(conn, seq, o, &until.format("%Y-%m-%d").to_string(), &why, "system:account-reply")?;
            }
        }
        n += others.len();
        if !others.is_empty() {
            tracing::info!(target: "amux::crm", sequence = %seq, contact = %contact, rule = what, colleagues = others.len(), measured = true, n_considered = others.len(),
                verdict = "crm_account_reply_applied", "a reply held or stopped the rest of the company in this sequence");
        }
    }
    Ok(n)
}

static BACK: LazyLock<Regex> = LazyLock::new(|| {
    let month = r"(jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\.?";
    Regex::new(&format!(
        r"(?i)\b(?:until|till|back|return|returning|returns|through|thru)\b[^.!?\n]{{0,40}}?(?:\b(\d{{4}})-(\d{{2}})-(\d{{2}})\b|\b{month}\s+(\d{{1,2}})(?:st|nd|rd|th)?\b(?:,?\s+(\d{{4}}))?|\b(\d{{1,2}})(?:st|nd|rd|th)?\s+(?:of\s+)?{month}(?:,?\s+(\d{{4}}))?)"
    )).expect("static pattern")
});

/// The day an out-of-office reply says they are back: the latest date after
/// "until", "back", "returning" or "through", within the next 120 days. 1/5 is
/// left alone, since it is May in most of the world.
pub(crate) fn return_date(text: &str, today: chrono::NaiveDate) -> Option<chrono::NaiveDate> {
    use chrono::Datelike;
    let month = |m: &str| ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"].iter().position(|x| m.to_lowercase().starts_with(x)).map(|i| i as u32 + 1);
    let n = |c: &regex::Captures<'_>, i: usize| c.get(i).and_then(|m| m.as_str().parse::<u32>().ok());
    BACK.captures_iter(text).filter_map(|c| {
        let (y, m, d) = if c.get(1).is_some() { (n(&c, 1), n(&c, 2)?, n(&c, 3)?) }
            else if let Some(m) = c.get(4) { (n(&c, 6), month(m.as_str())?, n(&c, 5)?) }
            else { (n(&c, 9), month(c.get(8)?.as_str())?, n(&c, 7)?) };
        match y {
            Some(y) => chrono::NaiveDate::from_ymd_opt(y as i32, m, d),
            None => [today.year(), today.year() + 1].into_iter().filter_map(|y| chrono::NaiveDate::from_ymd_opt(y, m, d)).find(|x| *x >= today),
        }
    }).filter(|d| *d >= today && (*d - today).num_days() <= 120).max()
}

/// Whether a write changed anything, or the refusal to answer with.
type Changed = Result<bool, (StatusCode, String)>;

async fn write(state: &AppState, seq: String, contact: String, f: impl Fn(&Connection) -> rusqlite::Result<Changed> + Send + 'static) -> Response {
    let out: Arc<Mutex<Option<Changed>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let res = state.store.write_async(move |conn| {
        let r = f(conn)?;
        let applied = matches!(r, Ok(true));
        *w.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(r);
        Ok(WriteOutcome { applied, events: if applied { vec![ev("crm_sequence", &seq, MutationKind::Updated), ev("crm_contact", &contact, MutationKind::Updated)] } else { vec![] } })
    }).await;
    if let Err(e) = res {
        return internal(e);
    }
    let taken = out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    match taken {
        Some(Ok(changed)) => Json(json!({ "ok": true, "changed": changed })).into_response(),
        Some(Err((s, e))) => (s, Json(json!({ "error": e }))).into_response(),
        None => internal(anyhow::anyhow!("the write returned nothing")),
    }
}

async fn pause_route(State(state): State<AppState>, headers: HeaderMap, Path((id, contact)): Path<(String, String)>, body: Option<Json<Value>>) -> Response {
    let body = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    let g = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (until, why, by) = (g("until"), g("why"), source_of(&json!({}), &headers));
    let until = if until.is_empty() { OPEN_ENDED.to_string() } else {
        match until.parse::<chrono::NaiveDate>() {
            Ok(d) if d > chrono::Local::now().date_naive() => d.format("%Y-%m-%d").to_string(),
            _ => return (StatusCode::BAD_REQUEST, Json(json!({ "error": "until is a day after today, YYYY-MM-DD" }))).into_response(),
        }
    };
    write(&state, id.clone(), contact.clone(), move |c| {
        let cur: Option<(String, String)> = c.query_row("SELECT paused_until, paused_by FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2 AND status='active'", [&id, &contact], |r| Ok((r.get(0)?, r.get(1)?))).ok();
        let Some((was, was_by)) = cur else { return Ok(Err((StatusCode::NOT_FOUND, "they are not active in this sequence".into()))) };
        // Shortening the owner's pause is lifting part of it.
        if was_by == "owner" && by != "owner" && until < was {
            return Ok(Err((StatusCode::FORBIDDEN, "the owner paused them for longer".into())));
        }
        c.execute("UPDATE crm_enrollments SET paused_until='' WHERE sequence_id=?1 AND contact_id=?2", [&id, &contact])?;
        Ok(Ok(pause(c, &id, &contact, &until, &why, &by)?))
    }).await
}

async fn resume_route(State(state): State<AppState>, headers: HeaderMap, OriginalUri(uri): OriginalUri, Path((id, contact)): Path<(String, String)>) -> Response {
    let owner = super::land_approvals::owner_only(&state, &headers, &uri, "crm_resume_not_owner", "lift the owner's own pause").is_ok();
    write(&state, id.clone(), contact.clone(), move |c| {
        let by: String = c.query_row("SELECT paused_by FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2 AND paused_until<>''", [&id, &contact], |r| r.get(0)).unwrap_or_default();
        if by == "owner" && !owner {
            return Ok(Err((StatusCode::FORBIDDEN, "the owner paused them; only the owner resumes them".into())));
        }
        let n = c.execute("UPDATE crm_enrollments SET paused_until='', paused_why='', paused_by='', updated=?3 WHERE sequence_id=?1 AND contact_id=?2 AND paused_until<>''", rusqlite::params![&id, &contact, now_secs()])?;
        if n > 0 {
            tracing::info!(target: "amux::crm", sequence = %id, contact = %contact, measured = true, n_considered = 1, verdict = "crm_enrollment_resumed", "a paused person goes on");
        }
        Ok(Ok(n > 0))
    }).await
}

// ---- results --------------------------------------------------------------------------

const MIN_SENDS: i64 = 30;

/// Whether the best variant is ahead by more than chance (two proportions,
/// 95%), once each has gone to at least 30 people.
fn compare(v: &[(String, i64, i64)]) -> (&'static str, String) {
    let mut v: Vec<&(String, i64, i64)> = v.iter().collect();
    if v.len() < 2 {
        return ("one_text", "One text is on, so there is nothing to compare.".into());
    }
    if let Some(few) = v.iter().find(|x| x.1 < MIN_SENDS) {
        return ("too_early", format!("Too early: {} has {} of the {MIN_SENDS} sends each text needs.", few.0, few.1));
    }
    let p = |x: &(String, i64, i64)| x.2 as f64 / x.1 as f64;
    v.sort_by(|a, b| p(b).total_cmp(&p(a)));
    let (a, b) = (v[0], v[1]);
    let pool = (a.2 + b.2) as f64 / (a.1 + b.1) as f64;
    let se = (pool * (1.0 - pool) * (1.0 / a.1 as f64 + 1.0 / b.1 as f64)).sqrt();
    if se > 0.0 && (p(a) - p(b)) / se >= 1.96 {
        return ("ahead", format!("{} is ahead: {:.1}% replied against {:.1}% for {}.", a.0, p(a) * 100.0, p(b) * 100.0, b.0));
    }
    ("no_difference", "No clear difference yet.".into())
}

pub(crate) fn results(conn: &Connection, seq: &str) -> rusqlite::Result<Option<Value>> {
    let Ok(steps) = conn.query_row("SELECT steps FROM crm_sequences WHERE id=?1 AND deleted IS NULL", [seq], |r| r.get::<_, String>(0)) else { return Ok(None) };
    let steps: Vec<Value> = serde_json::from_str(&steps).unwrap_or_default();
    // Every email that went out, whether it bounced, and whether they wrote back
    // before this sequence's next message reached them: that reply is this
    // email's. An out-of-office is nobody's.
    struct Sent { contact: String, step: i64, variant: String, at: i64, bounced: bool }
    let sent: Vec<Sent> = conn.prepare("SELECT t.contact_id, t.step, t.variant, t.done_at, COALESCE(c.bounced_at>=t.done_at,0) FROM crm_touches t JOIN crm_contacts c ON c.id=t.contact_id \
        WHERE t.sequence=?1 AND t.status='done' AND t.done_at IS NOT NULL AND t.deleted IS NULL AND t.channel='email' ORDER BY t.contact_id, t.done_at")?
        .query_map([seq], |r| Ok(Sent { contact: r.get(0)?, step: r.get(1)?, variant: r.get(2)?, at: r.get(3)?, bounced: r.get(4)? }))?.collect::<rusqlite::Result<_>>()?;
    let mut heard: HashMap<String, Vec<i64>> = HashMap::new();
    let mut st = conn.prepare("SELECT i.contact_id, i.created, i.subject FROM crm_interactions i WHERE i.direction='in' AND i.contact_id IN (SELECT contact_id FROM crm_enrollments WHERE sequence_id=?1) ORDER BY i.created")?;
    for r in st.query_map([seq], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))? {
        let (c, at, subject) = r?;
        if !super::crm_outbound::autoreply_away(&subject.to_lowercase()) {
            heard.entry(c).or_default().push(at);
        }
    }
    let mut tally: HashMap<(i64, &str), (i64, i64, i64)> = HashMap::new();
    let (mut emails, mut bounces) = (0i64, 0i64);
    for (i, s) in sent.iter().enumerate() {
        let next = sent.get(i + 1).filter(|n| n.contact == s.contact).map_or(i64::MAX, |n| n.at);
        let answered = heard.get(&s.contact).is_some_and(|h| h.iter().any(|t| *t >= s.at && *t < next));
        let t = tally.entry((s.step, s.variant.as_str())).or_default();
        *t = (t.0 + 1, t.1 + s.bounced as i64, t.2 + answered as i64);
        emails += 1;
        bounces += s.bounced as i64;
    }
    let rate = |n: i64, of: i64| if of > 0 { json!((n as f64 / of as f64 * 1000.0).round() / 1000.0) } else { Value::Null };
    let mut tests = Vec::new();
    for (i, s) in steps.iter().enumerate() {
        let vs = variants(s);
        if vs.is_empty() {
            continue;
        }
        let n = i as i64 + 1;
        let mut on = Vec::new();
        let rows: Vec<Value> = vs.iter().map(|(k, text)| {
            let (sent, bounced, replied) = tally.get(&(n, k.as_str())).copied().unwrap_or_default();
            // An email that bounced could not be answered.
            let read = sent - bounced;
            if !is_off(s, k) {
                on.push((k.clone(), read, replied));
            }
            json!({ "key": k, "on": !is_off(s, k), "sent": sent, "bounced": bounced, "replied": replied, "reply_rate": rate(replied, read), "text": text.chars().take(160).collect::<String>() })
        }).collect();
        let (verdict, say) = compare(&on);
        tests.push(json!({ "step": n, "variants": rows, "verdict": verdict, "say": say }));
    }
    // What is wrong with it, worst first. Each is a count someone can act on.
    let count = |sql: &str| -> i64 { conn.query_row(sql, [seq], |r| r.get(0)).unwrap_or(0) };
    let mut health = Vec::new();
    let mut say = |code: &str, n: i64, s: String| health.push(json!({ "code": code, "n": n, "say": s }));
    if emails >= 20 && bounces as f64 / emails as f64 > 0.03 {
        say("bouncing", bounces, format!("{bounces} of {emails} emails bounced. Over 3% hurts the sending inboxes: check the addresses before more go out."));
    }
    let reached: HashSet<&str> = sent.iter().map(|s| s.contact.as_str()).collect();
    let replied = count("SELECT COUNT(*) FROM crm_enrollments WHERE sequence_id=?1 AND status IN ('replied','booked')");
    if reached.len() >= 100 && replied == 0 {
        say("no_replies", reached.len() as i64, format!("{} people were emailed and nobody replied. Change the opening or the audience.", reached.len()));
    }
    let held: Vec<(String, i64)> = conn.prepare("SELECT seq_held_reason, COUNT(*) FROM crm_touches WHERE sequence=?1 AND deleted IS NULL AND status IN ('planned','drafted') AND seq_held_reason<>'' GROUP BY 1 ORDER BY 2 DESC LIMIT 5")?
        .query_map([seq], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    for (why, n) in held {
        say("held", n, format!("{n} held: {why}"));
    }
    let stuck = count("SELECT COUNT(*) FROM crm_enrollments e WHERE e.sequence_id=?1 AND e.status='active' AND NOT EXISTS (SELECT 1 FROM crm_touches t WHERE t.sequence=e.sequence_id AND t.contact_id=e.contact_id \
        AND t.deleted IS NULL AND (t.status IN ('planned','drafted','approved') OR t.action='connect' AND t.status='done' AND t.accepted_at IS NULL))");
    if stuck > 0 {
        say("stuck", stuck, format!("{stuck} active with nothing planned next. POST /api/crm/sequences/{seq}/replan plans it."));
    }
    let paused = conn.query_row("SELECT COUNT(*) FROM crm_enrollments WHERE sequence_id=?1 AND status='active' AND paused_until>?2", [seq, today().as_str()], |r| r.get::<_, i64>(0)).unwrap_or(0);
    if paused > 0 {
        say("paused", paused, format!("{paused} paused, each until its own day."));
    }
    Ok(Some(json!({ "id": seq, "tests": tests, "health": health, "emails_sent": emails, "bounced": bounces, "measured": true, "n_considered": emails,
        "definitions": { "replied": "they wrote back before this sequence's next message reached them; out-of-office replies are not counted", "reply_rate": "of emails that did not bounce" } })))
}

async fn results_route(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Value>> { Ok(results(&*store.read()?, &id)?) }).await {
        Ok(Ok(Some(v))) => Json(v).into_response(),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such sequence", "measured": false, "n_considered": 0, "why_unmeasured": "sequence not found" }))).into_response(),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(anyhow::anyhow!(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{crm_outbound, crm_seq_approval};

    fn db() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        crate::db::migrate::apply_all(&mut c).unwrap();
        c
    }
    fn person(c: &Connection, id: &str, acct: &str) {
        c.execute("INSERT INTO crm_contacts (id,name,email,company,account_id,created,updated) VALUES (?1,?1||' Lee',lower(?1)||'@x.io','',?2,1,1)", [id, acct]).unwrap();
    }
    fn sequence(c: &Connection, id: &str, steps: Value, rules: &str) {
        c.execute("INSERT INTO crm_sequences (id,name,steps,rules,created,updated) VALUES (?1,?1,?2,?3,1,1)", [id, &steps.to_string(), rules]).unwrap();
    }
    fn enroll(c: &Connection, seq: &str, ids: &[&str]) -> Value {
        crm_outbound::enroll_people_skipping(c, seq, &ids.iter().map(|s| s.to_string()).collect::<Vec<_>>(), "owner", "", "", &[]).unwrap().unwrap()
    }
    fn touch(c: &Connection, seq: &str, who: &str) -> (String, String, String, String) {
        c.query_row("SELECT id, body, variant, status FROM crm_touches WHERE sequence=?1 AND contact_id=?2 ORDER BY step DESC LIMIT 1", [seq, who], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap()
    }
    fn plus(n: i64) -> String {
        (chrono::Local::now().date_naive() + chrono::Duration::days(n)).format("%Y-%m-%d").to_string()
    }
    fn ab() -> Value {
        json!([{ "day": 0, "channel": "email", "action": "email", "template": "Subject: a\n\nA {first_name}", "variants": [{ "key": "B", "template": "Subject: b\n\nB {first_name}" }] }])
    }

    #[test]
    fn templates_fall_back_and_choose_and_a_broken_one_is_refused() {
        let get = |f: &str| match f { "role" => "CTO".to_string(), "company" => String::new(), "person.tier" => "Gold".into(), _ => String::new() };
        assert_eq!(resolve("{role|boss} at {company|your team}, {first_name}", &get), "CTO at your team, {first_name}");
        assert_eq!(resolve("{#if company}at {company}{#else}hello{#endif}!{#if role}\nas {role}{#endif}", &get), "hello!\nas {role}");
        assert_eq!(resolve("{#if person.tier == \"gold\"}vip{#else}std{#endif}", &get), "vip");
        assert_eq!(resolve("a | b {role}", &get), "a | b {role}", "a bar in the text is a bar");
        for bad in ["{#if role}x", "{#else}", "{nope|x}", "{#if role}{#if name}x{#endif}{#endif}", "{campaign|x}"] {
            assert!(template_error(bad).is_some(), "{bad}");
        }
        assert_eq!(template_error("Hi {first_name}, {person.tier|there}. {#if signal}{signal}{#endif}"), None);
    }

    #[test]
    fn two_texts_split_evenly_and_an_unknown_field_is_never_sent_as_a_hole() {
        let c = db();
        sequence(&c, "SEQ-1", ab(), "");
        for i in 1..=6 {
            person(&c, &format!("PPL-{i}"), "");
        }
        enroll(&c, "SEQ-1", &["PPL-1", "PPL-2", "PPL-3", "PPL-4"]);
        let had = |v: &str| c.query_row("SELECT COUNT(*) FROM crm_touches WHERE variant=?1", [v], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!((had("A"), had("B")), (2, 2));
        let t = touch(&c, "SEQ-1", "PPL-2");
        assert_eq!((t.1.as_str(), t.2.as_str()), ("Subject: b\n\nB PPL-2", "B"));
        let mut off = ab();
        off[0]["off"] = json!(["B"]);
        c.execute("UPDATE crm_sequences SET steps=?1", [off.to_string()]).unwrap();
        enroll(&c, "SEQ-1", &["PPL-5", "PPL-6"]);
        assert_eq!((had("A"), had("B")), (4, 2), "a text turned off is given to nobody new");
        // A letter with results is not handed to a new text.
        let mut s = json!({ "channel": "email", "template": "a", "variants": [{ "template": "new" }] });
        settle_variants(&mut s, 1, &HashSet::from(["B".to_string()])).unwrap();
        assert_eq!(s["variants"][0]["key"], json!("C"));
        for bad in [json!({ "channel": "linkedin", "template": "a", "variants": [{ "template": "b" }] }), json!({ "channel": "email", "variants": [{ "template": "b" }] }), json!({ "channel": "email", "template": "a", "variants": [{ "key": "B", "template": "b" }], "off": ["A", "B"] })] {
            assert!(settle_variants(&mut bad.clone(), 1, &HashSet::new()).is_err(), "{bad}");
        }
        sequence(&c, "SEQ-2", json!([{ "channel": "email", "action": "email", "template": "Subject: x\n\nYour {person.tier} plan" }]), "");
        person(&c, "PPL-9", "");
        enroll(&c, "SEQ-2", &["PPL-9"]);
        let t = touch(&c, "SEQ-2", "PPL-9");
        assert_eq!((t.1.as_str(), t.3.as_str()), ("", "planned"), "left for its worker to write");
    }

    #[test]
    fn an_away_reply_holds_a_person_until_they_are_back_and_a_pause_asks_the_owner_nothing() {
        let c = db();
        person(&c, "PPL-1", "");
        sequence(&c, "SEQ-1", json!([{ "channel": "email", "action": "email", "template": "Subject: x\n\nhi" }]), "");
        enroll(&c, "SEQ-1", &["PPL-1"]);
        let t = touch(&c, "SEQ-1", "PPL-1").0;
        assert_eq!(crm_seq_approval::paused_hold(&c, &t), None);
        crm_outbound::on_reply(&c, "PPL-1", &format!("Automatic reply: x\nI am away until {}.", plus(6))).unwrap();
        assert_eq!(person_paused(&c, "SEQ-1", "PPL-1").unwrap().0, plus(7));
        assert!(crm_seq_approval::paused_hold(&c, &t).unwrap().contains(&plus(7)), "the gate every send reads");
        assert!(crm_outbound::take_due(&c, &plus(0)).unwrap().is_empty(), "nobody is woken for it");
        assert_eq!(crm_outbound::take_due(&c, &plus(7)).unwrap().len(), 1, "it goes on that day by itself");
        // A pause that has run out holds nothing.
        c.execute("UPDATE crm_enrollments SET paused_until=?1", [plus(0)]).unwrap();
        assert_eq!(crm_seq_approval::paused_hold(&c, &t), None);
        // No date named: as before, the sequence goes on.
        crm_outbound::on_reply(&c, "PPL-1", "Out of office\nBack soon").unwrap();
        assert_eq!(person_paused(&c, "SEQ-1", "PPL-1"), None);
    }

    #[test]
    fn a_return_date_is_read_and_a_guess_is_not_made() {
        let on = |t: &str| return_date(t, "2026-12-24".parse().unwrap()).map(|d| d.to_string());
        for (t, want) in [("I am out from Dec 23 until January 5.", Some("2027-01-05")), ("back on Monday, 4th of January 2027", Some("2027-01-04")), ("returning 2027-01-11", Some("2027-01-11")),
            ("Away through Dec. 31st, call Bo", Some("2026-12-31")), ("back on 1/5", None), ("until further notice. Founded January 5", None), ("until March 2, 2031", None), ("I will be back in the office soon", None)] {
            assert_eq!(on(t).as_deref(), want, "{t}");
        }
    }

    #[test]
    fn a_reply_holds_or_stops_colleagues_in_that_sequence_only() {
        for (rule, want) in [("", ("active", false)), ("{\"account_reply\":\"pause\"}", ("active", true)), ("{\"account_reply\":\"stop\"}", ("stopped", false))] {
            let c = db();
            sequence(&c, "SEQ-1", ab(), rule);
            sequence(&c, "SEQ-2", ab(), rule);
            for (p, a) in [("PPL-1", "ACCT-1"), ("PPL-2", "ACCT-1"), ("PPL-3", "ACCT-2"), ("PPL-4", "ACCT-1")] {
                person(&c, p, a);
            }
            enroll(&c, "SEQ-1", &["PPL-1", "PPL-2", "PPL-3"]);
            enroll(&c, "SEQ-2", &["PPL-4"]);
            crm_outbound::on_reply(&c, "PPL-1", "Re: x\nlet us talk").unwrap();
            let at = |s: &str, p: &str| (c.query_row("SELECT status FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2", [s, p], |r| r.get::<_, String>(0)).unwrap(), person_paused(&c, s, p).is_some());
            assert_eq!(at("SEQ-1", "PPL-1").0, "replied");
            assert_eq!(at("SEQ-1", "PPL-2"), (want.0.to_string(), want.1), "{rule}");
            assert_eq!((at("SEQ-1", "PPL-3"), at("SEQ-2", "PPL-4")), (("active".into(), false), ("active".into(), false)));
        }
    }

    #[test]
    fn rules_keep_people_out_and_leave_old_approvals_standing() {
        let c = db();
        sequence(&c, "SEQ-1", ab(), &rules_of(Some(&json!({ "one_per_company": true, "skip_active_elsewhere": true }))).unwrap().unwrap());
        sequence(&c, "SEQ-2", ab(), "");
        for (p, a) in [("PPL-1", "ACCT-1"), ("PPL-2", "ACCT-1"), ("PPL-3", "")] {
            person(&c, p, a);
        }
        enroll(&c, "SEQ-2", &["PPL-3"]);
        let r = enroll(&c, "SEQ-1", &["PPL-1", "PPL-2", "PPL-3"]);
        assert_eq!(r["enrolled"].as_array().unwrap().len(), 1);
        assert_eq!(r["skipped"].as_array().unwrap().iter().map(|s| s["verdict"].as_str().unwrap()).collect::<Vec<_>>(), ["crm_enroll_refused_company", "crm_enroll_refused_active_elsewhere"]);
        // Defaults are stored as nothing, so the version a sequence was approved at does not move.
        let was = crm_seq_approval::version(&c, "SEQ-2");
        assert_eq!(rules_of(Some(&json!({ "account_reply": "none", "account_reply_days": 30, "one_per_company": false }))).unwrap().as_deref(), Some(""));
        c.execute("UPDATE crm_sequences SET rules='{\"account_reply\":\"stop\"}' WHERE id='SEQ-2'", []).unwrap();
        assert_ne!(crm_seq_approval::version(&c, "SEQ-2"), was, "a rule is part of what was approved");
        assert!(rules_of(Some(&json!({ "account_reply": "later" }))).is_err() && rules_of(Some(&json!({ "nope": 1 }))).is_err());
    }

    #[test]
    fn a_reply_is_credited_to_the_email_it_answers_and_a_winner_needs_numbers() {
        let c = db();
        let two = json!([ab()[0].clone(), ab()[0].clone()]);
        sequence(&c, "SEQ-1", two, "");
        person(&c, "PPL-1", "");
        person(&c, "PPL-2", "");
        for (id, who, step, v, at) in [("T1", "PPL-1", 1, "A", 100), ("T2", "PPL-1", 2, "B", 200), ("T3", "PPL-2", 1, "B", 100)] {
            c.execute("INSERT INTO crm_touches (id,contact_id,channel,action,status,sequence,step,variant,done_at,created,updated) VALUES (?1,?2,'email','email','done','SEQ-1',?3,?4,?5,1,1)", rusqlite::params![id, who, step, v, at]).unwrap();
        }
        c.execute("INSERT INTO crm_enrollments (sequence_id,contact_id,created,updated) VALUES ('SEQ-1','PPL-1',1,1),('SEQ-1','PPL-2',1,1)", []).unwrap();
        for (id, who, at, subject) in [("I1", "PPL-1", 250, "Re: b"), ("I2", "PPL-2", 150, "Automatic reply: b")] {
            c.execute("INSERT INTO crm_interactions (id,contact_id,date,type,notes,created,updated,direction,subject) VALUES (?1,?2,'2026-01-01','email','',?3,1,'in',?4)", rusqlite::params![id, who, at, subject]).unwrap();
        }
        let r = results(&c, "SEQ-1").unwrap().unwrap();
        let n = |t: usize, v: usize| (r["tests"][t]["variants"][v]["sent"].as_i64().unwrap(), r["tests"][t]["variants"][v]["replied"].as_i64().unwrap());
        assert_eq!((n(0, 0), n(0, 1), n(1, 1)), ((1, 0), (1, 0), (1, 1)), "{r}");
        assert_eq!(r["tests"][0]["verdict"], json!("too_early"));
        assert!(r["health"].as_array().unwrap().iter().any(|h| h["code"] == "stuck" && h["n"] == 2), "{r}");
        let v = |a: (i64, i64), b: (i64, i64)| compare(&[("A".into(), a.0, a.1), ("B".into(), b.0, b.1)]).0;
        assert_eq!((v((29, 9), (99, 1)), v((100, 5), (100, 7)), v((100, 2), (100, 15)), v((50, 0), (50, 0))), ("too_early", "no_difference", "ahead", "no_difference"));
        assert_eq!(results(&c, "SEQ-404").unwrap(), None);
    }
}
