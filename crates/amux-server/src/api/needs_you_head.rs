//! The plain head on every needs-you card (owner, 2026-12-20: "board items that
//! need you need to be more explicit on what it is ... if ur a user with no
//! context can u understand and make a decision").
//!
//! A sample of 12 of the 261 open needs-you cards failed that test: titles
//! like "May X proceed with this: ...", bare shas and patch-ids, and no line
//! saying what yes or no would do. Every card that enters `needsyou` now gets
//! one fixed head, built here and nowhere else:
//!
//! ```text
//! Decide: <the question, naming the concrete thing>
//! Why it is yours: <money / outside send / owner-only access / your call>
//! Yes means: ...
//! No means: ...
//! If you do nothing: ...
//! Act here: <dashboard link>
//! ```
//!
//! Two doors call [`prepare`]: `board_store::create_issue` (every filer: the
//! turn-end classifier, held email and outbound, land approvals, schedule
//! failures, agents) and the board PATCH into `needsyou`. Template cards are
//! computed from their typed ask; only classifier asks, whose question is a
//! worker's free text, get one helper-model rewrite ([`rewrite_with_model`]).
//! The original text always stays below the head. Grep `needs_you_head` in
//! server-rs.log for the verdicts.

use serde_json::Value;

use crate::db::board_store as bs;

use super::AppState;

/// Tag set once a classifier card's head was rewritten by the helper model.
pub const REWRITTEN_TAG: &str = "needs-you-head-model";
/// Upper bound on helper-model rewrites per backfill pass (per server start).
pub const REWRITE_CAP_KEY: &str = "AMUX_NEEDSYOU_REWRITE_CAP";
const DEFAULT_REWRITE_CAP: usize = 100;

// ── Admission: needs-you is for money and outside sends only ───────────────
//
// Owner, 2026-12-20: "The bar for needs:you is still much too low it should
// only needs you for money and outbound comms". One scoped setting decides,
// AMUX_BOARD_BLOCK_REASONS (worker > group > global > process env, default
// "money,outreach"), read through the backlog-park rule's own reader
// (api/board_block_reasons.rs). Every door asks [`admitted`].

/// The scoped setting, owned by the backlog-park rule: one reader for both.
pub const BLOCK_REASONS_KEY: &str = crate::api::board_block_reasons::KEY;
/// The note a refused card carries back to its worker.
pub const RETURN_NOTE: &str = "decide this yourself; the owner is asked only about money or outside sends";

/// What the note does NOT do. Fewer questions to the owner is not a grant: the
/// standing limits on production data, credentials and other people's commits
/// still hold, so the worker picks a path that needs none of them.
pub const RETURN_LIMIT: &str = "This approves nothing: do not delete, overwrite or migrate production or customer data, use a credential you were not given, or push over someone else's commits. Pick a path that needs none of those, or leave that step undone and say so";

/// The reasons in force for `session`: `board_block_reasons::allowed_for`
/// (unset means money,outreach; an explicit empty value admits nothing).
pub fn allowed_reasons(session: Option<&str>) -> Vec<String> {
    crate::api::board_block_reasons::allowed_for(session.unwrap_or(""))
}

/// A path whose change moves money: billing, the payment vault, orders.
pub fn is_money_path(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    ["billing", "vault", "payment", "stripe", "order", "spend", "budget", "invoice"].iter().any(|k| p.contains(k))
}

/// Why a card would wait on the owner: `money`, `outreach`, or None (any
/// other reason, which the worker decides itself).
pub fn reason_of(ask_type: Option<&str>, source: Option<&str>) -> Option<&'static str> {
    let src = source.unwrap_or("");
    match ask_type.unwrap_or("").to_ascii_lowercase().as_str() {
        "budget" => return Some("money"),
        "customer_outbound" => return Some("outreach"),
        _ => {}
    }
    if src.starts_with("crm-demo:") {
        // A booked demo handed to the owner: a meeting with a customer.
        return Some("outreach");
    }
    if ["approval:email", "approval:outbound", "approval:crm", "approval:publish", "approval:chat", "approval:social", "bridge_reply"]
        .iter()
        .any(|p| src.starts_with(p))
    {
        return Some("outreach");
    }
    if ["approval:grant", "approval:payment", "approval:order", "approval:vault"]
        .iter()
        .any(|p| src.starts_with(p))
    {
        return Some("money");
    }
    None
}

/// May a card with this reason enter needs-you for `session`?
///
/// One exception, outside the setting: a production-change notice
/// (`a1_notice`, api/prod_change.rs). That gate reads the notice leaving
/// needs-you as the owner's approval, so filing it anywhere else would approve
/// a production change at once and skip the 30-minute veto window.
pub fn admitted(session: Option<&str>, ask_type: Option<&str>, source: Option<&str>) -> bool {
    if source == Some("a1_notice") {
        return true;
    }
    reason_of(ask_type, source).is_some_and(|r| allowed_reasons(session).iter().any(|a| a == r))
}

// ── Completeness: a needs-you ask must carry what the owner decides on ─────
//
// Owner, 2026-12-21: needs-you is only for money and outbound comms, and a
// card says explicitly what it needs. A worker's own ask (POST or PATCH into
// needsyou, or the turn-end classifier) is refused unless `waiting_on`
// carries the decision: a spend's amount, payee and purpose; an outside
// send's stored message; a choice's options. Asks amux builds from a stored
// record (held email, outbound, CRM, grants, land, ...) already carry it.

/// Sources whose ask amux builds itself from a stored record.
pub fn templated(source: Option<&str>) -> bool {
    let s = source.unwrap_or("");
    s.starts_with("approval:")
        || s.starts_with("crm-demo:")
        || matches!(s, "bridge_reply" | "land_approval" | "a1_notice" | "steering_draft_hold" | "schedule-authority" | "capabilities")
}

/// Does a question offer the owner a choice of lettered or numbered options?
pub fn offers_options(q: &str) -> bool {
    let l = q.to_ascii_lowercase();
    (l.contains("(a)") && l.contains("(b)")) || (l.contains("(1)") && l.contains("(2)")) || (l.contains("option 1") && l.contains("option 2"))
}

/// How to send a complete ask, in every refusal.
pub const ASK_HOW: &str = "Send the decision in waiting_on with the move into needsyou. \
A spend: {\"amount\": \"$40 a month\", \"payee\": \"who is paid\", \"purpose\": \"what it buys\"}. \
An outside send: hold the message first (POST /api/outbound, a CRM touch, or /api/email/send, which files the owner's card itself), \
and a card of your own names it: {\"message\": \"OUT-12\"} (or TCH-, SEQ-, apr_ ids). \
A choice: {\"options\": [\"first\", \"second\"]}, shown to the owner as buttons.";

/// What a needs-you ask lacks to be decided from the card alone: field names
/// (`amount`, `payee`, `purpose`, `message`, `options`). Empty when complete,
/// when amux built the ask from a stored record, or when it is neither money
/// nor an outside send. Read only.
pub fn ask_gaps(
    conn: &rusqlite::Connection,
    home: &std::path::Path,
    ask_type: Option<&str>,
    source: Option<&str>,
    waiting: &Value,
    question: &str,
    desc: &str,
) -> Vec<&'static str> {
    if templated(source) {
        return Vec::new();
    }
    let given = |k: &str| match waiting.get(k) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let mut out = Vec::new();
    match reason_of(ask_type, source) {
        Some("money") => {
            if !given("amount").chars().any(|c| c.is_ascii_digit()) {
                out.push("amount");
            }
            if given("payee").is_empty() {
                out.push("payee");
            }
            if given("purpose").is_empty() {
                out.push("purpose");
            }
        }
        Some("outreach") => {
            let mut refs = super::needs_you_record::refs_of(waiting);
            if refs.is_empty() {
                refs = super::needs_you_record::refs_in(&format!("{question}\n{desc}"));
            }
            if !refs.iter().any(|r| super::needs_you_record::message_exists(conn, home, r)) {
                out.push("message");
            }
        }
        _ => return out,
    }
    let options = waiting.get("options").and_then(Value::as_array)
        .map(|a| a.iter().filter(|o| o.as_str().is_some_and(|s| !s.trim().is_empty())).count())
        .unwrap_or(0);
    if offers_options(question) && options < 2 {
        out.push("options");
    }
    out
}

/// Is `creator` the owner (a dashboard write has no worker name)?
pub fn owner_authored(creator: &str) -> bool {
    let c = creator.trim();
    let c = c.split(" (claimed").next().unwrap_or(c).trim();
    c.is_empty()
        || c == "api-anonymous"
        || c.eq_ignore_ascii_case("owner")
        || c.eq_ignore_ascii_case("dashboard")
        || c.eq_ignore_ascii_case(&crate::api::turn_end::owner_name())
}

/// The six lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub decide: String,
    pub why: String,
    pub yes: String,
    pub no: String,
    pub nothing: String,
    pub act: String,
}

impl Head {
    pub fn render(&self) -> String {
        format!(
            "Decide: {}\nWhy it is yours: {}\nYes means: {}\nNo means: {}\nIf you do nothing: {}\nAct here: {}\n",
            one_line(&self.decide),
            one_line(&self.why),
            one_line(&self.yes),
            one_line(&self.no),
            one_line(&self.nothing),
            self.act.trim()
        )
    }
}

/// What the formatter reads from a card, from either door.
#[derive(Debug, Clone, Default)]
pub struct Facts<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub desc: &'a str,
    pub session: Option<&'a str>,
    pub ask_type: Option<&'a str>,
    pub ask_question: Option<&'a str>,
    pub ask_unblocks: Option<&'a str>,
    pub source: Option<&'a str>,
}

impl<'a> Facts<'a> {
    pub fn of_row(r: &'a bs::IssueRow) -> Self {
        Facts {
            id: &r.id,
            title: &r.title,
            desc: &r.desc,
            session: r.session.as_deref(),
            ask_type: r.ask_type.as_deref(),
            ask_question: r.ask_question.as_deref(),
            ask_unblocks: r.ask_unblocks.as_deref(),
            source: r.source.as_deref(),
        }
    }
}

/// The result of formatting one card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    pub title: String,
    pub desc: String,
    /// The head was added (false: the card already had one).
    pub headed: bool,
    /// The title failed the rules and was replaced; the old one is in `desc`.
    pub retitled: bool,
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Does `desc` already start with the head?
pub fn has_head(desc: &str) -> bool {
    let d = desc.trim_start();
    d.starts_with("Decide:") && d.lines().take(8).any(|l| l.starts_with("Act here:"))
}

/// Split a headed desc into (head, rest). None when there is no head.
fn split_head(desc: &str) -> Option<(&str, &str)> {
    if !has_head(desc) {
        return None;
    }
    let d = desc.trim_start();
    let mut end = 0;
    for line in d.split_inclusive('\n') {
        end += line.len();
        if line.starts_with("Act here:") {
            break;
        }
    }
    Some((&d[..end], &d[end..]))
}

fn is_sha_like(tok: &str) -> bool {
    let t = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    (7..=64).contains(&t.len())
        && t.chars().all(|c| c.is_ascii_hexdigit())
        && t.chars().any(|c| c.is_ascii_digit())
        && t.chars().any(|c| c.is_ascii_alphabetic())
}

fn is_bare_id(tok: &str) -> bool {
    let t = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
    if t.starts_with("apr_") || t.starts_with("msg_") || t.starts_with("OUT-") {
        return true;
    }
    // AMUX-1234, SCHED-710, GC-268, MSG-27463.
    match t.split_once('-') {
        Some((p, n)) => {
            p.len() >= 2
                && p.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && p.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && !n.is_empty()
                && n.chars().all(|c| c.is_ascii_digit())
        }
        None => false,
    }
}

fn is_vague(tok: &str) -> bool {
    tok.trim_matches(|c: char| !c.is_ascii_alphabetic()).eq_ignore_ascii_case("this")
}

/// Why a title fails the rules: empty when it passes.
pub fn title_problems(title: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    let toks: Vec<&str> = title.split_whitespace().collect();
    if toks.iter().any(|t| is_vague(t)) {
        out.push("says_this");
    }
    if toks.iter().any(|t| is_sha_like(t)) {
        out.push("sha");
    }
    if toks.iter().any(|t| is_bare_id(t)) {
        out.push("bare_id");
    }
    let lower = title.to_ascii_lowercase();
    if lower.starts_with("owner ask (") || lower.contains("patch-id") || lower.contains("owner-gated") {
        out.push("jargon");
    }
    if toks.len() < 3 {
        out.push("too_short");
    }
    out
}

/// "May <lane> proceed with this: X?" -> "X?". Other text unchanged.
fn strip_wrapper(q: &str) -> &str {
    let t = q.trim();
    if let Some(i) = t.find(" proceed with this:") {
        if t.starts_with("May ") {
            return t[i + " proceed with this:".len()..].trim();
        }
    }
    t
}

/// A title with the banned tokens taken out, readable on its own.
pub fn clean_title(title: &str, fallback: &str, lane: &str) -> String {
    let mut t = title.trim();
    if let Some(rest) = t.strip_prefix("Owner ask (") {
        t = rest.split_once("): ").map(|x| x.1).unwrap_or(rest);
    }
    let t = strip_wrapper(t);
    let mut words: Vec<String> = Vec::new();
    let toks: Vec<&str> = t.split_whitespace().collect();
    for (i, w) in toks.iter().copied().enumerate() {
        if is_sha_like(w) || is_bare_id(w) {
            continue;
        }
        // "TCH-138 to TCH-169: the 32 touches" -> "the 32 touches".
        if ["to", "through", "and"].contains(&w) && i > 0 && is_bare_id(toks[i - 1]) && toks.get(i + 1).is_some_and(|n| is_bare_id(n)) {
            continue;
        }
        if is_vague(w) {
            let cap = w.starts_with('T');
            let tail: String = w.chars().skip(4).collect();
            words.push(format!("{}{tail}", if cap { "The" } else { "the" }));
            continue;
        }
        words.push(w.to_string());
    }
    let mut s = words.join(" ");
    s = s.replace("owner-gated change", "change to protected files").replace("()", "").replace(" by :", ":");
    s = s.replace(" ,", ",").replace("  ", " ").trim().trim_matches(|c| c == ':' || c == ',').trim().to_string();
    if !title_problems(&s).is_empty() && !fallback.trim().is_empty() && fallback != title {
        return clean_title(fallback, "", lane);
    }
    if s.split_whitespace().count() < 3 && !lane.is_empty() {
        s = format!("{lane} needs a decision: {s}");
    }
    s.chars().take(140).collect()
}

/// The dashboard address links are built from: the owner's learned/public
/// address, never localhost. Empty when amux has never seen the owner's
/// address, which leaves a path the dashboard resolves.
fn base_url() -> String {
    crate::api::static_files::public_links::public_url(&crate::config::amux_home())
        .unwrap_or_default()
        .trim_end_matches('/')
        .to_string()
}

/// A worker's `https://localhost:8824/...` opens nothing on the owner's phone:
/// write such links from the owner's address.
fn own_address(s: &str) -> String {
    let base = base_url();
    if base.is_empty() || !s.contains("://localhost") {
        return s.to_string();
    }
    s.split(' ')
        .map(|w| match w.find("https://localhost").or_else(|| w.find("http://localhost")) {
            Some(i) => {
                let after = &w[i..];
                let path = after.find("://").and_then(|p| after[p + 3..].find('/').map(|q| &after[p + 3 + q..])).unwrap_or("");
                format!("{}{base}{path}", &w[..i])
            }
            None => w.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn act_link(f: &Facts) -> String {
    let base = base_url();
    // A land approval has its own approval screen; send the owner straight there.
    for text in [f.ask_unblocks.unwrap_or(""), f.desc] {
        if let Some(i) = text.find("/#land-approve=") {
            let path: String = text[i..].chars().take_while(|c| !c.is_whitespace() && *c != ')').collect();
            let path = path.trim_end_matches(['.', ',']);
            return format!("{base}{path}");
        }
    }
    format!("{base}/#issue={}", f.id)
}

/// Compute the head from the card's typed ask. No model call.
pub fn derive(f: &Facts) -> Head {
    let lane = f.session.filter(|s| !s.is_empty()).unwrap_or("the worker");
    let src = f.source.unwrap_or("");
    let kind = f.ask_type.unwrap_or("").to_ascii_lowercase();
    let is_land = src == "land_approval";
    let reason = reason_of(f.ask_type, f.source);
    let is_send = reason == Some("outreach");
    let q = f.ask_question.map(strip_wrapper).filter(|q| !q.is_empty()).unwrap_or(f.title);
    let decide = if f.ask_question.is_some_and(|x| x.trim() != strip_wrapper(x)) {
        format!("Should {lane} go ahead with: {q}")
    } else {
        q.to_string()
    };
    let why = if is_land {
        "It changes files only you may approve (money, credentials or safety guards)."
    } else {
        match (reason, kind.as_str()) {
            (Some("money"), _) => "It spends money.",
            (Some("outreach"), _) => "It sends something to people outside the company.",
            (_, "budget") => "It spends money.",
            (_, "credential") => "It needs a secret or sign-in only you hold.",
            (_, "access") => "It needs access only you can grant.",
            (_, "external") => "It is waiting on someone outside the company.",
            (_, "judgment") => "It needs your judgment; the worker may not settle it alone.",
            _ => "Only you can make the call; the worker may not decide it alone.",
        }
    }
    .to_string();
    let yes = f
        .ask_unblocks
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(|u| u.to_string())
        .unwrap_or_else(|| format!("{lane} goes ahead exactly as asked."));
    let (no, nothing) = if is_land {
        (
            "Move the card to Discarded. The change does not land.".to_string(),
            "The change never lands and its author stays waiting.".to_string(),
        )
    } else if is_send {
        (
            "Reject it. Nothing is sent.".to_string(),
            "It stays held and is never sent.".to_string(),
        )
    } else {
        let no = match kind.as_str() {
            "budget" => format!("Nothing is spent. {lane} skips that step and says what it could not do."),
            "credential" | "access" => format!("{lane} works without it and reports what stays undone."),
            _ => format!("{lane} does not do it and takes another path, or drops that piece."),
        };
        (no, format!("The card waits here and {lane} stays blocked on that step."))
    };
    Head { decide: own_address(&decide), why, yes: own_address(&yes), no, nothing, act: act_link(f) }
}

/// Head + title for a card entering `needsyou`. Idempotent: a card that
/// already has a head and a passing title comes back unchanged.
pub fn prepare(f: &Facts) -> Prepared {
    let lane = f.session.unwrap_or("");
    let bad = title_problems(f.title);
    let (title, retitled) = if bad.is_empty() {
        (f.title.to_string(), false)
    } else {
        let fallback = f.ask_question.unwrap_or("");
        let t = clean_title(f.title, fallback, lane);
        if t == f.title {
            (t, false)
        } else {
            (t, true)
        }
    };
    if has_head(f.desc) {
        if retitled && !f.desc.contains("Original title:") {
            let (head, rest) = split_head(f.desc).unwrap_or(("", f.desc));
            let desc = format!("{head}Original title: {}\n{rest}", f.title);
            return Prepared { title, desc, headed: false, retitled };
        }
        return Prepared { title, desc: f.desc.to_string(), headed: false, retitled };
    }
    let head = derive(f).render();
    let orig = if retitled { format!("Original title: {}\n", f.title) } else { String::new() };
    let desc = format!("{head}{orig}\n{}", f.desc.trim_start());
    Prepared { title, desc, headed: true, retitled }
}

/// Apply [`prepare`] to a row in place. Returns what changed.
pub fn apply_to_row(row: &mut bs::IssueRow) -> Prepared {
    let p = prepare(&Facts::of_row(row));
    row.title = p.title.clone();
    row.desc = p.desc.clone();
    p
}

fn rewrite_cap() -> usize {
    crate::environment::resolve(crate::environment::Scope::Lane(""), REWRITE_CAP_KEY)
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_REWRITE_CAP)
}

/// The prompt for a classifier ask: rewrite the worker's free text into the
/// head's four judgment lines and a title.
fn rewrite_prompt(title: &str, desc: &str) -> String {
    format!(
        "A worker in an automated software company asked the owner something. The owner has no context.\n\
         Rewrite it so the owner can decide from the card alone. Plain words. Name the concrete thing \
         (the file, the email, the service, the amount), never \"this\". No commit hashes, no ticket ids, \
         no internal jargon. No em-dashes.\n\n\
         Reply with JSON only:\n\
         {{\"title\": \"<the decision, max 90 chars>\", \"decide\": \"<one question ending in ?>\", \
         \"yes\": \"<what happens if the owner says yes>\", \"no\": \"<what happens if the owner says no>\", \
         \"nothing\": \"<what happens if the owner never answers>\"}}\n\n\
         CARD TITLE: {title}\n\nCARD TEXT:\n{}\n",
        desc.chars().take(3000).collect::<String>()
    )
}

/// Parse and check the model's answer. None when anything is missing or the
/// title still breaks the rules.
pub fn parse_rewrite(answer: &str) -> Option<(String, String, String, String, String)> {
    let (s, e) = (answer.find('{')?, answer.rfind('}')?);
    let v: Value = serde_json::from_str(answer.get(s..=e)?).ok()?;
    let g = |k: &str| v[k].as_str().map(|x| one_line(x).replace('\u{2014}', ", ")).filter(|x| !x.is_empty());
    let (title, decide, yes, no, nothing) = (g("title")?, g("decide")?, g("yes")?, g("no")?, g("nothing")?);
    if !title_problems(&title).is_empty() {
        return None;
    }
    Some((title.chars().take(140).collect(), decide, yes, no, nothing))
}

/// One helper-model rewrite of a classifier ask's head and title. Keeps the
/// original title and text below. Returns the verdict it logged.
pub async fn rewrite_with_model(state: &AppState, id: &str) -> &'static str {
    let row = {
        let Ok(conn) = state.store.read() else { return "read_failed" };
        match bs::get_issue(&conn, id) {
            Ok(Some(r)) => r,
            _ => return "missing",
        }
    };
    if row.tags.iter().any(|t| t == REWRITTEN_TAG) || row.status != "needsyou" {
        return "skipped";
    }
    let base = prepare(&Facts::of_row(&row));
    let original_title = row.title.clone();
    let body = split_head(&base.desc).map(|x| x.1).unwrap_or(&base.desc).to_string();
    let answer = match crate::api::lookup::helper_answer(&rewrite_prompt(&original_title, &body)).await {
        Ok((_, text)) => text,
        Err((_, why)) => {
            tracing::warn!(card = id, verdict = "needs_you_head_model_failed", why = %why, "needs_you_head: helper model did not answer");
            return "model_failed";
        }
    };
    let Some((title, decide, yes, no, nothing)) = parse_rewrite(&answer) else {
        tracing::warn!(card = id, verdict = "needs_you_head_model_unusable", "needs_you_head: helper answer failed the title rules or was not JSON");
        return "model_unusable";
    };
    let f = Facts::of_row(&row);
    let derived = derive(&f);
    let head = Head { decide, why: derived.why, yes, no, nothing, act: derived.act }.render();
    let rest = body.trim_start().strip_prefix(&format!("Original title: {original_title}\n")).unwrap_or(body.trim_start()).to_string();
    let desc = format!("{head}Original title: {original_title}\n\n{}", rest.trim_start());
    let id_s = id.to_string();
    let res = state
        .store
        .write_async(move |conn| {
            let Some(mut r) = bs::get_issue(conn, &id_s)? else {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            };
            r.title = title;
            r.desc = desc;
            r.rev += 1;
            bs::save_patched(conn, &mut r)?;
            conn.execute(
                "INSERT OR IGNORE INTO issue_tags (issue_id, tag, added_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![id_s, REWRITTEN_TAG, crate::config::now_f64() as i64],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    match res {
        Ok(_) => {
            tracing::info!(card = id, verdict = "needs_you_head_model_rewritten", "needs_you_head: classifier ask rewritten by the helper model");
            "rewritten"
        }
        Err(e) => {
            tracing::warn!(card = id, verdict = "needs_you_head_write_failed", error = %e, "needs_you_head: rewrite not saved");
            "write_failed"
        }
    }
}

/// What the reconcile decides for one open needs-you card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disposition {
    /// The owner wrote it: left exactly as it is.
    OwnerUntouched,
    /// Money or an outside send: stays, with the head.
    Keep,
    /// Anything else: back to its worker as todo with [`RETURN_NOTE`].
    Return { to: Option<String> },
    /// A protected-file land request that is not money: off the board; it is
    /// approved at its `/#land-approve=` link.
    ArchiveLand,
}

/// "SCHED-710 is failing and its worker mixpeek-seo is paused" -> mixpeek-seo.
fn schedule_worker(text: &str) -> Option<String> {
    let i = text.find("its worker ")? + "its worker ".len();
    let w: String = text[i..].chars().take_while(|c| !c.is_whitespace()).collect();
    (!w.is_empty() && w != "(none)").then_some(w)
}

/// Does a land request's card list a money path among its files?
fn land_touches_money(desc: &str) -> bool {
    desc.lines().filter_map(|l| l.trim().strip_prefix("- ")).any(is_money_path)
}

/// Pure: the disposition of one open needs-you card.
pub fn disposition(row: &bs::IssueRow) -> Disposition {
    if owner_authored(&row.creator) {
        return Disposition::OwnerUntouched;
    }
    // A production change that failed its live check is held here on purpose
    // (prod_change::hold_on_failed_control). Returning it would lift the hold.
    if crate::api::prod_change::is_prod_change(&row.tags) {
        return Disposition::Keep;
    }
    let src = row.source.as_deref();
    if src == Some("land_approval") {
        return if land_touches_money(&row.desc) || row.ask_type.as_deref() == Some("budget") {
            Disposition::Keep
        } else {
            Disposition::ArchiveLand
        };
    }
    if admitted(row.session.as_deref(), row.ask_type.as_deref(), src) {
        return Disposition::Keep;
    }
    let to = row.session.clone().filter(|s| !s.is_empty()).or_else(|| {
        (src == Some("schedule_failure")).then(|| schedule_worker(&row.desc).or_else(|| schedule_worker(&row.title))).flatten()
    });
    Disposition::Return { to }
}

/// Apply a Return/ArchiveLand to a row in place (status, owner, note).
pub fn apply_disposition(row: &mut bs::IssueRow, d: &Disposition) {
    match d {
        Disposition::Return { to } => {
            row.status = "todo".into();
            if to.is_some() {
                row.session = to.clone();
            }
            if !row.desc.starts_with("Returned to the worker:") {
                row.desc = format!("Returned to the worker: {RETURN_NOTE}. {RETURN_LIMIT}.\n\n{}", row.desc);
            }
        }
        Disposition::ArchiveLand => {
            row.archived = 1;
            if !row.desc.starts_with("Off the board:") {
                row.desc = format!(
                    "Off the board: a protected-file change that is not money is approved at its link, not as a needs-you card.\n\n{}",
                    row.desc
                );
            }
        }
        Disposition::Keep | Disposition::OwnerUntouched => {}
    }
}

/// The one-time reconcile of open needs-you cards, run once per server start.
/// Keeps money and outside sends (with the head), returns everything else to
/// its worker as todo, takes non-money land requests off the board, leaves the
/// owner's own cards alone. Idempotent: a second run finds only kept cards,
/// already headed. Logs a verdict per card changed and a summary with
/// measured, n_considered and per-worker counts.
pub async fn backfill(state: AppState) {
    let rows: Vec<bs::IssueRow> = {
        let Ok(conn) = state.store.read() else {
            tracing::warn!(verdict = "needs_you_backfill_unmeasured", measured = false, why_unmeasured = "store read failed", "needs_you_head: backfill");
            return;
        };
        let ids: Vec<String> = conn
            .prepare("SELECT id FROM issues WHERE status='needsyou' AND deleted IS NULL AND COALESCE(archived,0)=0")
            .and_then(|mut st| st.query_map([], |r| r.get::<_, String>(0)).and_then(|m| m.collect()))
            .unwrap_or_default();
        ids.iter().filter_map(|id| bs::get_issue(&conn, id).ok().flatten()).collect()
    };
    let n_considered = rows.len();
    let (mut headed, mut retitled, mut unchanged, mut returned, mut archived, mut owner_left, mut failed_writes) =
        (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    let mut per_worker: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
    let mut classifier: Vec<String> = Vec::new();
    // Kept cards that would fail the completeness rule today. Listed only:
    // whether to send them back is the owner's call (2026-12-21).
    let mut incomplete: Vec<Value> = Vec::new();
    let home = crate::config::amux_home();
    for row in rows {
        let d = disposition(&row);
        let worker = row.session.clone().unwrap_or_else(|| "(none)".into());
        let (verdict, mut next) = match &d {
            Disposition::OwnerUntouched => {
                owner_left += 1;
                continue;
            }
            Disposition::Keep => {
                per_worker.entry(worker.clone()).or_default().0 += 1;
                let w: Value = row.waiting_on.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
                let q = row.ask_question.clone().unwrap_or_else(|| row.title.clone());
                let gaps = state.store.read().ok()
                    .map(|c| ask_gaps(&c, &home, row.ask_type.as_deref(), row.source.as_deref(), &w, &q, &row.desc))
                    .unwrap_or_default();
                if !gaps.is_empty() {
                    tracing::info!(card = %row.id, worker = %worker, missing = ?gaps, verdict = "needs_you_backfill_incomplete",
                        "needs_you_head: an open needs-you card would fail the completeness rule (listed, not moved)");
                    incomplete.push(serde_json::json!({"card": row.id, "worker": worker, "title": row.title, "missing": gaps}));
                }
                if row.source.as_deref() == Some("turn_end") && !row.tags.iter().any(|t| t == REWRITTEN_TAG) {
                    classifier.push(row.id.clone());
                }
                let mut next = row.clone();
                let p = apply_to_row(&mut next);
                if !p.headed && !p.retitled {
                    unchanged += 1;
                    continue;
                }
                headed += usize::from(p.headed);
                retitled += usize::from(p.retitled);
                ("needs_you_backfill_kept", next)
            }
            Disposition::Return { to } => {
                let who = to.clone().unwrap_or_else(|| worker.clone());
                per_worker.entry(who).or_default().1 += 1;
                let mut next = row.clone();
                apply_disposition(&mut next, &d);
                returned += 1;
                ("needs_you_backfill_returned", next)
            }
            Disposition::ArchiveLand => {
                per_worker.entry(worker.clone()).or_default().1 += 1;
                let mut next = row.clone();
                apply_disposition(&mut next, &d);
                archived += 1;
                ("needs_you_backfill_land_off_board", next)
            }
        };
        let id = row.id.clone();
        let status_changed = next.status != row.status;
        let expected_rev = row.rev;
        next.rev = row.rev + 1;
        let res = state
            .store
            .write_async(move |conn| {
                let Some(cur) = bs::get_issue(conn, &id)? else {
                    return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
                };
                // Only act on the card as read: a card moved meanwhile is left alone.
                if cur.status != "needsyou" || cur.rev != expected_rev {
                    return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
                }
                bs::save_patched(conn, &mut next)?;
                if status_changed {
                    bs::clear_needs_you_tags(conn, &id)?;
                }
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .await;
        match res {
            Ok(_) => tracing::info!(card = %row.id, worker = %worker, ask_type = row.ask_type.as_deref().unwrap_or("-"),
                source = row.source.as_deref().unwrap_or("-"), verdict, "needs_you_head: reconcile"),
            Err(e) => {
                failed_writes += 1;
                tracing::warn!(card = %row.id, error = %e, verdict = "needs_you_backfill_write_failed", "needs_you_head: reconcile write failed")
            }
        }
    }
    let cap = rewrite_cap();
    let (mut rewritten, mut model_calls, mut failed) = (0usize, 0usize, 0usize);
    for id in classifier.iter().take(cap) {
        model_calls += 1;
        match rewrite_with_model(&state, id).await {
            "rewritten" => rewritten += 1,
            "skipped" => model_calls -= 1,
            _ => failed += 1,
        }
    }
    let workers: serde_json::Map<String, Value> = per_worker
        .iter()
        .map(|(w, (k, r))| (w.clone(), serde_json::json!({"kept": k, "returned": r})))
        .collect();
    let kept = headed + unchanged;
    let per_worker_text = serde_json::Value::Object(workers.clone()).to_string();
    tracing::info!(
        verdict = "needs_you_backfill_done",
        measured = true,
        n_considered,
        kept,
        returned,
        incomplete = incomplete.len(),
        land_off_board = archived,
        owner_untouched = owner_left,
        headed,
        retitled,
        failed_writes,
        model_calls,
        rewritten,
        model_failed = failed,
        per_worker = %per_worker_text,
        "needs_you_head: reconcile of open needs-you cards"
    );
    let report = serde_json::json!({
        "measured": true, "n_considered": n_considered, "kept": kept, "returned": returned,
        "land_off_board": archived, "owner_untouched": owner_left, "headed": headed, "retitled": retitled,
        "failed_writes": failed_writes, "classifier_pending": classifier.len(), "rewrite_cap": cap,
        "model_calls": model_calls, "rewritten": rewritten, "model_failed": failed,
        "per_worker": workers, "at": crate::config::now_f64() as i64,
        "incomplete": {"count": incomplete.len(), "moved": 0, "cards": incomplete,
            "note": "open needs-you cards that would fail the completeness rule; listed only, the owner decides whether to send them back"},
    });
    let path = crate::config::amux_home().join("logs").join("needs-you-backfill.json");
    if let Err(e) = std::fs::write(&path, report.to_string()) {
        tracing::warn!(error = %e, verdict = "needs_you_backfill_report_unwritten", "needs_you_head: report file not written");
    }
}

/// Run [`backfill`] once, a little after start so boot work goes first.
pub fn spawn_backfill(state: AppState) {
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(90)).await;
        backfill(state).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts<'a>(title: &'a str, source: &'a str, kind: &'a str, q: &'a str, u: &'a str) -> Facts<'a> {
        Facts {
            id: "GC-268",
            title,
            desc: "original worker text",
            session: Some("gtm-campaigns"),
            ask_type: Some(kind),
            ask_question: Some(q),
            ask_unblocks: Some(u),
            source: Some(source),
        }
    }

    fn assert_head(desc: &str) {
        for line in ["Decide: ", "Why it is yours: ", "Yes means: ", "No means: ", "If you do nothing: ", "Act here: "] {
            assert!(desc.lines().any(|l| l.starts_with(line) && l.len() > line.len() + 3), "missing {line:?} in {desc}");
        }
        assert!(!desc.contains("localhost") && !desc.contains("127.0.0.1"), "{desc}");
        assert!(desc.contains("original worker text"), "original text kept: {desc}");
    }

    fn assert_title(t: &str) {
        assert!(title_problems(t).is_empty(), "title {t:?} fails: {:?}", title_problems(t));
    }

    #[test]
    fn classifier_ask_gets_head_and_clean_title() {
        let f = facts(
            "Owner ask (money): May mixpeek-funnel proceed with this: It touches billing (AMUX-5234) 96b19c52010, so it's your call?",
            "turn_end",
            "budget",
            "May mixpeek-funnel proceed with this: raise the Stripe trial credit to $20?",
            "Ethan answers on the card.",
        );
        let p = prepare(&f);
        assert!(p.headed && p.retitled);
        assert_head(&p.desc);
        assert_title(&p.title);
        assert!(p.desc.contains("Original title: Owner ask"));
        assert!(p.desc.contains("Why it is yours: It spends money."));
    }

    #[test]
    fn held_email_head() {
        let f = facts(
            "Send gtm-engine's email to jo@acme.com: Auction Memory",
            "approval:email",
            "customer_outbound",
            "Send gtm-engine's send to jo@acme.com (\"Auction Memory\")?",
            "The email goes out exactly as drafted.",
        );
        let p = prepare(&f);
        assert_head(&p.desc);
        assert_title(&p.title);
        assert!(p.desc.contains("No means: Reject it. Nothing is sent."));
    }

    #[test]
    fn land_approval_head_links_the_approval_screen() {
        let f = Facts {
            desc: "wants to land ... Approve this exact diff at /#land-approve=abc123def4567890. original worker text",
            ..facts(
                "Approve owner-gated change 9c9f77d14253 by amux: scripts/land_gate.py",
                "land_approval",
                "decision",
                "Approve amux's change 9c9f77d14253 to scripts/land_gate.py?",
                "Approving at /#land-approve=abc123def4567890 lets that exact diff land.",
            )
        };
        let p = prepare(&f);
        assert_head(&p.desc);
        assert_title(&p.title);
        assert!(p.desc.contains("/#land-approve=abc123def4567890\n"), "{}", p.desc);
    }

    #[test]
    fn schedule_failure_head() {
        let f = facts(
            "SCHED-710 is failing and its worker mixpeek-seo is paused",
            "schedule_failure",
            "decision",
            "Should the failing \"weekly rankings report\" schedule keep running?",
            "Fixing or disabling the schedule ends the failures.",
        );
        let p = prepare(&f);
        assert_head(&p.desc);
        assert_title(&p.title);
    }

    #[test]
    fn idempotent() {
        let f = facts("Approve the $40 Gemini budget for the evaluation run", "agent", "budget", "Spend $40?", "It runs.");
        let once = prepare(&f);
        let again = prepare(&Facts { desc: &once.desc, title: &once.title, ..f.clone() });
        assert!(!again.headed && !again.retitled);
        assert_eq!(again.desc, once.desc);
        assert_eq!(once.desc.matches("Decide:").count(), 1);
    }

    #[test]
    fn title_rules() {
        assert_eq!(title_problems("Approve this"), vec!["says_this", "too_short"]);
        assert!(title_problems("Ship fix 47722b4fe to main").contains(&"sha"));
        assert!(title_problems("Close AMUX-9310 after review").contains(&"bare_id"));
        assert!(title_problems("Reply to Jimmy about apr_8c12bc89618fe616").contains(&"bare_id"));
        assert!(title_problems("Approve the $40 Gemini budget for the evaluation run").is_empty());
        // Words that merely contain hex letters are not shas.
        assert!(title_problems("Add the deadbeef cafe feature flags").is_empty());
    }

    /// Render saved cards through the shipped formatter for the eval:
    /// NEEDS_YOU_RENDER_IN=<board listing json> NEEDS_YOU_RENDER_OUT=<out json>
    /// cargo test -p amux-server --lib needs_you_head::tests::render_saved -- --ignored
    #[test]
    #[ignore]
    fn render_saved() {
        let (Ok(inp), Ok(out)) = (std::env::var("NEEDS_YOU_RENDER_IN"), std::env::var("NEEDS_YOU_RENDER_OUT")) else {
            return;
        };
        let cards: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(inp).unwrap()).unwrap();
        let s = |c: &Value, k: &str| c[k].as_str().map(str::to_string);
        let rendered: Vec<Value> = cards
            .iter()
            .map(|c| {
                let (id, title, desc) = (s(c, "id").unwrap_or_default(), s(c, "title").unwrap_or_default(), s(c, "desc").unwrap_or_default());
                let (session, kind, q, u, src) = (s(c, "session"), s(c, "ask_type"), s(c, "ask_question"), s(c, "ask_unblocks"), s(c, "source"));
                let p = prepare(&Facts {
                    id: &id,
                    title: &title,
                    desc: &desc,
                    session: session.as_deref(),
                    ask_type: kind.as_deref(),
                    ask_question: q.as_deref(),
                    ask_unblocks: u.as_deref(),
                    source: src.as_deref(),
                });
                serde_json::json!({"id": id, "title": p.title, "desc": p.desc, "source": src})
            })
            .collect();
        std::fs::write(out, serde_json::to_string(&rendered).unwrap()).unwrap();
    }

    #[test]
    fn an_ask_must_carry_what_the_owner_decides() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("t.db")).unwrap();
        store.write(|c| {
            c.execute("INSERT INTO outbound_requests(worker,channel,action,account,recipient,body,created_at) VALUES('w','x','dm','me','@a','hi',1)", [])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let conn = store.read().unwrap();
        let gaps = |kind: &str, src: &str, w: Value, q: &str| ask_gaps(&conn, dir.path(), Some(kind), Some(src), &w, q, "");
        assert_eq!(gaps("budget", "agent", Value::Null, "Buy it?"), vec!["amount", "payee", "purpose"]);
        assert!(gaps("budget", "agent", serde_json::json!({"amount": "$5", "payee": "Tello", "purpose": "a line"}), "Buy it?").is_empty());
        assert_eq!(gaps("budget", "agent", serde_json::json!({"amount": "some", "payee": "T", "purpose": "p"}), "Buy?"), vec!["amount"], "an amount has a number");
        assert_eq!(gaps("customer_outbound", "agent", Value::Null, "Send the note?"), vec!["message"]);
        assert_eq!(gaps("customer_outbound", "agent", serde_json::json!({"message": "OUT-9"}), "Send?"), vec!["message"], "the id must exist");
        assert!(gaps("customer_outbound", "agent", serde_json::json!({"message": "OUT-1"}), "Send?").is_empty());
        assert!(gaps("customer_outbound", "turn_end", Value::Null, "May I send OUT-1?").is_empty(), "an id named in the words counts");
        assert_eq!(gaps("budget", "agent", serde_json::json!({"amount": "$5", "payee": "T", "purpose": "p"}), "Do (a) this or (b) that?"), vec!["options"]);
        assert!(gaps("customer_outbound", "approval:email", Value::Null, "Send?").is_empty(), "amux built it from a record");
        assert!(gaps("decision", "agent", Value::Null, "Which?").is_empty(), "not money or a send: admission handles it");
    }

    fn card(status: &str, ask_type: &str, creator: &str, session: &str) -> bs::NewIssue {
        bs::NewIssue {
            acceptance_criteria: None,
            next_action: None,
            title: "Spend $40 on the Gemini evaluation run".into(),
            desc: "worker context".into(),
            status: status.into(),
            session: Some(session.into()),
            item_type: "chore".into(),
            creator: creator.into(),
            owner_type: "agent".into(),
            due: None,
            due_time: None,
            reviewer: None,
            shepherd: None,
            gate: vec![],
            depends_on: vec![],
            tags: vec![],
            ask_type: Some(ask_type.into()),
            ask_question: Some("Spend $40 on the Gemini evaluation run?".into()),
            ask_unblocks: Some("The evaluation runs tonight.".into()),
            ask_actor: Some("Ethan".into()),
            source: Some("agent".into()),
            requested_by: None,
            callback_session: None,
            callback_prompt: None,
        }
    }

    fn filed(new: &bs::NewIssue) -> bs::IssueRow {
        let conn = crate::db::migrate::test_memdb();
        bs::create_issue(&conn, new, 1000).expect("create")
    }

    #[test]
    fn admission_money_is_allowed_with_the_head() {
        let dir = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(dir.path());
        let row = filed(&card("needsyou", "budget", "lane-a", "lane-a"));
        assert_eq!(row.status, "needsyou");
        assert_head(&format!("{}\noriginal worker text", row.desc));
        assert!(row.desc.contains("Why it is yours: It spends money."), "{}", row.desc);
    }

    #[test]
    fn admission_outbound_is_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(dir.path());
        let row = filed(&card("needsyou", "customer_outbound", "lane-a", "lane-a"));
        assert_eq!(row.status, "needsyou");
        assert!(has_head(&row.desc));
    }

    #[test]
    fn admission_owner_decision_is_refused_and_returned_to_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(dir.path());
        for kind in ["decision", "credential", "access", "judgment"] {
            let row = filed(&card("needsyou", kind, "lane-a", "lane-a"));
            assert_eq!(row.status, "todo", "{kind} goes back to the worker");
            assert_eq!(row.session.as_deref(), Some("lane-a"));
            assert!(row.desc.contains(RETURN_NOTE), "{}", row.desc);
            assert!(row.desc.contains("worker context"), "original text kept");
        }
        // The owner's own card is never refused.
        let row = filed(&card("needsyou", "decision", "", "lane-a"));
        assert_eq!(row.status, "needsyou", "an owner-authored ask stays");
    }

    #[test]
    fn admission_setting_override_at_worker_scope() {
        let dir = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(dir.path());
        std::fs::create_dir_all(dir.path().join("sessions")).unwrap();
        std::fs::write(dir.path().join("sessions/lane-m.env"), "AMUX_BOARD_BLOCK_REASONS=money\n").unwrap();
        std::fs::write(dir.path().join("sessions/lane-d.env"), "AMUX_BOARD_BLOCK_REASONS=money,outreach,decision\n").unwrap();
        assert_eq!(allowed_reasons(Some("lane-m")), vec!["money"]);
        assert_eq!(allowed_reasons(Some("other")), vec!["money", "outreach"], "the default elsewhere");
        assert_eq!(filed(&card("needsyou", "customer_outbound", "lane-m", "lane-m")).status, "todo",
            "this worker's scope admits money only");
        assert_eq!(filed(&card("needsyou", "budget", "lane-m", "lane-m")).status, "needsyou");
        assert_eq!(filed(&card("needsyou", "customer_outbound", "lane-x", "lane-x")).status, "needsyou",
            "another worker keeps the default");
        // A reason outside the closed money/outreach set is never admitted:
        // "decision" in the setting does not make an owner decision a needs-you card.
        assert_eq!(filed(&card("needsyou", "decision", "lane-d", "lane-d")).status, "todo");
    }

    #[test]
    fn reconcile_dispositions() {
        let dir = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(dir.path());
        let conn = crate::db::migrate::test_memdb();
        let mut row = bs::create_issue(&conn, &card("doing", "decision", "lane-a", "lane-a"), 1000).unwrap();
        row.status = "needsyou".into();
        assert_eq!(disposition(&row), Disposition::Return { to: Some("lane-a".into()) });
        let mut back = row.clone();
        apply_disposition(&mut back, &disposition(&row));
        assert_eq!(back.status, "todo");
        assert!(back.desc.starts_with("Returned to the worker:"));
        let again = back.desc.clone();
        apply_disposition(&mut back, &Disposition::Return { to: Some("lane-a".into()) });
        assert_eq!(back.desc, again, "idempotent");
        assert!(back.desc.contains("This approves nothing"), "a returned card grants no authority");
        let mut held = row.clone();
        held.tags.push(crate::api::prod_change::TAG.into());
        assert_eq!(disposition(&held), Disposition::Keep, "a production hold is not lifted");
        row.ask_type = Some("budget".into());
        assert_eq!(disposition(&row), Disposition::Keep);
        row.creator = String::new();
        row.ask_type = Some("decision".into());
        assert_eq!(disposition(&row), Disposition::OwnerUntouched);
        let mut land = row.clone();
        land.creator = "harness:land-gate".into();
        land.source = Some("land_approval".into());
        land.desc = "amux wants to land:\n\n- scripts/land_gate.py\n".into();
        assert_eq!(disposition(&land), Disposition::ArchiveLand);
        land.desc = "amux wants to land:\n\n- crates/amux-server/src/api/vault.rs\n".into();
        assert_eq!(disposition(&land), Disposition::Keep, "a money diff stays a needs-you card");
        let mut sched = row.clone();
        sched.creator = "harness:scheduler".into();
        sched.session = None;
        sched.source = Some("schedule_failure".into());
        sched.desc = "SCHED-710 is failing and its worker mixpeek-seo is paused.".into();
        assert_eq!(disposition(&sched), Disposition::Return { to: Some("mixpeek-seo".into()) });
    }

    #[test]
    fn model_answer_is_checked() {
        let ok = r#"{"title":"Raise the Stripe trial credit to $20","decide":"Raise it?","yes":"Credit goes up.","no":"Stays at $10.","nothing":"Stays at $10."}"#;
        assert!(parse_rewrite(ok).is_some());
        let bad = r#"{"title":"Approve this","decide":"x?","yes":"a","no":"b","nothing":"c"}"#;
        assert!(parse_rewrite(bad).is_none());
        assert!(parse_rewrite("no json").is_none());
    }
}
