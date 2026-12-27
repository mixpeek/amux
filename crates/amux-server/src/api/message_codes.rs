//! Sign-in codes texted to the owner, for the worker that is signing in
//! (owner, 2026-12-26: "Amux should have access to my iMessage so that it can
//! do 2 factor authentication").
//!
//! `POST /api/message-codes/read {for, from?, wait_s?, newer_than_s?}` reads
//! Messages' database on this Mac, where iMessages and the iPhone's forwarded
//! texts both land, and answers with the newest code for the site named. The
//! CLI is `amux code <site> [--wait]`.
//!
//! What it does not hand out:
//! - Any message that carries no code: the rest of Messages never leaves here.
//! - A code for another site: a miss lists only who sent a code and when, never
//!   the words (A18), so a worker can ask again with `from`.
//! - Anything sent as an iMessage. Services text codes over SMS or RCS; people
//!   write iMessages, and "the door code is 4821" is not a sign-in.
//! - A code that approves a payment or resets a password. Spending and account
//!   recovery are the owner's; signing in is not.
//!
//! It is a POST so the ledger records who asked (`amux audit <worker>`). The
//! code itself is never logged. Needs Full Disk Access, as the iMessage bridge
//! does. Off with AMUX_MESSAGE_CODES=0.
//! Verdicts: message_code_read, message_code_withheld, message_code_none,
//! message_code_unreadable, message_code_refused.

use super::AppState;
use crate::bridge::{imessage, setting};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use regex::Regex;
use rusqlite::OpenFlags;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

const APPLE_EPOCH: f64 = 978_307_200.0;
/// A code older than this is probably from an earlier try.
const NEWER_THAN_S: u64 = 180;
const NEWER_THAN_MAX_S: u64 = 1800;
/// Under the CLI's own request limit.
const WAIT_MAX_S: u64 = 100;

pub fn routes() -> Router<AppState> {
    Router::new().route("/read", post(read))
}

#[derive(Deserialize)]
struct Ask {
    #[serde(rename = "for", default)]
    site: String,
    /// The sender, when the text does not name the site.
    #[serde(default)]
    from: String,
    #[serde(default)]
    wait_s: u64,
    #[serde(default)]
    newer_than_s: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
struct Text {
    from: String,
    at: f64,
    body: String,
    code: String,
    /// Why this code stays with the owner, if it does.
    owners: Option<&'static str>,
}

struct Patterns {
    before: Regex,
    after: Regex,
    money: Regex,
    reset: Regex,
}

/// The patterns, compiled once. An error is reported to the caller as a read
/// that did not run, never as an inbox with no code in it.
fn patterns() -> Result<&'static Patterns, String> {
    static P: OnceLock<Result<Patterns, String>> = OnceLock::new();
    let re = |s: &str| Regex::new(s).map_err(|e| e.to_string());
    P.get_or_init(|| {
        Ok(Patterns {
            before: re(r"(?i)(?:^|[^\w$-])(?:[A-Z]-)?(\d{3}[- ]\d{3}|\d{4,8})\s+is (?:your|the)\b[^.]*\b(?:code|passcode|otp|pin)\b")?,
            after: re(r"(?i)\b(?:code|passcode|otp|pin)\b[^\d$]{0,80}?\b(?:[A-Z]-)?(\d{3}[- ]\d{3}|\d{4,8})(?:[^\w-]|$)")?,
            money: re(r"(?i)[$€£]\s?\d|\b(transactions?|purchases?|payments?|transfers?|withdraw\w*|wires?|zelle|payee|card ending)\b")?,
            reset: re(r"(?i)\b(reset\w*|recover\w*|(change|new|forgot) (your )?password)\b")?,
        })
    })
    .as_ref()
    .map_err(Clone::clone)
}

impl Patterns {
    /// The one-time code in a text. The code comes before "is your ... code",
    /// or follows a word for it ("your code is 123456"); a promo's "code
    /// SAVE20" is neither.
    fn code_in(&self, body: &str) -> Option<String> {
        let c = self.before.captures(body).or_else(|| self.after.captures(body))?;
        Some(c[1].chars().filter(char::is_ascii_digit).collect())
    }

    /// Why a code stays with the owner, or None for a plain sign-in.
    fn owners_only(&self, body: &str) -> Option<&'static str> {
        if self.money.is_match(body) {
            Some("it approves a payment")
        } else if self.reset.is_match(body) {
            Some("it resets a password or recovers an account")
        } else {
            None
        }
    }
}

fn squash(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

/// The names a site goes by in a text: `https://accounts.google.com/x` is
/// `google` and `googlecom`; `id.me` is `idme`; a bare word is itself.
fn names_of(site: &str) -> Vec<String> {
    const GENERIC: &[&str] = &["login", "signin", "account", "accounts", "secure", "code", "app", "my", "verify", "verification", "your"];
    let s = site.trim().to_lowercase();
    let s = s.split("://").last().unwrap_or("");
    let host = s.split(['/', '?', '#']).next().unwrap_or("").split(':').next().unwrap_or("");
    let parts: Vec<&str> = host.split('.').filter(|p| !p.is_empty()).collect();
    let mut out = vec![];
    if parts.len() < 2 {
        out.push(squash(host));
    } else {
        let mut at = parts.len() - 2;
        if at > 0 && parts[at + 1].len() == 2 && matches!(parts[at], "co" | "com" | "org" | "gov" | "net") {
            at -= 1;
        }
        out.push(squash(parts[at]));
        out.push(squash(&parts[at..].concat()));
    }
    out.retain(|n| n.len() > 1 && !GENERIC.contains(&n.as_str()));
    out
}

/// Does the text, or its sender, name the site? A short name must be a whole
/// word; a longer one may be spelled apart ("Capital One").
fn names_site(t: &Text, names: &[String]) -> bool {
    let hay = format!("{} {}", t.body, t.from);
    let mut words: Vec<String> = hay.split(|c: char| !c.is_alphanumeric()).map(squash).collect();
    words.extend(hay.split(|c: char| c.is_whitespace() || c == '@' || c == '/').map(squash));
    let all = squash(&hay);
    names.iter().any(|n| words.contains(n) || (n.len() >= 6 && all.contains(n.as_str())))
}

/// `22395(smsft)` is the sender 22395 with Messages' own filter mark.
fn sender(id: &str) -> String {
    id.split('(').next().unwrap_or("").trim().to_string()
}

/// Messages received since `since` (unix seconds) that carry a code, newest first.
fn code_texts(db: &Path, since: f64) -> Result<Vec<Text>, String> {
    let p = patterns()?;
    let c = rusqlite::Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| e.to_string())?;
    c.busy_timeout(Duration::from_secs(2)).ok();
    let mut st = c
        .prepare(
            "SELECT m.date, h.id, m.text, m.attributedBody FROM message m LEFT JOIN handle h ON h.ROWID = m.handle_id
             WHERE m.is_from_me = 0 AND COALESCE(m.service, '') <> 'iMessage' AND m.date > ?1 ORDER BY m.date DESC LIMIT 200",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map([((since - APPLE_EPOCH) * 1e9) as i64], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<Vec<u8>>>(3)?))
        })
        .map_err(|e| e.to_string())?;
    let mut out = vec![];
    for row in rows {
        let (date, id, text, blob) = row.map_err(|e| e.to_string())?;
        let body = text
            .filter(|t| !t.trim().is_empty())
            .or_else(|| blob.as_deref().and_then(imessage::attributed_text))
            .unwrap_or_default();
        if let Some(code) = p.code_in(&body) {
            let owners = p.owners_only(&body);
            out.push(Text { from: sender(&id.unwrap_or_default()), at: date as f64 / 1e9 + APPLE_EPOCH, body, code, owners });
        }
    }
    Ok(out)
}

enum Found {
    Code(Text),
    Withheld(Text, &'static str),
    Nothing,
}

fn pick(texts: &[Text], names: &[String], from: &str) -> Found {
    let hit = texts.iter().find(|t| if from.is_empty() { names_site(t, names) } else { squash(&t.from) == squash(&sender(from)) });
    let Some(t) = hit else { return Found::Nothing };
    match t.owners {
        Some(why) => Found::Withheld(t.clone(), why),
        None => Found::Code(t.clone()),
    }
}

/// The caller, when it may read a code: the owner, an owner policy, or a
/// worker that proved its name (or runs where names are not minted). Another
/// person signed in to this amux, an app and a nameless process may not.
fn caller(headers: &HeaderMap) -> Result<String, String> {
    let p = super::ledger::principal(&crate::config::amux_home(), headers);
    let owner = p.actor == "owner" || p.actor.starts_with("policy:");
    let unminted = matches!(p.authority.as_str(), "unproven:unminted" | "unproven:unenforced");
    match p.claimed {
        Some(c) if owner || unminted => Ok(c),
        None if owner || p.actor.starts_with("worker:") => Ok(p.actor),
        _ => Err(p.authority),
    }
}

fn refuse(status: StatusCode, code: &str, error: &str, next: &str) -> Response {
    (status, Json(json!({"ok": false, "code": code, "error": error, "next": next}))).into_response()
}

async fn read(headers: HeaderMap, Json(a): Json<Ask>) -> Response {
    let who = match caller(&headers) {
        Ok(w) => w,
        Err(authority) => {
            tracing::warn!(authority = %authority, measured = true, n_considered = 1, verdict = "message_code_refused",
                "a caller that is neither the owner nor a proven worker asked for a texted code");
            return refuse(StatusCode::FORBIDDEN, "caller_unproven",
                "only the owner and a worker that proves its name can read a texted code",
                "Run amux code <site> from inside the worker. If it still refuses, the worker needs a relaunch to get its token.");
        }
    };
    let you = who.strip_prefix("worker:").unwrap_or("<you>").to_string();
    let names = names_of(&a.site);
    let Some(site) = names.first().cloned() else {
        return refuse(StatusCode::BAD_REQUEST, "site_needed", "name the site you are signing in to",
            "amux code google.com --wait   (add --from <sender> when the text does not name the site)");
    };
    if setting("AMUX_MESSAGE_CODES").as_deref() == Some("0") {
        return refuse(StatusCode::FORBIDDEN, "message_codes_off", "reading texted codes is turned off (AMUX_MESSAGE_CODES=0)",
            &format!("Give the owner the dashboard link #browser={you} to enter the code."));
    }
    let window = a.newer_than_s.unwrap_or(NEWER_THAN_S).clamp(10, NEWER_THAN_MAX_S);
    let since = crate::config::now_f64() - window as f64;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(a.wait_s.min(WAIT_MAX_S));
    let db = imessage::db_path();
    loop {
        let path = db.clone();
        let read = tokio::task::spawn_blocking(move || code_texts(&path, since)).await.map_err(|e| e.to_string()).and_then(|r| r);
        let texts = match read {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(caller = %who, error = %e, measured = false, n_considered = 0, verdict = "message_code_unreadable",
                    "Messages could not be read for a sign-in code");
                let why = format!("Messages could not be read: {e}. It needs a Mac signed in to Messages, and Full Disk Access for \
                    amux-server-rs in System Settings > Privacy & Security.");
                return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"ok": false, "code": "messages_unreadable", "measured": false,
                    "n_considered": 0, "why_unmeasured": why, "error": why,
                    "next": format!("Give the owner the dashboard link #browser={you} to enter the code.")}))).into_response();
            }
        };
        let now = crate::config::now_f64();
        let age = |t: &Text| (now - t.at).max(0.0) as u64;
        match pick(&texts, &names, &a.from) {
            Found::Code(t) => {
                tracing::info!(caller = %who, site = %site, sender = %t.from, age_s = age(&t), measured = true, n_considered = texts.len(),
                    verdict = "message_code_read", "a texted sign-in code was read");
                return Json(json!({"ok": true, "code": t.code, "from": t.from, "age_s": age(&t), "named_site": names_site(&t, &names),
                    "measured": true, "n_considered": texts.len()})).into_response();
            }
            Found::Withheld(t, why) => {
                tracing::warn!(caller = %who, site = %site, sender = %t.from, why, measured = true, n_considered = texts.len(),
                    verdict = "message_code_withheld", "a texted code was kept for the owner");
                return refuse(StatusCode::FORBIDDEN, "owners_code", &format!("the newest code for {site} is the owner's: {why}"),
                    "Do not look for it another way. Tell the owner what it would approve, and leave the step to them.");
            }
            Found::Nothing if tokio::time::Instant::now() < deadline => tokio::time::sleep(Duration::from_secs(2)).await,
            Found::Nothing => {
                tracing::info!(caller = %who, site = %site, measured = true, n_considered = texts.len(), verdict = "message_code_none",
                    "no texted code for the site");
                let others: Vec<Value> =
                    texts.iter().take(5).map(|t| json!({"from": t.from, "age_s": age(t)})).collect();
                let next = if others.is_empty() {
                    "Ask the site to send the code again, then amux code <site> --wait"
                } else {
                    "If one of these is this sign-in's, amux code <site> --from <its sender>. Never use a code that names another site."
                };
                return (StatusCode::NOT_FOUND, Json(json!({"ok": false, "code": "no_code", "measured": true, "n_considered": texts.len(),
                    "error": format!("no texted code for {site} in the last {window} s"), "others": others, "next": next}))).into_response();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(from: &str, body: &str) -> Text {
        let p = patterns().unwrap();
        Text { from: from.into(), at: 0.0, body: body.into(), code: p.code_in(body).unwrap_or_default(), owners: p.owners_only(body) }
    }

    /// Wordings of real code texts, with made-up digits.
    #[test]
    fn the_code_comes_out_of_the_wordings_services_use() {
        for (body, want) in [
            ("G-482913 is your Google verification code. Don't share your code with anyone.", "482913"),
            ("482913 is your Link verification code.", "482913"),
            ("Your Posh verification code is: 482913", "482913"),
            ("Your LinkedIn verification code is 482913.", "482913"),
            ("482-913 is your Resy account verification code. This is not a booking confirmation.", "482913"),
            ("Never share your Intuit code 482913 with anyone. We'll NEVER call or text you for it.", "482913"),
            ("Login.gov: Don't share this code with anyone. Your code is 482913. It expires in 10 minutes.\n\n@secure.login.gov #482913", "482913"),
            ("NEVER share this verification code, Amex will never call to ask for it: 482913. If shared, call us.", "482913"),
            ("Chase: DON'T share. Use code 48291357 to confirm you're signing in.", "48291357"),
            ("Brex: 482913 is the verification code for your $9.99 USD transaction at X on card ending in 1234.", "482913"),
        ] {
            assert_eq!(patterns().unwrap().code_in(body).as_deref(), Some(want), "{body}");
        }
        for body in [
            "Matzoball 2026 is back on Dec 24! Secure your spot with code EB25.",
            "Use code MMNY26 for 15% OFF + 2 FREE drinks",
            "see you at 7, 1420 Broadway",
            "the door code changed, call me at 212-555-0100",
        ] {
            assert_eq!(patterns().unwrap().code_in(body), None, "{body}");
        }
    }

    #[test]
    fn a_site_is_matched_by_its_name_and_not_by_a_generic_word() {
        let hit = |site: &str, body: &str| names_site(&t("22395", body), &names_of(site));
        assert!(hit("https://accounts.google.com/signin", "G-482913 is your Google verification code"));
        assert!(hit("capitalone.com", "Capital One won't call you for this code."));
        assert!(hit("id.me", "IDMe: Your code is: 482913"));
        assert!(hit("login.gov", "Login.gov: Your code is 482913"));
        assert!(hit("link", "482913 is your Link verification code"));
        assert!(!hit("login.gov", "Your Citi Bike login code is 482913"), "`login` alone names no site");
        assert!(!hit("google.com", "482913 is your Shop verification code"));
        assert!(!hit("x.com", "482913 is your Dropbox code"));
        assert!(names_of("").is_empty() && names_of("https://").is_empty() && names_of("login").is_empty());
    }

    #[test]
    fn payment_and_reset_codes_stay_with_the_owner() {
        let brex = "Brex: 482913 is the verification code for your $9.99 USD transaction at X on card ending in 1234.";
        let signin = "Your Brex security code is: 135790. Do not share this code with anyone.";
        let names = names_of("brex.com");
        assert!(matches!(pick(&[t("1", brex), t("2", signin)], &names, ""), Found::Withheld(_, "it approves a payment")));
        assert!(matches!(pick(&[t("1", brex)], &names_of("other.com"), "1"), Found::Withheld(..)), "`from` is no way round it");
        assert!(matches!(pick(&[t("2", signin)], &names, ""), Found::Code(t) if t.code == "135790"));
        assert!(t("3", "482913 is your code to reset your Acme password").owners.is_some());
    }

    #[test]
    fn an_unnamed_code_needs_its_sender() {
        let texts = [t("22400", "482913 is your verification code.")];
        let names = names_of("acme.com");
        assert!(matches!(pick(&texts, &names, ""), Found::Nothing));
        assert!(matches!(pick(&texts, &names, "22400"), Found::Code(t) if t.code == "482913"));
    }

    #[test]
    fn only_received_recent_code_texts_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("chat.db");
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT);
             CREATE TABLE message (ROWID INTEGER PRIMARY KEY, handle_id INTEGER, is_from_me INTEGER, date INTEGER, text TEXT, attributedBody BLOB, service TEXT DEFAULT 'SMS');
             INSERT INTO handle VALUES (1, '22395(smsft)');",
        )
        .unwrap();
        let now = 1_800_000_000.0;
        let words = "482913 is your Shop verification code";
        let mut blob = b"NSString\x01\x94\x84\x01+".to_vec();
        blob.push(words.len() as u8);
        blob.extend_from_slice(words.as_bytes());
        let add = |me: i64, ago: f64, text: Option<&str>, blob: Option<&[u8]>| {
            c.execute(
                "INSERT INTO message (handle_id, is_from_me, date, text, attributedBody) VALUES (1, ?1, ?2, ?3, ?4)",
                rusqlite::params![me, ((now - ago - APPLE_EPOCH) * 1e9) as i64, text, blob],
            )
            .unwrap();
        };
        add(0, 20.0, None, Some(&blob));
        add(0, 10.0, Some("dinner at 8?"), None);
        add(1, 5.0, Some("Your Shop code is 111111"), None);
        add(0, 900.0, Some("Your Shop code is 222222"), None);
        c.execute("INSERT INTO message (handle_id, is_from_me, date, text, service) VALUES (1, 0, ?1, 'the door code is 4821', 'iMessage')",
            [((now - 5.0 - APPLE_EPOCH) * 1e9) as i64]).unwrap();
        let got = code_texts(&db, now - 180.0).unwrap();
        assert_eq!(got.iter().map(|t| (t.from.as_str(), t.body.as_str())).collect::<Vec<_>>(), vec![("22395", words)]);
        assert!(code_texts(&dir.path().join("none.db"), 0.0).is_err(), "a missing database is an error, not an empty inbox");
    }

    #[test]
    fn a_nameless_caller_is_refused() {
        assert!(caller(&HeaderMap::new()).is_err());
    }
}
