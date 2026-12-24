//! Outbound pacing: how many messages each of the owner's accounts sends per
//! day on each channel, and how far apart (owner, 2026-12-08: "make sure all
//! outbound is cognizant of spam signals ... linkedin messages/connections/
//! automations, X, ig, etc.").
//!
//! Platforms restrict an account for volume and burstiness: LinkedIn for
//! invitations and messages sent in a burst, WhatsApp for many messages to
//! people who never wrote back, X and Instagram for rapid DMs and posts. The
//! CRM's cold-email pool already paces itself (crm_mailboxes, crm_sender).
//! This module is the same idea for every other outbound path, in one place:
//!
//! - a [`Rule`] per channel and kind of action (message, connect, comment,
//!   post): at most `per_day` in any 24 hours, at least `gap_s` apart, plus a
//!   jitter so sends do not land on a fixed beat;
//! - [`judge`], pure: given when this account last sent that kind of thing,
//!   may it send now, and if not, when;
//! - counters over the tables that already record each send
//!   (`outbound_requests`, `social_queue`), so there is no second ledger to
//!   drift from the real one.
//!
//! Defaults are conservative; each is set with
//! `AMUX_PACE_<CHANNEL>_<KIND>=<per_day>/<gap_s>` (for example
//! `AMUX_PACE_LINKEDIN_CONNECT=25/120`), and `AMUX_PACE=0` turns pacing off.
//! Every hold logs `verdict=outbound_paced` with the channel, kind, count and
//! the time the next send may go.

use rusqlite::Connection;
use serde_json::{json, Value};

/// The kinds of outbound action that are paced separately.
pub fn kind_of(action: &str) -> &'static str {
    let a = action.trim().to_ascii_lowercase();
    match a.as_str() {
        "connect" | "connection" | "invite" | "invitation" | "follow" | "add" => "connect",
        "comment" | "reply" | "quote" | "answer" => "comment",
        "post" | "publish" | "tweet" | "thread" | "story" | "reel" | "video" => "post",
        _ => "message",
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rule {
    pub per_day: i64,
    pub gap_s: i64,
}

/// The built-in limit for one account on `channel` for `kind`.
fn default_rule(channel: &str, kind: &str) -> Rule {
    let (per_day, gap_s) = match (channel, kind) {
        ("linkedin", "connect") => (20, 180),
        ("linkedin", "message") => (50, 90),
        ("linkedin", "comment") => (30, 120),
        ("linkedin", "post") => (3, 3600),
        ("x", "connect") => (50, 60),
        ("x", "message") => (50, 60),
        ("x", "comment") => (50, 120),
        ("x", "post") => (15, 900),
        ("instagram", "post") => (3, 3600),
        ("instagram", _) => (30, 180),
        ("facebook" | "messenger", "post") => (5, 1800),
        ("facebook" | "messenger", _) => (30, 120),
        ("threads" | "bluesky" | "bsky", "post") => (10, 900),
        ("threads" | "bluesky" | "bsky", _) => (50, 90),
        ("reddit" | "hn" | "hackernews", "post") => (3, 3600),
        ("reddit" | "hn" | "hackernews", _) => (10, 600),
        ("whatsapp", _) => (60, 45),
        ("imessage" | "sms", _) => (100, 20),
        ("youtube" | "tiktok" | "devto", _) => (5, 1800),
        (_, "post") => (5, 1800),
        _ => (30, 120),
    };
    Rule { per_day, gap_s }
}

/// `channel` as its pacing name: `twitter` is `x`, a host is its channel.
pub fn channel_of(channel: &str) -> String {
    let c = channel.trim().to_ascii_lowercase();
    let c = c.strip_prefix("www.").unwrap_or(&c);
    match c {
        "twitter" | "twitter.com" | "x.com" => "x".into(),
        "linkedin.com" => "linkedin".into(),
        "instagram.com" => "instagram".into(),
        "facebook.com" => "facebook".into(),
        "messenger.com" => "messenger".into(),
        "threads.net" => "threads".into(),
        "bsky.app" => "bluesky".into(),
        "reddit.com" => "reddit".into(),
        "news.ycombinator.com" => "hn".into(),
        "web.whatsapp.com" => "whatsapp".into(),
        other => other.split('.').next().unwrap_or(other).to_string(),
    }
}

fn env_key(channel: &str, kind: &str) -> String {
    format!("AMUX_PACE_{}_{}", channel.to_ascii_uppercase().replace(['-', '.'], "_"), kind.to_ascii_uppercase())
}

/// Parse `<per_day>/<gap_s>`; either half may be left out (`25/` or `/60`).
fn parse_rule(raw: &str, base: Rule) -> Rule {
    let (d, g) = raw.split_once('/').unwrap_or((raw, ""));
    Rule {
        per_day: d.trim().parse().ok().filter(|v: &i64| *v >= 0).unwrap_or(base.per_day),
        gap_s: g.trim().parse().ok().filter(|v: &i64| *v >= 0).unwrap_or(base.gap_s),
    }
}

pub fn rule_with(channel: &str, kind: &str, get: impl Fn(&str) -> Option<String>) -> Rule {
    let base = default_rule(channel, kind);
    get(&env_key(channel, kind)).map(|v| parse_rule(&v, base)).unwrap_or(base)
}

pub fn rule(channel: &str, kind: &str) -> Rule {
    rule_with(channel, kind, |k| std::env::var(k).ok())
}

pub fn enabled() -> bool {
    !matches!(std::env::var("AMUX_PACE").ok().as_deref().map(str::trim), Some("0" | "off" | "false"))
}

/// A spread of up to half the gap, the same for the same seed, so a burst of
/// approvals goes out at uneven times instead of on a fixed beat.
pub fn jitter(seed: i64, gap_s: i64) -> i64 {
    if gap_s <= 1 {
        return 0;
    }
    let x = (seed as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(17);
    (x % (gap_s as u64 / 2 + 1)) as i64
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pace {
    pub allowed: bool,
    /// Sends of this kind from this account in the last 24 hours.
    pub used: i64,
    pub rule: Rule,
    pub last_at: Option<i64>,
    /// When the next one may go (now, if allowed).
    pub next_at: i64,
    /// `daily_cap` or `spacing` when held.
    pub why: Option<&'static str>,
}

/// May one more go at `at`, given the times of earlier sends (any order)?
pub fn judge(times: &[i64], rule: Rule, at: i64, seed: i64) -> Pace {
    let mut recent: Vec<i64> = times.iter().copied().filter(|t| *t > at - 86_400 && *t <= at + 86_400).collect();
    recent.sort_unstable();
    let used = recent.len() as i64;
    let last_at = recent.last().copied();
    let gap_ok_at = last_at.map(|l| l + rule.gap_s + jitter(seed, rule.gap_s)).unwrap_or(at);
    let cap_ok_at = if rule.per_day > 0 && used >= rule.per_day {
        // The oldest send in the window that has to age out first.
        recent[(used - rule.per_day) as usize] + 86_400
    } else if rule.per_day == 0 {
        at + 86_400
    } else {
        at
    };
    let next_at = gap_ok_at.max(cap_ok_at).max(at);
    let why = if cap_ok_at > at { Some("daily_cap") } else if gap_ok_at > at { Some("spacing") } else { None };
    Pace { allowed: why.is_none(), used, rule, last_at, next_at, why }
}

impl Pace {
    pub fn to_json(&self, channel: &str, kind: &str) -> Value {
        json!({
            "channel": channel, "kind": kind, "allowed": self.allowed, "why": self.why,
            "used_24h": self.used, "per_day": self.rule.per_day, "gap_s": self.rule.gap_s,
            "last_at": self.last_at, "next_at": self.next_at,
            "setting": env_key(channel, kind),
        })
    }

    /// One sentence for a person: what is held and until when.
    pub fn explain(&self, channel: &str, kind: &str) -> String {
        let when = chrono::DateTime::from_timestamp(self.next_at, 0)
            .map(|d| d.with_timezone(&chrono::Local).format("%H:%M").to_string())
            .unwrap_or_default();
        match self.why {
            Some("daily_cap") => format!(
                "{channel} {kind}s from this account are at today's limit ({}/{} in 24 hours); the next may go at {when}",
                self.used, self.rule.per_day
            ),
            Some(_) => format!(
                "{channel} {kind}s from this account go at least {} min apart; the next may go at {when}",
                (self.rule.gap_s + 59) / 60
            ),
            None => format!("{channel} {kind}: {}/{} in 24 hours", self.used, self.rule.per_day),
        }
    }
}

/// This account's `kind` messages on `channel` in the last day, from
/// `outbound_requests`, as (id, state, time): sent or sending (time sent), and
/// approved ones (time decided) that may be typed now or later. `except`
/// leaves out the request being judged. An approved request whose typing
/// window has closed can no longer be sent, so it takes no slot: OUT-44
/// (window closed at 04:20Z, never sent) kept a slot at "now" and pushed
/// OUT-46 two minutes past every check, so OUT-46 could never go
/// (mxp-presales, 2026-12-23). A server-sent request has no window and counts.
/// An approved message with a file goes only when its worker runs the command
/// again (`outbound::carries_file`), which may be never, so it takes no slot
/// until it is sent.
pub fn outbound_rows(conn: &Connection, channel: &str, kind: &str, account: &str, at: i64, except: i64) -> rusqlite::Result<Vec<(i64, String, i64)>> {
    let mut st = conn.prepare(
        "SELECT id, channel, action, state, COALESCE(done_at, decided_at, created_at) FROM outbound_requests
          WHERE state IN ('approved', 'sending', 'sent') AND COALESCE(account, '') = ?1 AND id != ?2
            AND COALESCE(done_at, decided_at, created_at) > ?3
            AND NOT (state = 'approved' AND window_until IS NOT NULL AND window_until <= ?4)
            AND NOT (state = 'approved' AND rtrim(body) LIKE '%[file: %]')",
    )?;
    let rows = st.query_map(rusqlite::params![account, except, at - 86_400, at], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?))
    })?;
    let mut out: Vec<(i64, String, i64)> = rows
        .flatten()
        .filter(|(_, c, a, _, _)| channel_of(c) == channel && kind_of(a) == kind)
        .map(|(id, _, _, s, t)| (id, s, t))
        .collect();
    out.sort_by_key(|r| r.0);
    Ok(out)
}

/// The send times that request `id` must keep clear of: every one sent, and
/// a slot for each approved request filed before it, given in turn. Without
/// the turns, two requests approved in the same second each waited for the
/// other and then went out together.
pub fn slots_before(rows: &[(i64, String, i64)], rule: Rule, at: i64, id: i64) -> Vec<i64> {
    let mut times: Vec<i64> = rows.iter().filter(|r| r.1 != "approved").map(|r| r.2).collect();
    for (rid, _, _) in rows.iter().filter(|r| r.1 == "approved" && (id == 0 || r.0 < id)) {
        let slot = judge(&times, rule, at, *rid).next_at;
        times.push(slot);
    }
    times
}

/// Judge one more outbound request on `channel` / `action` from `account`
/// (`id` 0 for one not filed yet).
pub fn judge_outbound(conn: &Connection, channel: &str, action: &str, account: &str, at: i64, id: i64) -> (String, &'static str, Pace) {
    let (ch, kind) = (channel_of(channel), kind_of(action));
    let r = rule(&ch, kind);
    let rows = outbound_rows(conn, &ch, kind, account, at, id).unwrap_or_default();
    let p = judge(&slots_before(&rows, r, at, id), r, at, id);
    (ch, kind, p)
}

/// When this account published on `platform` in the last day, from
/// `social_queue` (posted, or publishing now, or possibly live).
pub fn social_times(conn: &Connection, platform: &str, account: &str, at: i64, except: i64) -> rusqlite::Result<Vec<i64>> {
    let mut st = conn.prepare(
        "SELECT platform, updated_at FROM social_queue
          WHERE status IN ('posted', 'publishing', 'uncertain') AND account = ?1 AND id != ?2 AND updated_at > ?3",
    )?;
    let rows = st.query_map(rusqlite::params![account, except, at - 86_400], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    let ch = channel_of(platform);
    Ok(rows.flatten().filter(|(p, _)| channel_of(p) == ch).map(|(_, t)| t).collect())
}

/// Log a hold the same way everywhere.
pub fn log_held(path: &str, id: &str, channel: &str, kind: &str, p: &Pace) {
    tracing::info!(path, id, channel, kind, used_24h = p.used, per_day = p.rule.per_day, gap_s = p.rule.gap_s,
        next_at = p.next_at, why = p.why.unwrap_or(""), measured = true, n_considered = p.used + 1,
        verdict = "outbound_paced", "outbound pacing: {}", p.explain(channel, kind));
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: Rule = Rule { per_day: 3, gap_s: 600 };

    #[test]
    fn kinds_and_channels_normalise() {
        assert_eq!(kind_of("Invite"), "connect");
        assert_eq!(kind_of("reply"), "comment");
        assert_eq!(kind_of("dm"), "message");
        assert_eq!(kind_of("tweet"), "post");
        assert_eq!(channel_of("twitter.com"), "x");
        assert_eq!(channel_of("www.linkedin.com"), "linkedin");
        assert_eq!(channel_of("WhatsApp"), "whatsapp");
    }

    #[test]
    fn the_first_send_goes_now() {
        let p = judge(&[], R, 10_000, 1);
        assert!(p.allowed);
        assert_eq!((p.used, p.next_at, p.why), (0, 10_000, None));
    }

    #[test]
    fn a_send_inside_the_gap_waits_for_the_gap_plus_jitter() {
        let p = judge(&[9_900], R, 10_000, 7);
        assert!(!p.allowed);
        assert_eq!(p.why, Some("spacing"));
        let j = jitter(7, 600);
        assert!(j <= 300);
        assert_eq!(p.next_at, 9_900 + 600 + j);
    }

    #[test]
    fn the_daily_cap_waits_for_the_oldest_send_to_age_out() {
        let at = 100_000;
        let p = judge(&[at - 80_000, at - 50_000, at - 20_000], R, at, 3);
        assert!(!p.allowed);
        assert_eq!(p.why, Some("daily_cap"));
        assert_eq!(p.next_at, at - 80_000 + 86_400);
        // Sends older than a day do not count.
        let q = judge(&[at - 90_000, at - 50_000, at - 20_000], R, at, 3);
        assert!(q.allowed, "{q:?}");
        assert_eq!(q.used, 2);
    }

    #[test]
    fn a_zero_cap_holds_everything_and_settings_override_defaults() {
        assert!(!judge(&[], Rule { per_day: 0, gap_s: 0 }, 5, 1).allowed);
        let r = rule_with("linkedin", "connect", |k| (k == "AMUX_PACE_LINKEDIN_CONNECT").then(|| "25/".to_string()));
        assert_eq!(r, Rule { per_day: 25, gap_s: 180 });
        assert_eq!(rule_with("linkedin", "connect", |_| None), Rule { per_day: 20, gap_s: 180 });
    }

    #[test]
    fn outbound_counts_only_this_account_channel_and_kind() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE outbound_requests (id INTEGER PRIMARY KEY, channel TEXT, action TEXT, account TEXT, state TEXT,
               created_at INTEGER, decided_at INTEGER, done_at INTEGER);
             INSERT INTO outbound_requests VALUES (1,'linkedin','connect','',  'sent',    0, 900, 950);
             INSERT INTO outbound_requests VALUES (2,'linkedin','invite', '',  'approved',0, 960, NULL);
             INSERT INTO outbound_requests VALUES (3,'linkedin','dm',     '',  'sent',    0, 970, 980);
             INSERT INTO outbound_requests VALUES (4,'x',       'connect','',  'sent',    0, 970, 980);
             INSERT INTO outbound_requests VALUES (5,'linkedin','connect','b', 'sent',    0, 970, 980);
             INSERT INTO outbound_requests VALUES (6,'linkedin','connect','',  'held',    0, NULL, NULL);
             INSERT INTO outbound_requests VALUES (7,'linkedin','connect','',  'rejected',0, 990, NULL);
             ALTER TABLE outbound_requests ADD COLUMN window_until INTEGER;
             ALTER TABLE outbound_requests ADD COLUMN body TEXT NOT NULL DEFAULT 'hi';",
        )
        .unwrap();
        let rows = outbound_rows(&c, "linkedin", "connect", "", 1_000, 0).unwrap();
        assert_eq!(rows, vec![(1, "sent".to_string(), 950), (2, "approved".to_string(), 960)],
            "sent and approved count; held, rejected, other kinds, channels and accounts do not");
        assert_eq!(outbound_rows(&c, "linkedin", "connect", "", 1_000, 2).unwrap().len(), 1, "the request being judged is left out");
        // OUT-44: approved, its window closed, never sent. It takes no slot, so
        // the next approved request is not pushed past every check.
        c.execute("UPDATE outbound_requests SET window_until = 999 WHERE id = 2", []).unwrap();
        assert_eq!(outbound_rows(&c, "linkedin", "connect", "", 1_000, 0).unwrap(), vec![(1, "sent".to_string(), 950)],
            "an approval whose window closed takes no slot");
        c.execute("UPDATE outbound_requests SET window_until = NULL, body = 'here [file: a.jpg]' WHERE id = 2", []).unwrap();
        assert_eq!(outbound_rows(&c, "linkedin", "connect", "", 1_000, 0).unwrap(), vec![(1, "sent".to_string(), 950)],
            "an approved message with a file waits for its worker and takes no slot");
        c.execute("UPDATE outbound_requests SET body = 'hi' WHERE id = 2", []).unwrap();
        c.execute("UPDATE outbound_requests SET window_until = 1_500 WHERE id = 2", []).unwrap();
        assert_eq!(outbound_rows(&c, "linkedin", "connect", "", 1_000, 0).unwrap().len(), 2, "an open window still counts");
    }

    #[test]
    fn requests_approved_together_take_turns() {
        // Three approved in the same second, nothing sent yet.
        let rows: Vec<(i64, String, i64)> = (1..=3).map(|i| (i, "approved".to_string(), 1_000)).collect();
        let at = 1_000;
        let first = judge(&slots_before(&rows.iter().filter(|r| r.0 != 1).cloned().collect::<Vec<_>>(), R, at, 1), R, at, 1);
        assert!(first.allowed, "the first approved goes now: {first:?}");
        let others = |id: i64| rows.iter().filter(|r| r.0 != id).cloned().collect::<Vec<_>>();
        let second = judge(&slots_before(&others(2), R, at, 2), R, at, 2);
        let third = judge(&slots_before(&others(3), R, at, 3), R, at, 3);
        assert!(!second.allowed && !third.allowed);
        assert!(second.next_at >= at + R.gap_s, "{second:?}");
        assert!(third.next_at >= second.next_at + R.gap_s, "the third waits for the second's turn: {third:?} after {second:?}");
    }
}
