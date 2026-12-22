//! What a needs-you card is really about, read from the stored record when the
//! card is read (owner, 2026-12-20: "if ur a user with no context can u
//! understand and make a decision").
//!
//! A card filed before the plain head, or by the turn-end classifier, says
//! "TCH-816 is waiting for your approval" and leaves the reader to find the
//! message. The held email, outbound request, CRM touch, sequence, charge or
//! link already holds the recipient and the text, so this module reads that
//! record and returns it beside the card: recipient, channel and opening lines
//! for a send; amount, payee, purpose and what silence does for a charge.
//!
//! - Read only. Nothing here approves, edits, withdraws, consumes or expires a
//!   record, and nothing is written to the card, so there is no backfill.
//! - No model call.
//! - A field the record does not hold is returned as missing, with the reason.
//!   Nothing is inferred: an amount found in a worker's prose is quoted as
//!   prose, never reported as the amount.
//!
//! Shown by `GET /api/board/<id>` as `owner_record`.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::db::board_store as bs;

/// Messages listed on one card. A batch lists every message (the dashboard
/// shows the first few and folds the rest); past this many it says how many more.
const SHOW: usize = 200;
/// Opening text for a card about one message, and for each of several.
const OPENING_ONE: usize = 900;
const OPENING_MANY: usize = 260;
/// A range in a card ("TCH-813 to TCH-838") wider than this is not expanded.
const MAX_RANGE: u64 = 500;

fn text(v: &Value) -> String {
    v.as_str().map(|s| s.trim().to_string()).unwrap_or_default()
}

fn field(label: &str, value: &str, missing: &str) -> Value {
    let v = value.trim();
    if v.is_empty() {
        json!({"label": label, "value": null, "missing": missing})
    } else {
        json!({"label": label, "value": v})
    }
}

/// The part of a message its author wrote: the text above a quoted thread.
fn own_words(body: &str) -> &str {
    let mut at = 0;
    for line in body.split_inclusive('\n') {
        let t = line.trim();
        let quoted = t.starts_with('>')
            || (t.starts_with("On ") && t.ends_with("wrote:"))
            || t.starts_with("-----Original Message-----");
        if quoted && !body[..at].trim().is_empty() {
            return body[..at].trim();
        }
        at += line.len();
    }
    body.trim()
}

/// The first `n` characters of a message, cut at a word, and whether it was cut.
fn opening(body: &str, n: usize) -> (String, bool) {
    let own = own_words(body);
    if own.chars().count() <= n {
        return (own.to_string(), false);
    }
    let cut: String = own.chars().take(n).collect();
    let cut = cut.rsplit_once(char::is_whitespace).map(|x| x.0).unwrap_or(&cut);
    (format!("{} …", cut.trim_end()), true)
}

/// One message: who gets it, how, and how it starts.
struct Msg {
    id: String,
    to: String,
    channel: String,
    from: String,
    subject: String,
    body: String,
    state: String,
}

impl Msg {
    fn json(&self, n: usize) -> Value {
        let (open, cut) = opening(&self.body, n);
        json!({
            "id": self.id,
            "to": if self.to.is_empty() { Value::Null } else { json!(self.to) },
            "channel": if self.channel.is_empty() { Value::Null } else { json!(self.channel) },
            "from": self.from, "subject": self.subject, "state": self.state,
            "opening": if open.is_empty() { Value::Null } else { json!(open) },
            "whole": !cut,
        })
    }
}

/// A held email, from its approval file.
fn email(home: &Path, id: &str) -> Option<(Msg, Value)> {
    let doc = super::email_approval::peek(home, id)?;
    let p = &doc["preview"];
    let pick = |k: &str| [text(&doc["payload"][k]), text(&p[k])].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
    let to = [text(&p["to"]), text(&doc["payload"]["to"])].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
    let cc = pick("cc");
    let msg = Msg {
        id: id.to_string(),
        to: if cc.is_empty() { to } else { format!("{to} (cc {cc})") },
        channel: "email".into(),
        from: [text(&p["from"]), text(&p["from_acct"]), text(&doc["payload"]["from"])].into_iter().find(|s| !s.is_empty()).unwrap_or_default(),
        subject: pick("subject"),
        body: pick("body"),
        state: "waiting for you".into(),
    };
    Some((msg, p["outbound"].clone()))
}

/// A held outbound request (`OUT-<n>`).
fn outbound(conn: &Connection, id: &str) -> Option<(Msg, Value)> {
    let n: i64 = id.trim_start_matches("OUT-").parse().ok()?;
    let v = super::outbound::get_in(conn, n).ok().flatten()?;
    let action = [text(&v["channel"]), text(&v["action"])].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    let msg = Msg {
        id: id.to_string(),
        to: [text(&v["to"]), text(&v["target_url"])].into_iter().find(|s| !s.is_empty()).unwrap_or_default(),
        channel: action,
        from: text(&v["account"]),
        subject: text(&v["context"]["subject"]),
        body: text(&v["text"]),
        state: state_words(&text(&v["state"])),
    };
    Some((msg, v["context"].clone()))
}

fn state_words(s: &str) -> String {
    match s {
        "held" | "drafted" => "waiting for you".into(),
        "planned" => "not written yet".into(),
        "approved" => "already approved".into(),
        "done" | "sent" => "already sent".into(),
        "skipped" | "rejected" | "withdrawn" => format!("{s}, not going out"),
        other => other.to_string(),
    }
}

/// A CRM touch (`TCH-<n>`), with its contact by name.
fn touch(conn: &Connection, id: &str) -> Option<Msg> {
    let (channel, action, body, url, status, contact): (String, String, String, String, String, String) = conn
        .query_row(
            "SELECT channel, action, body, target_url, status, contact_id FROM crm_touches WHERE id = ?1 AND deleted IS NULL",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()
        .ok()
        .flatten()?;
    let who = contact_name(conn, &contact, &channel);
    // An email touch keeps its subject on the first line of the body.
    let (subject, body) = match body.trim_start().strip_prefix("Subject:") {
        Some(rest) => {
            let (s, b) = rest.split_once('\n').unwrap_or((rest, ""));
            (s.trim().to_string(), b.trim().to_string())
        }
        None => (String::new(), body),
    };
    Some(Msg {
        id: id.to_string(),
        to: if who.is_empty() { url } else { who },
        channel: if action.is_empty() || action == channel { channel } else { format!("{channel} {action}") },
        from: String::new(),
        subject,
        body,
        state: state_words(&status),
    })
}

fn contact_name(conn: &Connection, id: &str, channel: &str) -> String {
    let row: Option<(String, String, String, String)> = conn
        .query_row("SELECT name, role, company, email FROM crm_contacts WHERE id = ?1", [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()
        .ok()
        .flatten();
    let Some((name, role, company, email)) = row else { return String::new() };
    let job = match (role.trim(), company.trim()) {
        ("", "") => String::new(),
        ("", c) => format!(", {c}"),
        (r, "") => format!(", {r}"),
        (r, c) => format!(", {r} at {c}"),
    };
    let addr = if channel == "email" && !email.trim().is_empty() { format!(" <{}>", email.trim()) } else { String::new() };
    format!("{}{addr}{job}", name.trim())
}

/// `PREFIX-<n>` ids in `s`, in order, with "A-1 to A-9" ranges filled in. An
/// id cut off by an ellipsis ("TCH-81...") is not an id.
fn ids_in(s: &str, prefix: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut last: Option<(u64, usize)> = None;
    let mut at = 0;
    while let Some(i) = s[at..].find(prefix) {
        let start = at + i;
        let digits: String = s[start + prefix.len()..].chars().take_while(char::is_ascii_digit).collect();
        let end = start + prefix.len() + digits.len();
        at = end.max(start + prefix.len());
        let boundary = !s[..start].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric() || c == '-');
        let rest = &s[end..];
        let Ok(n) = digits.parse::<u64>() else { continue };
        if !boundary || rest.starts_with("...") || rest.starts_with('…') {
            last = None;
            continue;
        }
        if let Some((from, prev_end)) = last {
            let between = s[prev_end..start].trim();
            if ["to", "through", "-", "–", ".."].contains(&between) && n > from && n - from <= MAX_RANGE {
                for k in from + 1..n {
                    out.push(format!("{prefix}{k}"));
                }
            }
        }
        out.push(format!("{prefix}{n}"));
        last = Some((n, end));
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|x| seen.insert(x.clone()));
    out
}

/// Every stored-message id in `s`: held emails, outbound requests, CRM
/// touches and sequences.
pub fn refs_in(s: &str) -> Vec<String> {
    let mut out = approval_ids(s);
    for p in ["OUT-", "TCH-", "SEQ-"] {
        out.extend(ids_in(s, p));
    }
    out
}

/// The ids a structured ask names in `waiting_on.message` (a string or a list).
pub fn refs_of(waiting: &Value) -> Vec<String> {
    match waiting.get("message") {
        Some(Value::String(s)) => refs_in(s),
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).flat_map(refs_in).collect(),
        _ => Vec::new(),
    }
}

/// Does `id` name a message amux holds? Read only.
pub fn message_exists(conn: &Connection, home: &Path, id: &str) -> bool {
    if id.starts_with("apr_") {
        return super::email_approval::peek(home, id).is_some();
    }
    if id.starts_with("OUT-") {
        return outbound(conn, id).is_some();
    }
    if id.starts_with("TCH-") {
        return touch(conn, id).is_some();
    }
    if id.starts_with("SEQ-") {
        return conn
            .query_row("SELECT 1 FROM crm_sequences WHERE id = ?1 AND deleted IS NULL", [id], |_| Ok(()))
            .optional()
            .ok()
            .flatten()
            .is_some();
    }
    false
}

fn approval_ids(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in s.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if tok.starts_with("apr_") && super::email_approval::valid_id(tok) && !out.iter().any(|x| x == tok) {
            out.push(tok.to_string());
        }
    }
    out
}

/// Dollar amounts as the worker wrote them, each with its period if stated.
fn amounts_in_prose(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (i, _) in s.match_indices('$') {
        let num: String = s[i + 1..].chars().take_while(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | 'k' | 'K' | 'M')).collect();
        let num = num.trim_end_matches(['.', ',']);
        if !num.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        let rest = &s[i + 1 + num.len()..];
        let per = ["/mo", "/month", "/yr", "/year", " a month", " per month", " a year", " per year", " a day", " per day"]
            .iter()
            .filter(|p| rest.starts_with(**p))
            .max_by_key(|p| p.len())
            .copied()
            .unwrap_or("");
        let one = format!("${num}{per}");
        if !out.contains(&one) {
            out.push(one);
        }
    }
    out
}

/// Fields shared by every single message: who, how, from, subject, and what it
/// answers. A recipient or channel the record lacks is said to be missing.
fn message_fields(m: &Msg, ctx: &Value) -> Vec<Value> {
    let mut f = vec![
        field("To", &m.to, "the record names no recipient"),
        field("Channel", &m.channel, "the record names no channel"),
    ];
    if !m.from.is_empty() {
        f.push(field("From", &m.from, ""));
    }
    if !m.subject.is_empty() {
        f.push(field("Subject", &m.subject, ""));
    }
    f.push(field("Why", &text(&ctx["reason"]), "the worker gave no reason"));
    let parent = own_words(ctx["parent"]["text"].as_str().unwrap_or("")).to_string();
    if !parent.is_empty() {
        let (open, _) = opening(&parent, 300);
        let by = text(&ctx["parent"]["author"]);
        let open = open.split_whitespace().collect::<Vec<_>>().join(" ");
        f.push(field("It answers", &if by.is_empty() { open.clone() } else { format!("{by}: {open}") }, ""));
    }
    if m.state != "waiting for you" {
        f.push(field("State", &m.state, ""));
    }
    f
}

fn one(kind: &str, m: Msg, ctx: &Value) -> Value {
    json!({"kind": kind, "fields": message_fields(&m, ctx), "messages": [m.json(OPENING_ONE)], "total": 1})
}

/// Several messages on one card: what they are in total, and the first few.
fn many(conn: &Connection, ids: &[String]) -> Option<Value> {
    let found: Vec<Msg> = ids.iter().filter_map(|id| touch(conn, id)).collect();
    if found.is_empty() {
        return None;
    }
    if found.len() == 1 && ids.len() == 1 {
        let m = found.into_iter().next()?;
        return Some(one("message", m, &Value::Null));
    }
    let count = |f: &dyn Fn(&Msg) -> String| {
        let mut c: std::collections::BTreeMap<String, usize> = Default::default();
        for m in &found {
            *c.entry(f(m)).or_insert(0) += 1;
        }
        c.into_iter().filter(|(k, _)| !k.is_empty()).map(|(k, n)| format!("{n} {k}")).collect::<Vec<_>>().join(", ")
    };
    let names: Vec<&str> = found.iter().map(|m| m.to.as_str()).filter(|t| !t.is_empty()).collect();
    let more = names.len().saturating_sub(SHOW);
    let mut to = names.iter().take(SHOW).copied().collect::<Vec<_>>().join("; ");
    if more > 0 {
        to = format!("{to}; and {more} more");
    }
    let mut fields = vec![
        field("To", &to, "the records name no recipient"),
        field("Channel", &count(&|m| m.channel.clone()), "the records name no channel"),
        field("State", &count(&|m| m.state.clone()), ""),
    ];
    if found.len() < ids.len() {
        fields.push(json!({"label": "Not found", "value": null,
            "missing": format!("{} of the {} messages named here have no stored record", ids.len() - found.len(), ids.len())}));
    }
    // The ones still waiting come first: they are what the answer changes.
    let mut order: Vec<&Msg> = found.iter().collect();
    order.sort_by_key(|m| m.state != "waiting for you");
    Some(json!({"kind": "messages", "fields": fields, "total": found.len(),
        "messages": order.iter().take(SHOW).map(|m| m.json(OPENING_MANY)).collect::<Vec<_>>()}))
}

/// A sequence approval: who is enrolled, and what each step sends.
fn sequence(conn: &Connection, seq: &str) -> Option<Value> {
    let sum = super::crm_seq_approval::summary(conn, seq)?;
    let people: Vec<String> = conn
        .prepare("SELECT contact_id FROM crm_enrollments WHERE sequence_id = ?1 AND status = 'active' ORDER BY created, contact_id")
        .and_then(|mut s| s.query_map([seq], |r| r.get::<_, String>(0))?.collect())
        .unwrap_or_default();
    let names: Vec<String> = people.iter().take(SHOW).map(|c| contact_name(conn, c, "")).filter(|n| !n.is_empty()).collect();
    let mut to = names.join("; ");
    if people.len() > names.len() {
        to = format!("{} people{}", people.len(), if to.is_empty() { String::new() } else { format!(", including {to}") });
    }
    let by = sum["by_channel"].as_object().map(|o| o.iter().map(|(k, v)| format!("up to {v} on {k}")).collect::<Vec<_>>().join(", ")).unwrap_or_default();
    let mut from: Vec<String> = sum["mailboxes"].as_array().into_iter().flatten().map(|m| text(&m["address"])).collect();
    from.extend(sum["accounts"].as_array().into_iter().flatten().map(|a| format!("{}: {}", text(&a["channel"]), text(&a["how"]))));
    let fields = vec![
        field("To", &to, "nobody is enrolled yet"),
        field("Channel", &by, "no step sends anything"),
        field("From", &from.join("; "), "no mailbox or account is set"),
        field("When", &text(&sum["send"]["window"]), "no send window is recorded"),
    ];
    let mut messages = Vec::new();
    let steps = sum["steps"].as_array().cloned().unwrap_or_default();
    let total = steps.iter().filter(|s| s["outward"] == true).count();
    for s in steps.iter().filter(|s| s["outward"] == true).take(SHOW) {
        let n = s["step"].as_i64().unwrap_or(0);
        let what = [text(&s["channel"]), text(&s["action"])].join(" ");
        // The step's own template, else a message already written for it.
        let mut body = text(&s["template"]);
        let mut from = "template, filled in per person";
        if body.is_empty() {
            body = conn
                .query_row(
                    "SELECT body FROM crm_touches WHERE sequence = ?1 AND step = ?2 AND body <> '' AND deleted IS NULL ORDER BY status = 'drafted' DESC, id LIMIT 1",
                    rusqlite::params![seq, n],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten()
                .unwrap_or_default();
            from = "one already written for this step";
        }
        let (open, cut) = opening(&body, OPENING_MANY * 2);
        // A like, a follow or a bare connect has no text to show.
        let silent = matches!(text(&s["action"]).as_str(), "like" | "follow");
        messages.push(json!({
            "id": format!("step {n}"), "to": format!("up to {} people", s["would_go"]), "channel": what.trim(),
            "from": "", "subject": "", "state": if open.is_empty() { "" } else { from },
            "opening": if silent { json!("(no text: this step only does the action)") } else if open.is_empty() { Value::Null } else { json!(open) },
            "whole": !cut,
        }));
    }
    Some(json!({"kind": "sequence", "fields": fields, "messages": messages, "total": total}))
}

/// A charge above a card's limit, from its grant (kind `vault_spend`). Only the
/// charge itself is read: never the stored card it would use.
fn charge(home: &Path, id: &str, meta: &Value, expires: Option<f64>, now: f64) -> Value {
    let doc = super::grants::peek(home, id).unwrap_or(Value::Null);
    let p = &doc["payload"];
    let amount = p["amount_usd"].as_f64().or_else(|| meta["amount_usd"].as_f64());
    let cur = [text(&p["currency"]), text(&meta["currency"])].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
    let payee = [text(&p["merchant"]), text(&meta["merchant"])].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
    let nothing = match expires {
        Some(t) if t <= now => "Nothing is charged. This request has already lapsed.".to_string(),
        Some(t) => format!("Nothing is charged. The request lapses in {} minutes.", ((t - now) / 60.0).ceil() as i64),
        None => "Nothing is charged. No deadline is recorded, so the request keeps waiting.".to_string(),
    };
    json!({"kind": "money", "messages": [], "total": 0, "fields": [
        field("Amount", &amount.map(|a| format!("{cur} {a:.2}").trim().to_string()).unwrap_or_default(), "the record has no amount"),
        field("Paid to", &payee, "the record names nobody"),
        field("For", &text(&p["purpose"]), "the record gives no purpose"),
        field("If you do nothing", &nothing, ""),
    ]})
}

/// A money ask with no charge behind it: a worker's question. Its amount and
/// payee are not fields anywhere, so they are reported missing, with any
/// amount the worker wrote quoted as the worker's words.
fn money_ask(q: &str, desc: &str, w: &Value) -> Value {
    let given = |k: &str| match w.get(k) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let (amount, payee, purpose) = (given("amount"), given("payee"), given("purpose"));
    if !amount.is_empty() || !payee.is_empty() || !purpose.is_empty() {
        let nothing = given("if_nothing");
        return json!({"kind": "money", "messages": [], "total": 0, "fields": [
            field("Amount", &amount, "the request does not state an amount"),
            field("Paid to", &payee, "the request names nobody"),
            field("For", &purpose, "the request gives no purpose"),
            field("If you do nothing", if nothing.is_empty() { "Nothing is paid. No deadline is recorded, so the request keeps waiting." } else { &nothing }, ""),
        ]});
    }
    let found = [q, desc].into_iter().map(amounts_in_prose).find(|v| !v.is_empty()).unwrap_or_default();
    let missing = if found.is_empty() {
        "the request does not state an amount".to_string()
    } else {
        format!("not recorded as a charge; the request mentions {}", found.iter().take(4).cloned().collect::<Vec<_>>().join(", "))
    };
    json!({"kind": "money", "messages": [], "total": 0, "fields": [
        field("Amount", "", &missing),
        field("Paid to", "", "not recorded; see the request"),
        field("For", q, "the request gives no purpose"),
        field("If you do nothing", "Nothing is paid. No deadline is recorded, so the request keeps waiting.", ""),
    ]})
}

/// A link a worker wants to open to people outside.
fn publish(home: &Path, id: &str) -> Option<Value> {
    let l = super::static_files::public_links::pending_view(home, id)?;
    let path = text(&l["path"]);
    let look = if path.is_empty() {
        String::new()
    } else {
        let base = super::static_files::public_links::public_url(home).unwrap_or_default();
        format!("{}/f{path}", base.trim_end_matches('/'))
    };
    let what = match (path.rsplit('/').next().unwrap_or(""), l["port"].as_u64().unwrap_or(0)) {
        ("", 0) => String::new(),
        ("", p) => format!("the app running on port {p}"),
        (name, _) => name.to_string(),
    };
    Some(json!({"kind": "publish", "messages": [], "total": 0, "fields": [
        field("Title", &text(&l["title"]), "the worker gave no title"),
        field("What it opens", &what, "the record names no file or app"),
        field("Who can see it", if l["public"] == true { "Anyone who has the link, with no sign-in" } else { "Only people signed in to amux" }, ""),
        field("Look at it first", &look, "it is an app, so there is no file to open"),
        field("If you do nothing", "The link stays closed and nobody can open it.", ""),
    ]}))
}

/// The record behind `row`, or None when the card is not a send or a spend.
///
/// `follow_text` allows records the card only names in its words (`TCH-816`).
/// Off for a member with a limited view, who may see the card but not every
/// contact a worker could write into it.
pub fn of_card(conn: &Connection, home: &Path, row: &bs::IssueRow, follow_text: bool, now: f64) -> Option<Value> {
    let reason = super::needs_you_head::reason_of(row.ask_type.as_deref(), row.source.as_deref());
    let link = super::approval_cards::for_card_in(conn, &row.id).ok().flatten();
    let gone = |kind: &str| {
        json!({"kind": kind, "messages": [], "total": 0, "fields": [
            field("Message", "", "no longer held: it was already sent, rejected, withdrawn or it lapsed")]})
    };
    let mut out = if let Some(l) = &link {
        match l.kind.as_str() {
            "email" => Some(email(home, &l.item_id).map(|(m, c)| one("message", m, &c)).unwrap_or_else(|| gone("message"))),
            "outbound" => Some(outbound(conn, &l.item_id).map(|(m, c)| one("message", m, &c)).unwrap_or_else(|| gone("message"))),
            "chat" | "social" => {
                let c = &l.meta["outbound"];
                let m = Msg {
                    id: l.item_id.clone(),
                    to: text(&c["to"]),
                    channel: [text(&c["channel"]), text(&c["action"])].join(" ").trim().to_string(),
                    from: text(&c["account"]),
                    subject: text(&c["subject"]),
                    body: text(&c["text"]),
                    state: "waiting for you".into(),
                };
                let mut v = one("message", m, c);
                if l.kind == "social" {
                    v["fields"][0] = field("To", "Everyone who follows or finds the account", "");
                }
                Some(v)
            }
            "crm" => match l.item_id.strip_prefix("seq:") {
                Some(seq) => sequence(conn, seq),
                None => {
                    let ids: Vec<String> = l.meta["touches"].as_array().into_iter().flatten().map(text).filter(|t| !t.is_empty()).collect();
                    many(conn, &ids)
                }
            },
            "grant" => Some(charge(home, &l.item_id, &l.meta, l.expires_at, now)),
            "publish" => publish(home, &l.item_id),
            _ => None,
        }
    } else {
        None
    };
    let w: Value = row.waiting_on.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
    if out.is_none() && link.is_none() {
        let q = [row.ask_question.as_deref().unwrap_or(""), row.title.as_str()].join("\n");
        out = match reason {
            Some("money") => Some(money_ask(row.ask_question.as_deref().filter(|q| !q.trim().is_empty()).unwrap_or(&row.title), &row.desc, &w)),
            // The message the ask names in waiting_on is shown even to a
            // limited viewer: the worker pointed the card at it.
            Some("outreach") if !refs_of(&w).is_empty() => named(conn, home, &refs_of(&w)),
            Some("outreach") if follow_text => named_in_text(conn, home, &q).or_else(|| named_in_text(conn, home, &row.desc)).or_else(|| {
                Some(json!({"kind": "unrecorded", "messages": [], "total": 0, "fields": [
                    field("To", "", "this card names no stored message"),
                    field("Message", "", "no stored text; ask the worker to show the message before you answer")]}))
            }),
            _ => None,
        };
    }
    let mut v = out?;
    let options: Vec<String> = w.get("options").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).map(str::trim).filter(|o| !o.is_empty()).map(str::to_string).collect();
    if options.len() >= 2 {
        v["options"] = json!(options);
    }
    v["text"] = json!(as_text(&v));
    v["measured"] = json!(true);
    v["n_considered"] = json!(v["total"].as_u64().unwrap_or(0).max(1));
    Some(v)
}

/// The messages a card names in its words: held emails, outbound requests,
/// then CRM touches.
fn named_in_text(conn: &Connection, home: &Path, s: &str) -> Option<Value> {
    named(conn, home, &refs_in(s))
}

/// The record for a list of message ids: a held email or outbound request
/// first, then a sequence, then the CRM touches as one batch.
fn named(conn: &Connection, home: &Path, refs: &[String]) -> Option<Value> {
    if let Some((m, c)) = refs.iter().filter(|r| r.starts_with("apr_")).find_map(|id| email(home, id)) {
        return Some(one("message", m, &c));
    }
    if let Some((m, c)) = refs.iter().filter(|r| r.starts_with("OUT-")).find_map(|id| outbound(conn, id)) {
        return Some(one("message", m, &c));
    }
    if let Some(v) = refs.iter().filter(|r| r.starts_with("SEQ-")).find_map(|id| sequence(conn, id)) {
        return Some(v);
    }
    let touches: Vec<String> = refs.iter().filter(|r| r.starts_with("TCH-")).cloned().collect();
    many(conn, &touches)
}

/// The record as plain lines, for anything that reads the card as text.
pub fn as_text(v: &Value) -> String {
    let mut out = String::new();
    for f in v["fields"].as_array().into_iter().flatten() {
        match f["value"].as_str() {
            Some(x) => out.push_str(&format!("{}: {x}\n", text(&f["label"]))),
            None => out.push_str(&format!("{}: missing ({})\n", text(&f["label"]), text(&f["missing"]))),
        }
    }
    let msgs = v["messages"].as_array().cloned().unwrap_or_default();
    let total = v["total"].as_u64().unwrap_or(0) as usize;
    for m in &msgs {
        let head = match (msgs.len() == 1 && total == 1, m["whole"] == true) {
            (true, true) => "The whole message".to_string(),
            (true, false) => "How the message starts".to_string(),
            _ => {
                let mut h = [text(&m["channel"]), text(&m["to"])].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" to ");
                if !text(&m["subject"]).is_empty() {
                    h.push_str(&format!(", subject \"{}\"", text(&m["subject"])));
                }
                if !text(&m["state"]).is_empty() {
                    h.push_str(&format!(" ({})", text(&m["state"])));
                }
                h
            }
        };
        out.push_str(&format!("\n{head}:\n{}\n", m["opening"].as_str().unwrap_or("missing (no text is stored for it yet)")));
    }
    if total > msgs.len() && !msgs.is_empty() {
        out.push_str(&format!("\nand {} more not shown here.\n", total - msgs.len()));
    }
    if let Some(opts) = v["options"].as_array() {
        out.push_str("\nChoose one:\n");
        for (i, o) in opts.iter().enumerate() {
            out.push_str(&format!("{}. {}\n", i + 1, o.as_str().unwrap_or("")));
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (tempfile::TempDir, crate::db::SharedStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        store
            .write(|c| {
                c.execute_batch(
                    "INSERT INTO crm_contacts(id,name,company,role,email,created,updated) VALUES
                       ('PPL-1','Jo Field','Acme','CTO','jo@acme.test',1,1),('PPL-2','Sam Rae','Birch','','sam@birch.test',1,1);
                     INSERT INTO crm_touches(id,contact_id,channel,action,body,status,created,updated) VALUES
                       ('TCH-10','PPL-1','linkedin','dm','Hi Jo, saw your talk on search.','drafted',1,1),
                       ('TCH-11','PPL-2','linkedin','connect','Hi Sam, we met in Austin.','drafted',1,1),
                       ('TCH-12','PPL-2','email','email','Subject: Auction Memory\nHi Sam, a short note.','done',1,1);
                     INSERT INTO outbound_requests(worker,channel,action,account,recipient,body,created_at) VALUES
                       ('w','whatsapp','message','me','+15550100','See you at noon.',1);",
                )?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .unwrap();
        (dir, store)
    }

    fn row(kind: &str, q: &str) -> bs::IssueRow {
        bs::IssueRow { id: "X-1".into(), title: "t".into(), ask_type: Some(kind.into()), ask_question: Some(q.into()), status: "needsyou".into(), ..Default::default() }
    }

    fn value(v: &Value, label: &str) -> Value {
        v["fields"].as_array().unwrap().iter().find(|f| f["label"] == label).cloned().unwrap_or_else(|| panic!("no {label} in {v}"))
    }

    fn link(store: &crate::db::SharedStore, kind: &'static str, item: &str, meta: Value) {
        let (item, meta) = (item.to_string(), meta.to_string());
        store
            .write(move |c| {
                c.execute(
                    "INSERT INTO _amux_approval_cards(approval_ref,kind,item_id,card_id,requester,meta,filed_at) VALUES(?1,?2,?3,'X-1','w',?4,1)",
                    rusqlite::params![format!("{kind}:{item}"), kind, item, meta],
                )?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .unwrap();
    }

    #[test]
    fn a_held_email_shows_who_gets_it_and_its_own_words_and_is_left_as_it_was() {
        let (home, store) = db();
        let id = "apr_00000000000000aa";
        let body = format!("Hi Jo,\n\nTuesday at 3 works.\n\n{}\nOn Mon, Jo wrote:\n> OLD THREAD", "More. ".repeat(20));
        std::fs::create_dir_all(home.path().join("email-approvals")).unwrap();
        let file = home.path().join(format!("email-approvals/{id}.json"));
        let doc = json!({"id": id, "session": "w", "created": 1.0, "preview": {"to": "jo@acme.test", "subject": "Re: Tuesday", "body": body}, "payload": {"to": "jo@acme.test", "body": body}});
        std::fs::write(&file, doc.to_string()).unwrap();
        let before = std::fs::read(&file).unwrap();
        link(&store, "email", id, json!({}));
        let v = of_card(&store.read().unwrap(), home.path(), &row("customer_outbound", "Send w's reply?"), true, 10.0).unwrap();
        assert_eq!(value(&v, "To")["value"], "jo@acme.test");
        assert_eq!(value(&v, "Channel")["value"], "email");
        assert_eq!(value(&v, "Why")["missing"], "the worker gave no reason", "an absent field says so");
        let open = v["messages"][0]["opening"].as_str().unwrap();
        assert!(open.contains("Tuesday at 3 works.") && !open.contains("OLD THREAD"), "{open}");
        assert_eq!(std::fs::read(&file).unwrap(), before, "reading a held email never changes it");
        assert_eq!(std::fs::read_dir(home.path().join("email-approvals")).unwrap().count(), 1);
    }

    #[test]
    fn a_card_that_only_names_crm_messages_shows_them() {
        let (home, store) = db();
        let conn = store.read().unwrap();
        let v = of_card(&conn, home.path(), &row("customer_outbound", "TCH-10 to TCH-12 need your approval?"), true, 1.0).unwrap();
        assert_eq!(v["total"], 3, "{v}");
        let t = v["text"].as_str().unwrap();
        for want in ["Jo Field, CTO at Acme", "Hi Jo, saw your talk", "linkedin dm", "1 already sent, 2 waiting for you"] {
            assert!(t.contains(want), "{want} not in {t}");
        }
        assert_eq!(v["messages"][2]["subject"], "Auction Memory", "what is still waiting comes first");
        assert!(ids_in("(TCH-81...) and TCH-9…", "TCH-").is_empty(), "a cut-off id is not an id");
        // A member with a limited view gets no contact a worker only named.
        assert!(of_card(&conn, home.path(), &row("customer_outbound", "TCH-10?"), false, 1.0).is_none());
        let none = of_card(&conn, home.path(), &row("customer_outbound", "Send the note?"), true, 1.0).unwrap();
        assert!(value(&none, "To")["value"].is_null() && none["text"].as_str().unwrap().contains("missing"));
    }

    #[test]
    fn an_outbound_request_shows_and_stays_held() {
        let (home, store) = db();
        link(&store, "outbound", "OUT-1", json!({}));
        let conn = store.read().unwrap();
        let v = of_card(&conn, home.path(), &row("customer_outbound", "Send it?"), true, 1.0).unwrap();
        assert_eq!(value(&v, "To")["value"], "+15550100");
        assert_eq!(v["messages"][0]["opening"], "See you at noon.");
        assert_eq!(conn.query_row("SELECT state FROM outbound_requests", [], |r| r.get::<_, String>(0)).unwrap(), "held");
    }

    #[test]
    fn a_charge_shows_amount_payee_purpose_and_silence_and_never_guesses() {
        let (home, store) = db();
        let g = super::super::grants::create_grant(home.path(), "vault_spend", "w", "s", json!({"amount_usd": 45.0, "currency": "USD", "merchant": "Acme Hosting", "purpose": "monthly plan", "item": "SECRET-ITEM"})).unwrap();
        link(&store, "grant", &g, json!({"amount_usd": 45.0, "merchant": "Acme Hosting", "currency": "USD"}));
        let conn = store.read().unwrap();
        let v = of_card(&conn, home.path(), &row("budget", "Let w charge it?"), true, 1.0).unwrap();
        assert_eq!(value(&v, "Amount")["value"], "USD 45.00");
        assert_eq!(value(&v, "Paid to")["value"], "Acme Hosting");
        assert_eq!(value(&v, "For")["value"], "monthly plan");
        assert!(value(&v, "If you do nothing")["value"].as_str().unwrap().starts_with("Nothing is charged."));
        assert!(!v.to_string().contains("SECRET-ITEM"), "the stored card is never named");
        assert!(super::super::grants::peek(home.path(), &g).is_some(), "still pending");
        // A worker's question is not a charge: its number is quoted, not reported.
        let ask = money_ask("May I buy a phone line (about $5 a month)?", "", &Value::Null);
        assert!(value(&ask, "Amount")["value"].is_null());
        assert!(value(&ask, "Amount")["missing"].as_str().unwrap().contains("mentions $5 a month"));
        assert!(value(&ask, "Paid to")["value"].is_null());
    }

    #[test]
    fn a_sequence_shows_people_and_step_copy() {
        let (home, store) = db();
        store
            .write(|c| {
                c.execute_batch(
                    "INSERT INTO crm_sequences(id,name,steps,created,updated) VALUES('SEQ-1','Launch','[{\"day\":0,\"channel\":\"x\",\"action\":\"dm\",\"template\":\"Hi, thanks for the star.\"}]',1,1);
                     INSERT INTO crm_enrollments(sequence_id,contact_id,created,updated) VALUES('SEQ-1','PPL-1',1,1);",
                )?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .unwrap();
        link(&store, "crm", "seq:SEQ-1", json!({}));
        let r = bs::IssueRow { source: Some("approval:crm".into()), ..row("decision", "Approve it?") };
        let v = of_card(&store.read().unwrap(), home.path(), &r, true, 1.0).unwrap();
        let t = v["text"].as_str().unwrap();
        assert!(t.contains("Jo Field") && t.contains("Hi, thanks for the star.") && t.contains("up to 1 on x"), "{t}");
    }

    #[test]
    fn a_structured_ask_shows_its_fields_options_and_every_message_of_a_batch() {
        let (home, store) = db();
        let conn = store.read().unwrap();
        let mut r = row("budget", "Which line should I buy: (a) Tello or (b) Mint?");
        r.waiting_on = Some(json!({"amount": "$5 a month", "payee": "Tello", "purpose": "a second iMessage line", "options": ["Tello", "Mint"]}).to_string());
        let v = of_card(&conn, home.path(), &r, true, 1.0).unwrap();
        assert_eq!(value(&v, "Amount")["value"], "$5 a month");
        assert_eq!(value(&v, "Paid to")["value"], "Tello");
        assert_eq!(v["options"], json!(["Tello", "Mint"]));
        assert!(v["text"].as_str().unwrap().contains("2. Mint"));
        // A batch lists every message, not the first five.
        let ids: Vec<String> = ["TCH-10", "TCH-11", "TCH-12"].iter().map(|s| s.to_string()).collect();
        assert_eq!(many(&conn, &ids).unwrap()["messages"].as_array().unwrap().len(), 3);
        let mut o = row("customer_outbound", "Send it?");
        o.waiting_on = Some(json!({"message": "OUT-1"}).to_string());
        assert_eq!(value(&of_card(&conn, home.path(), &o, false, 1.0).unwrap(), "To")["value"], "+15550100",
            "the message the ask points at is shown even to a limited viewer");
        assert!(message_exists(&conn, home.path(), "TCH-10") && !message_exists(&conn, home.path(), "TCH-99"));
    }

    /// Renders saved cards with their records for scripts/needs_you_eval.py:
    /// NEEDS_YOU_RECORD_HOME holds copies of the records, never the live store.
    #[test]
    #[ignore]
    fn render_saved_records() {
        let (Ok(home), Ok(inp), Ok(out)) = (std::env::var("NEEDS_YOU_RECORD_HOME"), std::env::var("NEEDS_YOU_RENDER_IN"), std::env::var("NEEDS_YOU_RENDER_OUT")) else {
            return;
        };
        let home = std::path::PathBuf::from(home);
        let _g = crate::api::settings::test_env::set_home(&home);
        let store = crate::db::Store::open(&home.join("records.db")).unwrap();
        let conn = store.read().unwrap();
        let cards: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(inp).unwrap()).unwrap();
        let s = |c: &Value, k: &str| c[k].as_str().map(str::to_string);
        let done: Vec<Value> = cards
            .iter()
            .map(|c| {
                let mut r = bs::IssueRow {
                    id: s(c, "id").unwrap_or_default(), title: s(c, "title").unwrap_or_default(), desc: s(c, "desc").unwrap_or_default(),
                    session: s(c, "session"), ask_type: s(c, "ask_type"), ask_question: s(c, "ask_question"), ask_unblocks: s(c, "ask_unblocks"),
                    source: s(c, "source"), status: "needsyou".into(), ..Default::default()
                };
                let p = super::super::needs_you_head::prepare(&super::super::needs_you_head::Facts::of_row(&r));
                let (title, desc) = (p.title, p.desc);
                let rec = of_card(&conn, &home, &r, true, crate::config::now_f64());
                r.desc.clear();
                let shown = rec.as_ref().map(|v| format!("What you are deciding\n{}\n\n", text(&v["text"]))).unwrap_or_default();
                json!({"id": r.id, "title": title, "desc": format!("{shown}{desc}"), "record": rec.map(|v| v["kind"].clone())})
            })
            .collect();
        std::fs::write(out, serde_json::to_string(&done).unwrap()).unwrap();
    }
}
