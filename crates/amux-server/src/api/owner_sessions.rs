//! Owner sessions, one per signed-in device (GitHub #558).
//!
//! The cookie holds a random secret; the row holds its hash, keyed by the owner
//! token. A session ends when it expires, sits unused for `IDLE_S`, is signed
//! out here or from another device, or the owner token changes.

use super::static_files::{cookie_value, OWNER_COOKIE};
use super::AppState;
use crate::db::WriteOutcome;
use axum::http::{header, HeaderMap};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use sha2::Digest;

pub(crate) const MAX_AGE_S: i64 = 2_592_000;
const IDLE_S: f64 = 14.0 * 86_400.0;
/// `last_seen` moves at most this often, so a page load is not always a write.
const SEEN_EVERY_S: f64 = 300.0;
/// The row standing for the cookie every device shared before this.
const SHARED: &str = "shared";

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Session {
    pub id: String,
    pub shared: bool,
}

fn hash(owner: &str, secret: &str) -> String {
    hex::encode(sha2::Sha256::digest(format!("amux-owner-session-v2:{owner}:{secret}")))
}

/// The value every device shared. Still recognized, never issued.
pub(crate) fn shared_value(owner: &str) -> String {
    hex::encode(sha2::Sha256::digest(format!("amux-owner-session:{owner}")))
}

/// Start a session for a sign-in the caller has verified. Returns the cookie's
/// secret, or `None` (logged) when it could not be stored: an unstored session
/// could never be revoked, so it is not handed out.
pub(crate) async fn issue(state: &AppState, headers: &HeaderMap, via: &'static str, max_age: i64) -> Option<String> {
    let owner = state.auth_token.as_deref()?;
    let mut b = [0u8; 40];
    if let Err(e) = getrandom::fill(&mut b) {
        tracing::error!(target: "amux::auth", error = %e, via, verdict = "owner_session_not_issued", "no OS random source for a session");
        return None;
    }
    let (secret, id) = (hex::encode(&b[..32]), hex::encode(&b[32..]));
    let (h, id2) = (hash(owner, &secret), id.clone());
    let ua: String = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("").chars().take(300).collect();
    let now = crate::config::now_f64();
    let wrote = state.store.write_async(move |c| {
        // Ended sessions are kept a month, then dropped.
        c.execute("DELETE FROM owner_sessions WHERE id <> ?1 AND MIN(expires_at, COALESCE(revoked_at, expires_at)) < ?2",
            params![SHARED, now - MAX_AGE_S as f64])?;
        c.execute("INSERT INTO owner_sessions (id, secret_hash, created_at, last_seen, expires_at, via, user_agent) \
            VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6)", params![id2, h, now, now + max_age as f64, via, ua])?;
        Ok(WriteOutcome { applied: true, events: vec![] })
    }).await;
    match wrote {
        Ok(_) => {
            tracing::info!(target: "amux::auth", session = %id, via, max_age, measured = true, n_considered = 1,
                verdict = "owner_session_issued", "a device signed in as the owner");
            Some(secret)
        }
        Err(e) => {
            tracing::error!(target: "amux::auth", error = %e, via, verdict = "owner_session_not_issued", "the session could not be stored");
            None
        }
    }
}

/// The live owner session this request's cookie names. A store that cannot be
/// read answers `None`: an unchecked session may have been revoked.
pub(crate) fn current(state: &AppState, headers: &HeaderMap) -> Option<Session> {
    let owner = state.auth_token.as_deref()?;
    let secret = cookie_value(headers, OWNER_COOKIE)?;
    let shared = super::auth::constant_time_eq(secret.as_bytes(), shared_value(owner).as_bytes());
    let key = if shared { SHARED.to_string() } else { hash(owner, secret) };
    let now = crate::config::now_f64();
    let row = state.store.read().and_then(|c| Ok(c.query_row(
        "SELECT id, last_seen FROM owner_sessions WHERE secret_hash = ?1 AND revoked_at IS NULL AND expires_at > ?2 AND (id = ?3 OR last_seen > ?4)",
        params![key, now, SHARED, now - IDLE_S], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))).optional()?));
    let (id, seen) = match row {
        Ok(r) => r?,
        Err(e) => {
            tracing::warn!(target: "amux::auth", error = %e, measured = false, verdict = "owner_session_unread", "a session could not be checked, so it was refused");
            return None;
        }
    };
    if now - seen > SEEN_EVERY_S {
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let (store, id) = (state.store.clone(), id.clone());
            rt.spawn(async move {
                let w = store.write_async(move |c| {
                    c.execute("UPDATE owner_sessions SET last_seen = ?2 WHERE id = ?1", params![id, now])?;
                    Ok(WriteOutcome { applied: true, events: vec![] })
                }).await;
                if let Err(e) = w {
                    tracing::warn!(target: "amux::auth", error = %e, verdict = "owner_session_seen_unwritten", "a session's last use was not recorded");
                }
            });
        }
    }
    Some(Session { shared: id == SHARED, id })
}

/// End one session, or every session (`None`). Returns how many ended.
pub(crate) async fn revoke(state: &AppState, id: Option<String>, by: &'static str) -> anyhow::Result<usize> {
    let now = crate::config::now_f64();
    let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (n2, id2) = (n.clone(), id.clone());
    state.store.write_async(move |c| {
        let k = c.execute("UPDATE owner_sessions SET revoked_at = ?1 WHERE revoked_at IS NULL AND (?2 IS NULL OR id = ?2)", params![now, id2])?;
        n2.store(k, std::sync::atomic::Ordering::SeqCst);
        Ok(WriteOutcome { applied: k > 0, events: vec![] })
    }).await?;
    let ended = n.load(std::sync::atomic::Ordering::SeqCst);
    tracing::info!(target: "amux::auth", session = %id.as_deref().unwrap_or("all"), by, ended, measured = true, n_considered = ended,
        verdict = "owner_session_revoked", "owner sessions were signed out");
    Ok(ended)
}

/// The devices signed in now, newest use first. Never a secret or its hash.
pub(crate) fn list(state: &AppState, mine: Option<&str>) -> anyhow::Result<Vec<Value>> {
    let now = crate::config::now_f64();
    let c = state.store.read()?;
    let mut st = c.prepare("SELECT id, created_at, last_seen, expires_at, via, user_agent FROM owner_sessions \
        WHERE revoked_at IS NULL AND expires_at > ?1 AND (id = ?2 OR last_seen > ?3) ORDER BY last_seen DESC")?;
    let rows = st.query_map(params![now, SHARED, now - IDLE_S], |r| {
        let id: String = r.get(0)?;
        Ok(json!({"current": mine == Some(id.as_str()), "shared": id == SHARED, "id": id, "created_at": r.get::<_, f64>(1)?,
            "last_seen": r.get::<_, f64>(2)?, "expires_at": r.get::<_, f64>(3)?, "via": r.get::<_, String>(4)?,
            "user_agent": r.get::<_, String>(5)?}))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(store: std::sync::Arc<crate::db::Store>, owner: &str) -> AppState {
        AppState { store, started: std::time::Instant::now(), build_hash: "test".into(), auth_token: Some(owner.into()),
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)) }
    }
    fn cookie(v: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, format!("{OWNER_COOKIE}={v}").parse().unwrap());
        h
    }
    fn sql(st: &AppState, q: &'static str) {
        st.store.write(move |c| { c.execute(q, [])?; Ok(WriteOutcome { applied: true, events: vec![] }) }).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_device_has_its_own_session_that_ends_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        let st = state(store.clone(), "tok");
        let none = HeaderMap::new();
        let phone = issue(&st, &none, "bearer", MAX_AGE_S).await.unwrap();
        let mac = issue(&st, &none, "desktop_handoff", MAX_AGE_S).await.unwrap();
        assert_ne!(phone, mac);
        let id = current(&st, &cookie(&phone)).expect("a new session is live").id;
        assert_eq!(list(&st, Some(&id)).unwrap().iter().filter(|s| s["current"] == true).count(), 1);
        assert!(!serde_json::to_string(&list(&st, None).unwrap()).unwrap().contains(&hash("tok", &phone)), "no hash leaves the server");
        assert_eq!(revoke(&st, Some(id), "test").await.unwrap(), 1);
        assert!(current(&st, &cookie(&phone)).is_none(), "the lost phone is out");
        assert!(current(&st, &cookie(&mac)).is_some(), "the Mac is not");
        assert!(current(&state(store.clone(), "rotated"), &cookie(&mac)).is_none(), "a new owner token ends every session");
        assert!(current(&st, &cookie("guess")).is_none());

        sql(&st, "UPDATE owner_sessions SET last_seen = unixepoch() - 15 * 86400 WHERE id <> 'shared'");
        assert!(current(&st, &cookie(&mac)).is_none(), "unused for two weeks");
        let short = issue(&st, &none, "cloudflare_access", 60).await.unwrap();
        assert!(current(&st, &cookie(&short)).is_some());
        sql(&st, "UPDATE owner_sessions SET expires_at = unixepoch() - 1 WHERE id <> 'shared'");
        assert!(current(&st, &cookie(&short)).is_none(), "the server ends it, whatever the browser keeps");

        let old = cookie(&shared_value("tok"));
        assert!(current(&st, &old).expect("a signed-in device survives the upgrade").shared);
        let live = issue(&st, &none, "bearer", MAX_AGE_S).await.unwrap();
        assert!(revoke(&st, None, "test").await.unwrap() >= 2);
        assert!(current(&st, &old).is_none() && current(&st, &cookie(&live)).is_none(), "everywhere includes the shared cookie");
    }
}
