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
fn live(conn: &Connection, at: i64) -> rusqlite::Result<Vec<(String, Value)>> {
    conn.prepare(
        "SELECT i.token, m.email, COALESCE(m.name,''), COALESCE(i.via,'invite'), i.used_at, i.expires_at, i.mfa_at IS NOT NULL
         FROM org_invites i JOIN org_members m ON m.id = i.used_by
         WHERE i.used_at IS NOT NULL AND (COALESCE(i.via,'invite') <> 'sso' OR i.expires_at > ?1)
         ORDER BY i.used_at DESC",
    )?
    .query_map([at], |r| {
        let (token, via): (String, String) = (r.get(0)?, r.get(3)?);
        let expires: Option<i64> = (via == "sso").then(|| r.get(5)).transpose()?;
        let v = json!({"id": public_id(&token), "email": r.get::<_, String>(1)?, "name": r.get::<_, String>(2)?, "via": via,
            "signed_in_at": r.get::<_, i64>(4)?, "expires_at": expires, "second_factor": r.get::<_, bool>(6)?});
        Ok((token, v))
    })?
    .collect()
}

/// Whether the session named `id` still signs someone in.
pub(super) async fn is_live(state: &AppState, id: &str) -> bool {
    let id = id.to_string();
    state.store.read_async(move |c| Ok(live(c, chrono::Utc::now().timestamp())?.iter().any(|(t, _)| public_id(t) == id))).await.unwrap_or(false)
}

async fn list(State(state): State<AppState>) -> Response {
    let read = state.store.read_async(|c| Ok(live(c, chrono::Utc::now().timestamp())?)).await;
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
    let Some((token, v)) = live(conn, at)?.into_iter().find(|(t, _)| public_id(t) == id) else { return Ok(None) };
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
        let rows: Vec<Value> = live(&c, 100).unwrap().into_iter().map(|(_, v)| v).collect();
        assert_eq!(rows.iter().map(|r| r["via"].as_str().unwrap()).collect::<Vec<_>>(), ["sso", "invite"], "an invite session does not expire; an expired sso one is gone");
        assert!(!json!(rows).to_string().contains("tok-"), "{rows:?}");
        let id = rows[0]["id"].as_str().unwrap().to_string();
        assert_eq!(end_in(&c, &id, "owner", 100).unwrap().as_deref(), Some("member:a@x.io"));
        assert_eq!(end_in(&c, &id, "owner", 100).unwrap(), None);
        assert_eq!(live(&c, 100).unwrap().len(), 1);
    }
}
