//! Who is signed in to this server, and ending one of those sign-ins.
//!
//! A member's session is a used `org_invites` row (org.rs, sso.rs). Its token
//! is the credential, so it never leaves here: a session is named by a hash of
//! it. Ending one deletes the row, which the next request reads, and is
//! written to the ledger beside the sign-ins (`GET /api/ledger?kind=identity`).

use super::{mfa, AppState};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Merged into the org routes, behind their owner check.
pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/sessions", axum::routing::get(list))
        .route("/sessions/{id}", axum::routing::delete(end))
}

pub(super) fn public_id(token: &str) -> String {
    hex::encode(&Sha256::digest(token.as_bytes())[..12])
}

/// Every session `org::lookup_member` would accept at `at`, newest first, with its token.
/// Hours a sign-in from an invite lives without being used. `None`: it does not end by itself.
pub(super) const HOURS_ENV: &str = "AMUX_SESSION_HOURS";

/// Seconds an unused invite sign-in lives, 0 for no limit. A value that is not a whole number above
/// zero is said in the log and read as the shortest one, never as no limit.
pub(super) fn idle_secs() -> i64 {
    idle_from(std::env::var(HOURS_ENV).ok().as_deref())
}

fn idle_from(v: Option<&str>) -> i64 {
    let Some(v) = v.map(|v| v.trim().trim_matches('"')).filter(|v| !v.is_empty()) else { return 0 };
    match v.parse::<i64>() {
        Ok(h) if h > 0 => h.saturating_mul(3600),
        _ => {
            tracing::warn!(setting = HOURS_ENV, measured = true, n_considered = 1, verdict = "session_hours_unreadable",
                "not a whole number of hours above zero: invite sign-ins end after one unused hour until it is fixed");
            3600
        }
    }
}

/// Whether the used `org_invites` row `i` still signs its member in: the one rule, for the request
/// check (org.rs) and for the list. `now` and `idle` name the statement's parameters.
pub(super) fn live_sql(now: &str, idle: &str) -> String {
    format!("(CASE WHEN COALESCE(i.via,'invite')='sso' THEN i.expires_at > {now} \
             ELSE {idle} = 0 OR COALESCE(i.seen_at, i.used_at) > {now} - {idle} END)")
}

/// How far behind `seen_at` may be: one write an hour for a person who is here all day, and at most
/// a quarter of a short limit, so somebody at work is never signed out.
fn seen_every(idle: i64) -> i64 {
    if idle > 0 { (idle / 4).min(3600) } else { 3600 }
}

pub(super) fn seen_is_old(seen_at: Option<i64>, now: i64, idle: i64) -> bool {
    seen_at.is_none_or(|s| now - s >= seen_every(idle))
}

fn seen_in(conn: &Connection, token: &str, at: i64) -> rusqlite::Result<usize> {
    conn.execute("UPDATE org_invites SET seen_at = MAX(COALESCE(seen_at,0), ?1) WHERE token = ?2 AND used_at IS NOT NULL", rusqlite::params![at, token])
}

/// A member's sign-in was used just now.
pub(super) async fn seen(state: &AppState, token: &str) {
    let (token, at) = (token.to_string(), chrono::Utc::now().timestamp());
    let done = state.store.write_async(move |c| Ok(crate::db::WriteOutcome { applied: seen_in(c, &token, at)? > 0, events: vec![] })).await;
    if let Err(e) = done {
        tracing::warn!(error = %e, measured = false, n_considered = 1, verdict = "session_seen_not_saved",
            "when a member's sign-in was last used could not be saved; it may end early");
    }
}

fn live(conn: &Connection, at: i64, idle: i64) -> rusqlite::Result<Vec<(String, Value)>> {
    conn.prepare(&format!(
        "SELECT i.token, m.email, COALESCE(m.name,''), COALESCE(i.via,'invite'), i.used_at, i.expires_at, i.mfa_at IS NOT NULL, i.seen_at
         FROM org_invites i JOIN org_members m ON m.id = i.used_by
         WHERE i.used_at IS NOT NULL AND {}
         ORDER BY i.used_at DESC", live_sql("?1", "?2")),
    )?
    .query_map([at, idle], |r| {
        let (token, via): (String, String) = (r.get(0)?, r.get(3)?);
        let (used, seen): (i64, Option<i64>) = (r.get(4)?, r.get(7)?);
        let expires: Option<i64> = if via == "sso" { r.get(5)? } else { (idle > 0).then(|| seen.unwrap_or(used).saturating_add(idle)) };
        let v = json!({"id": public_id(&token), "email": r.get::<_, String>(1)?, "name": r.get::<_, String>(2)?, "via": via,
            "signed_in_at": used, "last_used_at": seen, "expires_at": expires, "second_factor": r.get::<_, bool>(6)?});
        Ok((token, v))
    })?
    .collect()
}

/// Whether the session named `id` still signs someone in.
pub(super) async fn is_live(state: &AppState, id: &str) -> bool {
    let id = id.to_string();
    state.store.read_async(move |c| Ok(live(c, chrono::Utc::now().timestamp(), idle_secs())?.iter().any(|(t, _)| public_id(t) == id))).await.unwrap_or(false)
}

async fn list(State(state): State<AppState>) -> Response {
    let read = state.store.read_async(|c| Ok(live(c, chrono::Utc::now().timestamp(), idle_secs())?)).await;
    match read {
        Ok(rows) => {
            let sessions: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
            let n = sessions.len();
            Json(json!({"sessions": sessions, "measured": true, "n_considered": n})).into_response()
        }
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "sessions could not be read", "measured": false,
            "n_considered": 0, "why_unmeasured": e.to_string()}))).into_response(),
    }
}

/// End the session named `id`: whose it was, or `None` when there is none.
fn end_in(conn: &Connection, id: &str, by: &str, at: i64) -> rusqlite::Result<Option<String>> {
    let Some((token, v)) = live(conn, at, idle_secs())?.into_iter().find(|(t, _)| public_id(t) == id) else { return Ok(None) };
    conn.execute("DELETE FROM org_invites WHERE token = ?1", [&token])?;
    let who = format!("member:{}", v["email"].as_str().unwrap_or(""));
    mfa::record(conn, by, "owner_policy", "session_ended", &who, "allowed", "applied");
    Ok(Some(who))
}

async fn end(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    // The owner check let this through; the record names who it actually was.
    let by = super::human_proof::proven(&headers).map(|p| p.actor())
        .or_else(|| super::session_verbs::admin_origin(&headers, "session_ended").map(|w| format!("worker:{w}")))
        .unwrap_or_else(|| "owner (unproven)".into());
    let done = mfa::write_value(&state, move |c| {
        let who = end_in(c, &id, &by, chrono::Utc::now().timestamp())?;
        Ok(json!({"ok": who.is_some(), "member": who}))
    })
    .await;
    match done {
        Ok(v) if v["ok"] == json!(true) => {
            tracing::info!(member = %v["member"], measured = true, n_considered = 1, verdict = "member_session_ended",
                "the owner ended a member's session");
            Json(v).into_response()
        }
        Ok(_) => (StatusCode::NOT_FOUND, Json(json!({"error": "no such session"}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_is_listed_without_its_token_and_ends_once() {
        let c = crate::db::migrate::test_memdb();
        c.execute_batch(
            "INSERT INTO org_members (id,email,name,joined_at) VALUES ('m','a@x.io','A',1);
             INSERT INTO org_invites (token,email,created_at,expires_at,used_at,used_by,via) VALUES
               ('tok-invite','a@x.io',1,2,5,'m','invite'), ('tok-sso','a@x.io',1,900,6,'m','sso'),
               ('tok-old-sso','a@x.io',1,90,7,'m','sso'), ('tok-unused','a@x.io',1,900,NULL,NULL,'invite');",
        )
        .unwrap();
        let rows: Vec<Value> = live(&c, 100, 0).unwrap().into_iter().map(|(_, v)| v).collect();
        assert_eq!(rows.iter().map(|r| r["via"].as_str().unwrap()).collect::<Vec<_>>(), ["sso", "invite"], "an invite session does not expire; an expired sso one is gone");
        assert!(!json!(rows).to_string().contains("tok-"), "{rows:?}");
        let id = rows[0]["id"].as_str().unwrap().to_string();
        assert_eq!(end_in(&c, &id, "owner", 100).unwrap().as_deref(), Some("member:a@x.io"));
        assert_eq!(end_in(&c, &id, "owner", 100).unwrap(), None);
        assert_eq!(live(&c, 100, 0).unwrap().len(), 1);
    }

    #[test]
    fn an_invite_sign_in_ends_when_it_is_not_used_and_goes_on_while_it_is() {
        let c = crate::db::migrate::test_memdb();
        c.execute_batch(
            "INSERT INTO org_members (id,email,name,joined_at) VALUES ('m','a@x.io','A',1);
             INSERT INTO org_invites (token,email,created_at,expires_at,used_at,used_by,via,seen_at) VALUES
               ('here','a@x.io',1,2,10,'m','invite',9000), ('away','a@x.io',1,2,10,'m',NULL,5000), ('never','a@x.io',1,2,10,'m','invite',NULL),
               ('company','a@x.io',1,20000,10,'m','sso',NULL);",
        )
        .unwrap();
        let on = |idle| { let mut v: Vec<String> = live(&c, 10_000, idle).unwrap().into_iter().map(|(t, _)| t).collect(); v.sort(); v };
        assert_eq!(on(0), ["away", "company", "here", "never"], "with no limit set nothing changes");
        assert_eq!(on(3600), ["company", "here"], "unused for longer than the limit is over, and the company's own end is not touched");
        assert_eq!(seen_in(&c, "here", 12_000).unwrap(), 1);
        let (_, v) = live(&c, 13_000, 3600).unwrap().into_iter().find(|(t, _)| t == "here").expect("used again, so it goes on");
        assert_eq!(v["expires_at"], 15_600);
        assert_eq!(seen_in(&c, "no-such", 1).unwrap(), 0);
    }

    #[test]
    fn a_limit_that_cannot_be_read_is_never_no_limit() {
        assert_eq!([None, Some(""), Some("336"), Some("\"12\"")].map(idle_from), [0, 0, 336 * 3600, 12 * 3600]);
        assert_eq!([Some("0"), Some("-1"), Some("two weeks"), Some("1.5")].map(idle_from), [3600; 4]);
    }

    #[test]
    fn a_person_at_work_is_saved_as_seen_well_inside_the_limit() {
        assert!(seen_is_old(None, 5, 0));
        assert!(!seen_is_old(Some(0), 3599, 0) && seen_is_old(Some(0), 3600, 0));
        assert!(seen_is_old(Some(0), 900, 3600), "a one hour limit saves every quarter of an hour");
        assert!(seen_is_old(Some(0), 3600, 336 * 3600));
    }
}
