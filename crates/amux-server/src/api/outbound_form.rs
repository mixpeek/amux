//! A website form a worker submits waits for the owner, like any other message.
//!
//! The owner (2026-12-23): "add form / website submission to outbound flow". A
//! contact form reaches a person outside, on any site, so the list of
//! messaging sites (`outbound::HOSTS`) cannot name it. The page can: before a
//! click, an Enter or a script, `outbound_form_probe.js` says whether it is
//! about to submit a form with a message box and a way to answer it, or one on
//! a form service (Google Forms, Typeform, HubSpot and the like).
//!
//! Filling the form in is free; submitting it is held. The worker files
//! `POST /api/outbound {channel: "form", target_url, fields | text, reason}`,
//! the owner approves it in Outbound, and the submit then goes through on that
//! page only, with only the approved words in it. The approval closes a minute
//! after the first submit, which leaves time to correct a refused field. A
//! script that writes or clicks is refused on a page with such a form, approved
//! or not, since what it will send cannot be read beforehand.
//!
//! What it does not see: a sign-up form with only an email field; the contents
//! of a form service's frame on another site's page (held, but its words are not
//! compared); a request a script makes to another site; a form that submits by
//! GET, sent by opening its address, except Google Forms'; clicks made by pixels
//! in the CUA desktop, which has no page to ask; and a page built to hide its
//! form. The owner's own sites are named in
//! `AMUX_OUTBOUND_FORM_OWN_HOSTS`; this machine and private addresses are
//! always the owner's.

use super::{outbound, AppState};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};

pub const CHANNEL: &str = "form";
const PROBE: &str = include_str!("outbound_form_probe.js");
const OWN_HOSTS_ENV: &str = "AMUX_OUTBOUND_FORM_OWN_HOSTS";

/// A page of the owner's own: this machine, a private network, or a named site.
fn own_site(host: &str, own: &str) -> bool {
    let private = match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00 || (ip.segments()[0] & 0xffc0) == 0xfe80,
        Err(_) => false,
    };
    private
        || host == "localhost"
        || [".localhost", ".local", ".ts.net"].iter().any(|s| host.ends_with(s))
        || own.split(',').map(|h| h.trim().trim_start_matches("www.").to_ascii_lowercase()).filter(|h| !h.is_empty())
            .any(|h| host == h || host.ends_with(&format!(".{h}")))
}

/// The host a submit on `url` is held for. `None` where nothing is held here:
/// the owner's own pages, and the messaging sites, whose typing is already held.
fn held_host(url: &str) -> Option<String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) || outbound::outbound_host(url).is_some() {
        return None;
    }
    // `host_of` splits at the first colon, which is inside an IPv6 address.
    let v6 = url.split_once("://").and_then(|(_, r)| r.strip_prefix('[')).and_then(|r| r.split_once(']')).map(|(h, _)| h.to_string());
    v6.or_else(|| outbound::host_of(url)).filter(|h| !own_site(h, &std::env::var(OWN_HOSTS_ENV).unwrap_or_default()))
}

/// What the probe should look at for this action, or `None` when the action
/// cannot submit a form.
fn target(action: &str, body: &Value) -> Option<Value> {
    match action {
        "click" => {
            // Each way this names its element: the browser and the CDP driver do
            // not try them in the same order, so every one is looked at.
            let mut all = Vec::new();
            if let Some(i) = body.get("ref").and_then(Value::as_str).and_then(|r| r.trim().strip_prefix('e')?.parse::<u64>().ok()) {
                all.push(json!({"index": i}));
            }
            if let Some(i) = body.get("index").and_then(Value::as_u64) {
                all.push(json!({"index": i}));
            }
            if let Some(s) = body.get("selector").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                all.push(json!({"selector": s}));
            }
            if let (Some(x), Some(y)) = (body.get("x").and_then(Value::as_f64), body.get("y").and_then(Value::as_f64)) {
                all.push(json!({"x": x, "y": y}));
            }
            match all.len() {
                0 => None,
                1 => all.pop(),
                _ => Some(json!({"all": all})),
            }
        }
        "key" => {
            let k = body.get("key").and_then(Value::as_str).unwrap_or("Enter");
            (k.is_empty() || k.to_ascii_lowercase().ends_with("enter")).then(|| json!({"focused": true}))
        }
        "eval" => {
            let s = body.get("script").and_then(Value::as_str).unwrap_or("");
            (outbound::action_writes("eval", body) || s.contains("requestSubmit")).then(|| json!({"any": true}))
        }
        _ => None,
    }
}

/// The script to run in the page before `action` on `url`, or `None` when no
/// form there could be held.
pub fn probe(url: &str, action: &str, body: &Value) -> Option<String> {
    held_host(url)?;
    // The file ends in `})`: called with the target, it is one expression.
    Some(format!("({})({})", PROBE.trim_end(), target(action, body)?))
}

fn words(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// The page a form is on, without what changes from one visit to the next. A
/// Google form shows itself at `viewform` and submits at `formResponse`.
fn page_of(url: &str) -> String {
    let rest = url.trim().split_once("://").map(|(_, r)| r).unwrap_or(url.trim());
    let rest = rest.split(['?', '#']).next().unwrap_or("").trim_end_matches('/');
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let rest = ["/viewform", "/formResponse"].iter().find_map(|s| rest.strip_suffix(s)).unwrap_or(rest);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    format!("{}/{path}", host.to_ascii_lowercase())
}

/// Whether opening `url` sends a form: Google Forms takes its answers this way.
pub fn sends_by_address(url: &str) -> bool {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    path.contains("docs.google.com/forms/") && path.ends_with("/formResponse") && query.contains("entry.")
}

/// This worker's approved, open request for the form on `url`.
fn approved(conn: &rusqlite::Connection, worker: &str, host: &str, url: &str, at: i64) -> Option<Value> {
    let mut st = conn.prepare("SELECT id FROM outbound_requests WHERE worker = ?1 AND host = ?2 AND channel = 'form'
        AND state = 'approved' AND COALESCE(window_until, 0) > ?3 ORDER BY id DESC").ok()?;
    let ids: Vec<i64> = st.query_map(rusqlite::params![worker, host, at], |r| r.get(0)).ok()?.flatten().collect();
    ids.into_iter().filter_map(|id| outbound::get_in(conn, id).ok().flatten())
        .find(|r| page_of(r["target_url"].as_str().unwrap_or("")) == page_of(url))
}

/// The first typed field whose words are not in the approved text.
fn unapproved<'a>(approved: &str, form: &'a Value) -> Option<&'a str> {
    let approved = words(approved);
    form["fields"].as_array()?.iter()
        .filter(|f| f["typed"] == json!(true))
        .filter_map(|f| f["value"].as_str())
        .find(|v| !approved.contains(&words(v)))
}

/// `fields` as the text the owner reads: one `Label: value` per line.
pub fn text_of(fields: &Map<String, Value>) -> String {
    fields.iter()
        .map(|(k, v)| format!("{k}: {}", v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The refusal for a submit the owner has not approved, or `None` to let it
/// through. `form` is the probe's answer.
pub async fn gate(state: &AppState, worker: &str, url: &str, action: &str, form: &Value) -> Option<Response> {
    if let Some(e) = form.get("error").and_then(Value::as_str) {
        tracing::warn!(worker, action, error = e, measured = false, n_considered = 0, why_unmeasured = "the page probe failed",
            verdict = "outbound_form_unprobed", "outbound: could not tell whether this action submits a form; it was let through");
    }
    if worker.trim().is_empty() {
        return None;
    }
    if form["missing"] == json!(true) {
        return Some((StatusCode::CONFLICT, Json(json!({"ok": false, "code": "element_not_seen", "action": action,
            "error": "no element with that number has been read on this page; read its state first, then click"}))).into_response());
    }
    if form["form"] != json!(true) {
        return None;
    }
    let host = held_host(url)?;
    let at = crate::config::now_f64() as i64;
    let row = state.store.read().ok().and_then(|c| approved(&c, worker, &host, url, at));
    let refuse = |code: &str, error: String, extra: Value| {
        tracing::warn!(worker, host = %host, action, code, measured = true, n_considered = 1, verdict = "outbound_form_refused",
            "outbound: a worker tried to submit a website form the owner has not approved");
        let mut v = json!({"ok": false, "code": code, "host": host, "action": action, "error": error});
        if let (Some(o), Some(x)) = (v.as_object_mut(), extra.as_object()) {
            o.extend(x.clone());
        }
        Some((StatusCode::FORBIDDEN, Json(v)).into_response())
    };
    if form["scripted"] == json!(true) {
        return refuse("form_by_script", "a script may not write or click on a page with a contact form: what it sends cannot be checked".into(), json!({
            "next": "Fill the form with input or type, then click its button. Reading the page by script is fine.",
        }));
    }
    let Some(row) = row else {
        return refuse("outbound_needs_approval", format!("submitting this form sends a message to people at {host}; the owner approves it first"), json!({
            "form": form["fields"],
            "next": "Leave the form filled in. POST $AMUX_URL/api/outbound {\"channel\":\"form\",\"target_url\":\"<this page>\",\"to\":\"<who reads it>\",\"fields\":{\"<label>\":\"<value>\"},\"reason\":\"<why>\"} with your X-Amux-Session. Once the owner approves, you are told and this submit goes through with those exact words. Then POST /api/outbound/<id>/done {\"url\":\"<the page after it>\"}.",
        }));
    };
    let id = row["id"].as_str().unwrap_or("").to_string();
    if let Some(v) = unapproved(row["text"].as_str().unwrap_or(""), form) {
        return refuse("form_text_differs", format!("the form's message is not the text approved as {id}"), json!({
            "id": id, "approved": row["text"], "on_page": v,
            "next": "Put the approved words in the form and submit again.",
        }));
    }
    let (n, until) = (id.trim_start_matches("OUT-").parse::<i64>().unwrap_or(0), at + 60);
    let closed = state.store.write_async(move |c| {
        c.execute("UPDATE outbound_requests SET window_until = MIN(window_until, ?2) WHERE id = ?1 AND state = 'approved'", [n, until])?;
        Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
    }).await;
    if let Err(e) = closed {
        return refuse("approval_not_recorded", format!("{id} could not be marked as used, so it was not submitted: {e}"), json!({"next": "Try again."}));
    }
    let compared = form["fields"].as_array().is_some_and(|f| f.iter().any(|f| f["typed"] == json!(true)));
    tracing::info!(worker, host = %host, action, approval = %id, compared, measured = true, n_considered = 1,
        verdict = "outbound_form_allowed", "outbound: an approved form submission");
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_form_is_held_on_other_peoples_sites_only() {
        assert_eq!(held_host("https://www.acme.test/contact").as_deref(), Some("acme.test"));
        for own in ["http://localhost:3000/contact", "http://127.0.0.1/x", "http://192.168.1.4/x", "https://mac.tail1.ts.net/x", "about:blank", "https://x.com/a"] {
            assert_eq!(held_host(own), None, "{own}");
        }
        assert_eq!(held_host("http://[::1]:3000/contact"), None);
        assert_eq!(held_host("http://[2606:4700::1111]/contact").as_deref(), Some("2606:4700::1111"), "not every IPv6 host is ours");
        assert!(own_site("app.ours.test", "ours.test, other.test"));
        assert!(!own_site("notours.test", "ours.test"));
    }

    #[test]
    fn only_an_action_that_can_submit_is_probed() {
        let u = "https://acme.test/contact";
        assert!(probe(u, "click", &json!({"selector": "button"})).unwrap().ends_with(r#"({"selector":"button"})"#));
        assert!(probe(u, "click", &json!({"ref": "e12"})).unwrap().ends_with(r#"({"index":12})"#));
        assert!(probe(u, "click", &json!({"x": 1, "y": 2})).is_some());
        assert!(probe(u, "click", &json!({"index": 0, "selector": "#send"})).unwrap().ends_with(r##"({"all":[{"index":0},{"selector":"#send"}]})"##), "both are looked at");
        assert!(probe(u, "key", &json!({"key": "Enter"})).unwrap().ends_with(r#"({"focused":true})"#));
        assert!(probe(u, "eval", &json!({"script": "f.requestSubmit()"})).is_some());
        for (a, b) in [("key", json!({"key": "Tab"})), ("eval", json!({"script": "document.title"})), ("type", json!({"text": "hi"})), ("scroll", json!({}))] {
            assert_eq!(probe(u, a, &b), None, "{a} {b}");
        }
        assert_eq!(probe("http://localhost:1/contact", "click", &json!({"selector": "button"})), None);
    }

    #[test]
    fn the_message_must_be_the_approved_one() {
        let form = |m: &str| json!({"form": true, "fields": [{"label": "Email", "value": "me@x.io", "typed": true}, {"label": "Message", "value": m, "typed": true}]});
        let approved = "Email: me@x.io\nMessage: Hello there,\n\nCan we talk?";
        assert_eq!(unapproved(approved, &form("Hello  there,\nCan we talk?")), None, "spacing is not a change");
        assert_eq!(unapproved(approved, &form("Hello there, buy now")), Some("Hello there, buy now"));
        assert_eq!(unapproved(approved, &json!({"form": true, "fields": []})), None, "a frame's fields cannot be read");
    }

    #[test]
    fn an_approval_is_for_one_page() {
        assert_eq!(page_of("https://www.Acme.test/contact/?utm=1#x"), page_of("https://acme.test/contact"));
        assert_ne!(page_of("https://acme.test/contact"), page_of("https://acme.test/press"));
        let g = "https://docs.google.com/forms/d/e/AAA/";
        assert_eq!(page_of(&format!("{g}viewform?x=1")), page_of(&format!("{g}formResponse")));
        assert_ne!(page_of(&format!("{g}viewform")), page_of("https://docs.google.com/forms/d/e/BBB/viewform"));
        assert!(sends_by_address(&format!("{g}formResponse?entry.1=hi")) && !sends_by_address(&format!("{g}viewform?entry.1=hi")), "a prefilled form is not sent");
    }

    #[test]
    fn fields_read_as_lines() {
        let f = json!({"Email": "me@x.io", "Seats": 3});
        assert_eq!(text_of(f.as_object().unwrap()), "Email: me@x.io\nSeats: 3");
    }
}
