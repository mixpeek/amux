//! Sends the outbound messages the server sends itself (WhatsApp, iMessage,
//! SMS: `outbound::server_sends`) once the owner approved them, at the time
//! the owner scheduled (owner, 2026-12-05: "run thru same outbound flow thing
//! but all the same primitives we allow like scheduling").
//!
//! States in `outbound_requests`: `approved` (send now) or `scheduled` (send
//! at `send_at`) -> `sending` (claimed by one atomic UPDATE, so two passes
//! never send one message twice) -> `sent` | `failed`. A send that found its
//! channel unavailable (WhatsApp not linked and the Mac locked, say) goes back
//! with `next_try_at` a minute on, and fails after a day of that, saying why.
//!
//! Crash boundary: a row still `sending` when the server starts may or may not
//! have gone out. It becomes `failed` with a note to check the chat, never a
//! resend, so a restart cannot double-message a person.
//!
//! Switch: AMUX_OUTBOUND_SENDER_SECS (default 15; 0 stops it).

use crate::api::AppState;
use std::sync::{Arc, Mutex, OnceLock};

const JOB: &str = super::registry::ids::OUTBOUND_SENDER;
/// How long a due message keeps waiting for its channel before it fails.
const GIVE_UP_S: i64 = 24 * 3600;
const RETRY_S: i64 = 60;

fn now() -> i64 {
    crate::config::now_f64() as i64
}

fn secs() -> i64 {
    crate::config::env_i64("AMUX_OUTBOUND_SENDER_SECS", 15)
}

static STATE: OnceLock<AppState> = OnceLock::new();

/// Send what is due now rather than at the next tick: the owner just approved.
pub fn kick() {
    if secs() <= 0 {
        return;
    }
    if let Some(st) = STATE.get().cloned() {
        tokio::spawn(async move {
            tick(&st).await;
        });
    }
}

/// How a send ended, read from the channel's error prefix.
#[derive(Debug, PartialEq, Clone)]
pub enum Outcome {
    Sent(String),
    /// Nothing went out; the channel could not take it now.
    Retry(String),
    Failed(String),
}

pub fn classify(r: Result<String, String>) -> Outcome {
    match r {
        Ok(id) => Outcome::Sent(id),
        Err(e) if e.starts_with("wait:") || e.starts_with("unavailable:") => Outcome::Retry(e),
        Err(e) => Outcome::Failed(e),
    }
}

async fn send(channel: &str, to: &str, text: &str) -> Result<String, String> {
    match channel {
        "whatsapp" => crate::bridge::whatsapp_app::send_to(to, text).await,
        "imessage" => crate::bridge::imessage::send_to_person(to, text, false).await,
        "sms" => crate::bridge::imessage::send_to_person(to, text, true).await,
        other => Err(format!("final: amux does not send {other} itself")),
    }
}

/// Rows left `sending` by a server that stopped mid-send.
pub fn recover(conn: &rusqlite::Connection, at: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE outbound_requests SET state='failed', done_at=?1,
           result_note='the server stopped while sending this; it may have gone out. Check the chat before sending it again.'
         WHERE state='sending'",
        [at],
    )
}

/// The next due row: approved, or scheduled and its time has come, not
/// waiting out a retry. Claimed by moving it to `sending`. A text the send
/// script filed for a message with a file (`outbound::carries_file`) is never
/// claimed: the server has no file to attach, and typing the text alone would
/// send the words without the photo. Its worker's own run spends it.
/// A claimed row: id, channel, recipient, text, the state it was claimed
/// from, and the time it was due.
pub type Claimed = (i64, String, String, String, String, i64);

pub fn claim(conn: &rusqlite::Connection, at: i64) -> rusqlite::Result<Option<Claimed>> {
    // Pacing (api/outbound_pace.rs): a due message whose account has sent its
    // day's share, or sent one moments ago, waits for its slot in
    // next_try_at. That costs it no attempt, and the next due message on
    // another channel or account is still considered.
    let mut st = conn.prepare(
        "SELECT id, channel, recipient, body, state, COALESCE(send_at, decided_at, created_at), action, COALESCE(account, '')
           FROM outbound_requests
          WHERE channel IN ('whatsapp', 'imessage', 'sms')
            AND (state='approved' OR (state='scheduled' AND send_at <= ?1))
            AND COALESCE(next_try_at, 0) <= ?1
            AND NOT (rtrim(body) LIKE '%[file: %]')
          ORDER BY COALESCE(send_at, decided_at) LIMIT 20",
    )?;
    let rows: Vec<_> = st
        .query_map([at], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,
                r.get::<_, String>(4)?, r.get::<_, i64>(5)?, r.get::<_, String>(6)?, r.get::<_, String>(7)?))
        })?
        .flatten()
        .collect();
    drop(st);
    for (id, ch, to, body, prev, due, action, account) in rows {
        if crate::api::outbound_pace::enabled() {
            let (pch, kind, p) = crate::api::outbound_pace::judge_outbound(conn, &ch, &action, &account, at, id);
            if !p.allowed {
                conn.execute("UPDATE outbound_requests SET next_try_at=?2, result_note=?3 WHERE id=?1",
                    rusqlite::params![id, p.next_at, p.explain(&pch, kind)])?;
                crate::api::outbound_pace::log_held("outbound_sender", &crate::api::outbound::id_label(id), &pch, kind, &p);
                continue;
            }
        }
        let k = conn.execute("UPDATE outbound_requests SET state='sending' WHERE id=?1 AND state=?2", rusqlite::params![id, prev])?;
        if k == 1 {
            return Ok(Some((id, ch, to, body, prev, due)));
        }
    }
    Ok(None)
}

pub fn finish(conn: &rusqlite::Connection, id: i64, prev: &str, due: i64, out: &Outcome, at: i64) -> rusqlite::Result<&'static str> {
    let (state, note, next): (&str, String, Option<i64>) = match out {
        Outcome::Sent(mid) => ("sent", format!("sent: {mid}"), None),
        Outcome::Retry(e) if at - due < GIVE_UP_S => (if prev == "scheduled" { "scheduled" } else { "approved" }, e.clone(), Some(at + RETRY_S)),
        Outcome::Retry(e) => ("failed", format!("gave up after a day of waiting for the channel: {e}"), None),
        Outcome::Failed(e) => ("failed", e.clone(), None),
    };
    let done = matches!(state, "sent" | "failed").then_some(at);
    conn.execute(
        "UPDATE outbound_requests SET state=?2, result_note=?3, next_try_at=?4, done_at=COALESCE(?5, done_at) WHERE id=?1 AND state='sending'",
        rusqlite::params![id, state, note, next, done],
    )?;
    Ok(match state {
        "sent" => "sent",
        "failed" => "failed",
        _ => "retry",
    })
}

pub async fn tick(state: &AppState) -> usize {
    let mut n = 0;
    // A bounded pass: a backlog drains over a few ticks, not in one burst.
    for _ in 0..20 {
        let at = now();
        let cell = Arc::new(Mutex::new(None));
        let w = cell.clone();
        let claimed = state
            .store
            .write_async(move |conn| {
                let c = claim(conn, at)?;
                let applied = c.is_some();
                *w.lock().unwrap_or_else(|e| e.into_inner()) = c;
                Ok(crate::db::WriteOutcome { applied, events: vec![] })
            })
            .await;
        let got = cell.lock().unwrap_or_else(|e| e.into_inner()).take();
        let row = match (claimed, got) {
            (Ok(_), Some(r)) => r,
            (Ok(_), None) => break,
            (Err(e), _) => {
                tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "outbound_sender_claim_failed",
                    "outbound: could not claim a due message; nothing was sent");
                break;
            }
        };
        let (id, ch, to, body, prev, due) = row;
        let out = classify(send(&ch, &to, &body).await);
        let label = crate::api::outbound::id_label(id);
        let out2 = out.clone();
        let at = now();
        let pv = prev.clone();
        let vcell = Arc::new(Mutex::new("retry"));
        let vw = vcell.clone();
        let res = state
            .store
            .write_async(move |conn| {
                let v = finish(conn, id, &pv, due, &out2, at)?;
                *vw.lock().unwrap_or_else(|e| e.into_inner()) = v;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .await;
        let verdict = match res {
            Ok(_) => *vcell.lock().unwrap_or_else(|e| e.into_inner()),
            Err(e) => {
                tracing::error!(id = %label, error = %e, measured = true, n_considered = 1, verdict = "outbound_sender_record_failed",
                    "outbound: a message's send result could not be recorded; it stays 'sending' and is marked failed (check the chat) on restart");
                continue;
            }
        };
        match (&out, verdict) {
            (Outcome::Sent(mid), _) => {
                n += 1;
                tracing::info!(id = %label, channel = %ch, message = %mid, measured = true, n_considered = 1, verdict = "outbound_server_sent",
                    "outbound: an approved message went out from the owner's account");
            }
            (Outcome::Retry(e), "retry") => {
                tracing::info!(id = %label, channel = %ch, why = %e, measured = true, n_considered = 1, verdict = "outbound_server_send_waiting",
                    "outbound: the channel could not take an approved message now; it is tried again in a minute");
            }
            (Outcome::Retry(e) | Outcome::Failed(e), _) => {
                tracing::warn!(id = %label, channel = %ch, error = %e, measured = true, n_considered = 1, verdict = "outbound_server_send_failed",
                    "outbound: an approved message was not sent; it shows as failed in Outbound");
                crate::api::ops::report_soon(&state.store, "outbound.send", &label, &format!("Send {label} on {ch}"), "", crate::api::ops::Now::Failed(e)).await;
            }
        }
    }
    n
}

pub fn spawn(state: AppState) -> Option<super::PeriodicTask> {
    let secs = secs();
    if secs <= 0 {
        tracing::info!(measured = true, n_considered = 0, verdict = "outbound_sender_off", "outbound: AMUX_OUTBOUND_SENDER_SECS=0, approved WhatsApp, iMessage and SMS messages are not sent");
        return None;
    }
    if STATE.set(state.clone()).is_err() {
        tracing::info!(measured = true, n_considered = 1, verdict = "outbound_sender_already_started", "outbound: the sender was started twice; the first state is kept");
    }
    let at = now();
    let st0 = state.clone();
    tokio::spawn(async move {
        let n = Arc::new(Mutex::new(0usize));
        let nw = n.clone();
        let r = st0.store.write_async(move |conn| {
            let k = recover(conn, at)?;
            *nw.lock().unwrap_or_else(|e| e.into_inner()) = k;
            Ok(crate::db::WriteOutcome { applied: k > 0, events: vec![] })
        }).await;
        let k = *n.lock().unwrap_or_else(|e| e.into_inner());
        if r.is_ok() && k > 0 {
            tracing::warn!(n = k, measured = true, n_considered = k, verdict = "outbound_send_interrupted",
                "outbound: messages were mid-send when the server stopped; marked failed so they are not sent twice");
        }
    });
    Some(super::spawn_periodic(JOB, secs as u64, move || {
        let st = state.clone();
        async move {
            tick(&st).await;
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> rusqlite::Connection {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../migrations/0175_outbound_requests.sql")).unwrap();
        c.execute_batch(include_str!("../../migrations/0194_outbound_server_send.sql")).unwrap();
        c
    }

    fn add(c: &rusqlite::Connection, channel: &str, state: &str, send_at: Option<i64>) -> i64 {
        c.execute(
            "INSERT INTO outbound_requests (worker, channel, action, recipient, body, state, created_at, decided_at, send_at)
             VALUES ('w', ?1, 'message', '+15550001111', 'hi', ?2, 100, 100, ?3)",
            rusqlite::params![channel, state, send_at],
        ).unwrap();
        c.last_insert_rowid()
    }

    fn state(c: &rusqlite::Connection, id: i64) -> String {
        c.query_row("SELECT state FROM outbound_requests WHERE id=?1", [id], |r| r.get(0)).unwrap()
    }

    /// Pacing: a second WhatsApp message right after one was sent waits for
    /// its slot in next_try_at (no attempt spent) while an iMessage still
    /// goes; once the slot comes it is claimed.
    #[test]
    fn a_message_too_soon_after_the_last_waits_for_its_slot_and_others_still_go() {
        let c = conn();
        let sent = add(&c, "whatsapp", "approved", None);
        assert_eq!(claim(&c, 1000).unwrap().map(|r| r.0), Some(sent));
        c.execute("UPDATE outbound_requests SET state='sent', done_at=1000 WHERE id=?1", [sent]).unwrap();
        let next = add(&c, "whatsapp", "approved", None);
        let other = add(&c, "imessage", "approved", None);
        assert_eq!(claim(&c, 1010).unwrap().map(|r| r.0), Some(other), "the paced WhatsApp is skipped, the iMessage goes");
        let (st, at, note): (String, i64, String) = c
            .query_row("SELECT state, next_try_at, result_note FROM outbound_requests WHERE id=?1", [next], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        assert_eq!(st, "approved", "held, not failed and not sending");
        let gap = crate::api::outbound_pace::rule("whatsapp", "message").gap_s;
        assert!(at >= 1000 + gap && at <= 1000 + gap + gap / 2, "next try {at} is the gap plus jitter after the last send");
        assert!(note.contains("apart"), "{note}");
        assert!(claim(&c, at - 1).unwrap().is_none());
        assert_eq!(claim(&c, at).unwrap().map(|r| r.0), Some(next));
    }

    /// Approved goes now, scheduled only at its time, held and browser
    /// channels never; a claim is taken once.
    #[test]
    fn only_due_server_sent_messages_are_claimed_once() {
        let c = conn();
        let held = add(&c, "whatsapp", "held", None);
        let x = add(&c, "x", "approved", None);
        let later = add(&c, "whatsapp", "scheduled", Some(5000));
        let now_ = add(&c, "whatsapp", "approved", None);
        let got = claim(&c, 1000).unwrap().unwrap();
        assert_eq!(got.0, now_);
        assert_eq!(state(&c, now_), "sending");
        assert!(claim(&c, 1000).unwrap().is_none(), "nothing else is due: {} {} {}", state(&c, held), state(&c, x), state(&c, later));
        let due = claim(&c, 5000).unwrap().unwrap();
        assert_eq!((due.0, due.4.as_str()), (later, "scheduled"));
    }

    /// An unavailable channel waits a minute and keeps its state; after a day
    /// it fails; a hard error fails at once; a send is recorded with its id.
    #[test]
    fn waits_retry_then_give_up_and_results_are_recorded() {
        let c = conn();
        let id = add(&c, "whatsapp", "scheduled", Some(1000));
        claim(&c, 1000).unwrap().unwrap();
        assert_eq!(finish(&c, id, "scheduled", 1000, &classify(Err("unavailable: not linked".into())), 1010).unwrap(), "retry");
        assert_eq!(state(&c, id), "scheduled");
        assert!(claim(&c, 1030).unwrap().is_none(), "not before the retry time");
        claim(&c, 1071).unwrap().unwrap();
        assert_eq!(finish(&c, id, "scheduled", 1000, &classify(Err("wait: locked".into())), 1000 + GIVE_UP_S + 1).unwrap(), "failed");
        let b = add(&c, "imessage", "approved", None);
        claim(&c, 2000).unwrap().unwrap();
        assert_eq!(finish(&c, b, "approved", 100, &classify(Err("final: not on WhatsApp".into())), 2000).unwrap(), "failed");
        let s = add(&c, "sms", "approved", None);
        claim(&c, 2000).unwrap().unwrap();
        assert_eq!(finish(&c, s, "approved", 100, &classify(Ok("wa:ABC".into())), 2000).unwrap(), "sent");
        let note: String = c.query_row("SELECT result_note FROM outbound_requests WHERE id=?1", [s], |r| r.get(0)).unwrap();
        assert_eq!(note, "sent: wa:ABC");
    }

    /// OUT-48, 2026-12-23: the send script filed a photo's caption as
    /// "<text> [file: <name>]". The server cannot attach the file, so it never
    /// claims that row; the worker's own run of the command spends it.
    #[test]
    fn a_message_with_a_file_is_left_for_the_worker_script() {
        let c = conn();
        let photo = add(&c, "whatsapp", "approved", None);
        c.execute("UPDATE outbound_requests SET body='here it is [file: photo.jpg]' WHERE id=?1", [photo]).unwrap();
        assert!(crate::api::outbound::carries_file("here it is [file: photo.jpg]"));
        assert!(!crate::api::outbound::carries_file("a [file: note] and more words"));
        assert!(claim(&c, 1000).unwrap().is_none(), "the server never types a file's caption alone");
        assert_eq!(state(&c, photo), "approved", "left approved for the worker's own run");
        let text = add(&c, "whatsapp", "approved", None);
        assert_eq!(claim(&c, 1000).unwrap().map(|r| r.0), Some(text), "a plain text still goes");
    }

    /// A server that stopped mid-send leaves `sending`: it is never resent.
    #[test]
    fn a_send_interrupted_by_a_restart_fails_and_is_not_resent() {
        let c = conn();
        let id = add(&c, "whatsapp", "approved", None);
        claim(&c, 1000).unwrap().unwrap();
        assert_eq!(recover(&c, 2000).unwrap(), 1);
        assert_eq!(state(&c, id), "failed");
        assert!(claim(&c, 3000).unwrap().is_none());
    }
}
