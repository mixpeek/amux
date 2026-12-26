//! What the Apps detail view manages about an HTML app beyond its routes and
//! keys: traffic, one request's detail, and the app's own signed-up users.
//!
//! Users live in the app's `page.db` (`page_api.rs` AUTH_SCHEMA), so an app
//! stays one folder that moves whole. A sign-in token carries the user's
//! `token_version`; blocking, signing out and deleting are read on every
//! request, so they take effect on the next one, not when the token expires.

use super::{page_api, pages, AppState};
use axum::extract::{Path as UrlPath, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const BUCKETS: i64 = 24;
const MAX_CALLS: usize = 50_000;
const MAX_USERS: usize = 500;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/metrics", get(metrics))
        .route("/calls/{id}", get(call_detail))
        .route("/{name}/site", get(get_site).put(put_site))
        .route("/{name}/users", get(list_users))
        .route("/{name}/users/{user_id}", axum::routing::patch(patch_user).delete(delete_user))
}

fn bad(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

fn site_json(s: &pages::Site) -> Response {
    Json(json!({ "analytics": !s.uncounted, "embed": s.embed })).into_response()
}

async fn get_site(UrlPath(name): UrlPath<String>) -> Response {
    let dir = pages::root().join(&name);
    if !pages::valid_name(&name) || !dir.join("index.html").is_file() {
        return bad(StatusCode::NOT_FOUND, format!("no page named {name}"));
    }
    site_json(&pages::site(&dir))
}

async fn put_site(UrlPath(name): UrlPath<String>, Json(body): Json<Value>) -> Response {
    let dir = pages::root().join(&name);
    if !pages::valid_name(&name) || !dir.join("index.html").is_file() {
        return bad(StatusCode::NOT_FOUND, format!("no page named {name}"));
    }
    match pages::set_site(&dir, &body) {
        Ok(s) => {
            tracing::info!(target: "amux::pages", page = %name, uncounted = s.uncounted, embed = ?s.embed, measured = true, n_considered = 1,
                verdict = "page_site_changed", "an app's visitor and embedding settings changed");
            site_json(&s)
        }
        Err(e) => bad(StatusCode::BAD_REQUEST, e),
    }
}

fn open(dir: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(dir.join("page.db"))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(conn)
}

fn columns(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    conn.prepare("SELECT name FROM pragma_table_info('users')")?
        .query_map([], |r| r.get(0))?
        .collect()
}

/// The app's `users` table is the built-in one, and not a table of its own by that name.
fn built_in(cols: &[String]) -> bool {
    ["id", "email", "password_hash", "role"].iter().all(|c| cols.iter().any(|x| x == c))
}

pub(super) fn ensure_user_columns(conn: &Connection) -> rusqlite::Result<()> {
    let cols = columns(conn)?;
    if !built_in(&cols) {
        return Ok(());
    }
    for (name, ddl) in [
        ("blocked_at", "blocked_at TEXT"),
        ("last_sign_in_at", "last_sign_in_at TEXT"),
        ("token_version", "token_version INTEGER NOT NULL DEFAULT 0"),
    ] {
        if cols.iter().any(|c| c == name) {
            continue;
        }
        match conn.execute_batch(&format!("ALTER TABLE users ADD COLUMN {ddl}")) {
            Err(e) if !e.to_string().contains("duplicate column") => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// The user's role now, or `None` when the token no longer signs them in.
pub(super) fn live_role(dir: &Path, user_id: &str, token_version: i64) -> Option<String> {
    let conn = open(dir).ok()?;
    ensure_user_columns(&conn).ok()?;
    conn.query_row(
        "SELECT role FROM users WHERE id = ?1 AND blocked_at IS NULL AND token_version = ?2",
        rusqlite::params![user_id, token_version],
        |r| r.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

fn app_dir(name: &str) -> Result<PathBuf, Box<Response>> {
    if !pages::valid_name(name) {
        return Err(Box::new(bad(StatusCode::BAD_REQUEST, "invalid page name")));
    }
    let dir = pages::root().join(name);
    if dir.join("index.html").is_file() {
        Ok(dir)
    } else {
        Err(Box::new(bad(StatusCode::NOT_FOUND, format!("no page named {name}"))))
    }
}

/// Run `f` on the app's database, off the async threads.
async fn on_db<T: Send + 'static>(
    name: &str,
    f: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
) -> Result<T, Box<Response>> {
    let dir = app_dir(name)?;
    match tokio::task::spawn_blocking(move || {
        let conn = open(&dir)?;
        ensure_user_columns(&conn)?;
        f(&conn)
    })
    .await
    {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(Box::new(bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db error: {e}")))),
        Err(e) => Err(Box::new(bad(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")))),
    }
}

async fn list_users(UrlPath(name): UrlPath<String>) -> Response {
    let read = on_db(&name, |conn| {
        if !built_in(&columns(conn)?) {
            return Ok(None);
        }
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?;
        let users = conn
            .prepare(
                "SELECT id, email, name, role, created_at, last_sign_in_at, blocked_at
                 FROM users ORDER BY created_at DESC LIMIT ?1",
            )?
            .query_map([MAX_USERS as i64], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?, "email": r.get::<_, String>(1)?,
                    "name": r.get::<_, String>(2)?, "role": r.get::<_, String>(3)?,
                    "created_at": r.get::<_, String>(4)?,
                    "last_sign_in_at": r.get::<_, Option<String>>(5)?,
                    "blocked_at": r.get::<_, Option<String>>(6)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Some((total, users)))
    })
    .await;
    match read {
        Ok(Some((total, users))) => {
            Json(json!({ "enabled": true, "users": users, "measured": true, "n_considered": total })).into_response()
        }
        Ok(None) => Json(json!({ "enabled": false, "users": [], "measured": true, "n_considered": 0 })).into_response(),
        Err(r) => *r,
    }
}

#[derive(Deserialize)]
struct UserPatch {
    role: Option<String>,
    blocked: Option<bool>,
    #[serde(default)]
    sign_out: bool,
}

async fn patch_user(UrlPath((name, user_id)): UrlPath<(String, String)>, Json(p): Json<UserPatch>) -> Response {
    if let Some(r) = &p.role {
        if r.is_empty() || r.len() > 32 || !r.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) {
            return bad(StatusCode::BAD_REQUEST, "a role is letters, digits, - or _ (up to 32)");
        }
    }
    let (role, blocked, sign_out) = (p.role.clone(), p.blocked, p.sign_out || p.blocked == Some(true));
    if role.is_none() && blocked.is_none() && !sign_out {
        return bad(StatusCode::BAD_REQUEST, "nothing to change (role, blocked or sign_out)");
    }
    let uid = user_id.clone();
    let changed = on_db(&name, move |conn| {
        conn.execute(
            "UPDATE users SET role = COALESCE(?2, role),
                blocked_at = CASE WHEN ?3 IS NULL THEN blocked_at WHEN ?3 THEN COALESCE(blocked_at, strftime('%Y-%m-%dT%H:%M:%fZ','now')) END,
                token_version = token_version + ?4,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
             WHERE id = ?1",
            rusqlite::params![uid, role, blocked, i64::from(sign_out)],
        )
    })
    .await;
    match changed {
        Ok(0) => bad(StatusCode::NOT_FOUND, "no such user"),
        Ok(n) => {
            tracing::info!(target: "amux::page_api", page = %name, user = %user_id, role = ?p.role, blocked = ?p.blocked,
                sign_out, measured = true, n_considered = n, verdict = "page_user_changed", "an app's user was changed");
            Json(json!({ "ok": true })).into_response()
        }
        Err(r) => *r,
    }
}

async fn delete_user(UrlPath((name, user_id)): UrlPath<(String, String)>) -> Response {
    let uid = user_id.clone();
    match on_db(&name, move |conn| {
        let tx = conn.unchecked_transaction()?;
        tx.execute("DELETE FROM sessions WHERE user_id = ?1", [&uid])?;
        let n = tx.execute("DELETE FROM users WHERE id = ?1", [&uid])?;
        tx.commit()?;
        Ok(n)
    })
    .await
    {
        Ok(0) => bad(StatusCode::NOT_FOUND, "no such user"),
        Ok(n) => {
            tracing::info!(target: "amux::page_api", page = %name, user = %user_id, measured = true, n_considered = n,
                verdict = "page_user_deleted", "an app's user was deleted");
            Json(json!({ "ok": true })).into_response()
        }
        Err(r) => *r,
    }
}

async fn call_detail(UrlPath(id): UrlPath<i64>) -> Response {
    let Some(state) = page_api::app_state() else {
        return bad(StatusCode::SERVICE_UNAVAILABLE, "state not ready");
    };
    let read = state
        .store
        .clone()
        .read_async(move |conn| -> anyhow::Result<Option<Value>> {
            Ok(conn
                .query_row(
                    "SELECT id, page, method, path, status, caller, api_key_id, worker, request_body, response_body, duration_ms, created_at
                     FROM page_api_calls WHERE id = ?1",
                    [id],
                    |r| {
                        Ok(json!({
                            "id": r.get::<_, i64>(0)?, "page": r.get::<_, String>(1)?,
                            "method": r.get::<_, String>(2)?, "path": r.get::<_, String>(3)?,
                            "status": r.get::<_, Option<i64>>(4)?, "caller": r.get::<_, Option<String>>(5)?,
                            "api_key_id": r.get::<_, Option<String>>(6)?, "worker": r.get::<_, Option<String>>(7)?,
                            "request_body": r.get::<_, Option<String>>(8)?, "response_body": r.get::<_, Option<String>>(9)?,
                            "duration_ms": r.get::<_, Option<i64>>(10)?, "created_at": r.get::<_, String>(11)?,
                        }))
                    },
                )
                .optional()?)
        })
        .await;
    match read {
        Ok(Some(c)) => Json(c).into_response(),
        Ok(None) => bad(StatusCode::NOT_FOUND, "no such call"),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db error: {e}")),
    }
}

#[derive(Deserialize)]
struct MetricsQuery {
    #[serde(default)]
    page: String,
    since_h: Option<i64>,
}

struct Call {
    page: String,
    route: String,
    status: Option<i64>,
    ms: i64,
    bucket: i64,
}

/// The nearest-rank percentile of sorted durations.
fn percentile(sorted: &[i64], p: usize) -> Option<i64> {
    let rank = (sorted.len() * p).div_ceil(100).max(1);
    sorted.get(rank - 1).copied()
}

fn totals<'a>(calls: impl Iterator<Item = &'a Call>) -> Value {
    let (mut n, mut client, mut server, mut unknown, mut ms) = (0, 0, 0, 0, Vec::new());
    for c in calls {
        n += 1;
        match c.status {
            Some(400..=499) => client += 1,
            Some(500..) => server += 1,
            None => unknown += 1,
            _ => {}
        }
        ms.push(c.ms);
    }
    ms.sort_unstable();
    json!({ "calls": n, "client_errors": client, "server_errors": server, "no_status": unknown,
            "p50_ms": percentile(&ms, 50), "p95_ms": percentile(&ms, 95) })
}

/// GET /api/page-api/metrics?page=&since_h=24: traffic per app, or for one app
/// also over time and by route.
async fn metrics(Query(q): Query<MetricsQuery>) -> Response {
    let Some(state) = page_api::app_state() else {
        return bad(StatusCode::SERVICE_UNAVAILABLE, "state not ready");
    };
    let since_h = q.since_h.unwrap_or(24).clamp(1, 720);
    let one = !q.page.is_empty();
    // One app's calls group by the route that answered, so /items/1 and
    // /items/2 are one line. Another path stands for itself.
    let routes = (one && pages::valid_name(&q.page))
        .then(|| page_api::load_routes_pub(&pages::root().join(&q.page)))
        .flatten()
        .map(|c| c.routes)
        .unwrap_or_default();
    let read = state
        .store
        .clone()
        .read_async(move |conn| -> anyhow::Result<Vec<Call>> {
            let mut st = conn.prepare(
                "SELECT page, method, path, status, COALESCE(duration_ms, 0),
                        CAST((julianday(created_at) - julianday('now', ?1)) * 24 * ?2 / ?3 AS INTEGER)
                 FROM page_api_calls
                 WHERE created_at >= strftime('%Y-%m-%dT%H:%M:%f', 'now', ?1) AND (?4 = '' OR page = ?4)
                 ORDER BY id DESC LIMIT ?5",
            )?;
            let rows = st.query_map(
                rusqlite::params![format!("-{since_h} hours"), BUCKETS, since_h, q.page, MAX_CALLS as i64],
                |r| {
                    Ok(Call {
                        page: r.get(0)?,
                        route: {
                            let (m, p): (String, String) = (r.get(1)?, r.get(2)?);
                            page_api::declared(&routes, &m, &p).unwrap_or_else(|| format!("{m} /{}", p.trim_start_matches('/')))
                        },
                        status: r.get(3)?,
                        ms: r.get(4)?,
                        bucket: r.get::<_, i64>(5)?.clamp(0, BUCKETS - 1),
                    })
                },
            )?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
        .await;
    let calls = match read {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string(), "measured": false, "n_considered": 0, "why_unmeasured": "the call log could not be read" })),
            )
                .into_response()
        }
    };
    let group = |key: fn(&Call) -> &str| {
        let mut m: BTreeMap<&str, Vec<&Call>> = BTreeMap::new();
        for c in &calls {
            m.entry(key(c)).or_default().push(c);
        }
        let mut v: Vec<Value> = m
            .into_iter()
            .map(|(k, c)| {
                let mut t = totals(c.into_iter());
                t["name"] = json!(k);
                t
            })
            .collect();
        v.sort_by_key(|t| std::cmp::Reverse(t["calls"].as_i64()));
        v
    };
    let mut out = json!({
        "since_h": since_h, "total": totals(calls.iter()), "measured": true,
        "n_considered": calls.len(), "truncated": calls.len() >= MAX_CALLS,
    });
    if one {
        out["routes"] = json!(group(|c| &c.route).into_iter().take(20).collect::<Vec<_>>());
        out["buckets"] = json!((0..BUCKETS).map(|b| totals(calls.iter().filter(|c| c.bucket == b))).collect::<Vec<_>>());
    } else {
        out["pages"] = json!(group(|c| &c.page));
    }
    Json(out).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_are_nearest_rank() {
        let v: Vec<i64> = (1..=100).collect();
        assert_eq!((percentile(&v, 50), percentile(&v, 95)), (Some(50), Some(95)));
        assert_eq!((percentile(&[7], 95), percentile(&[], 50)), (Some(7), None));
    }

    #[test]
    fn an_apps_own_users_table_is_left_alone() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE users (id INTEGER, handle TEXT)").unwrap();
        ensure_user_columns(&conn).unwrap();
        assert_eq!(columns(&conn).unwrap(), ["id", "handle"]);
    }

    #[test]
    fn a_blocked_signed_out_or_deleted_user_is_refused_at_once() {
        let d = tempfile::tempdir().unwrap();
        let conn = open(d.path()).unwrap();
        conn.execute_batch(
            "CREATE TABLE users (id TEXT PRIMARY KEY, email TEXT, password_hash TEXT, role TEXT);
             INSERT INTO users VALUES ('u','a@b.c','x','user');",
        )
        .unwrap();
        assert_eq!(live_role(d.path(), "u", 0).as_deref(), Some("user"));
        conn.execute_batch("UPDATE users SET role = 'admin'").unwrap();
        assert_eq!(live_role(d.path(), "u", 0).as_deref(), Some("admin"));
        conn.execute_batch("UPDATE users SET token_version = 1").unwrap();
        assert_eq!(live_role(d.path(), "u", 0), None);
        conn.execute_batch("UPDATE users SET blocked_at = 'now'").unwrap();
        assert_eq!(live_role(d.path(), "u", 1), None);
        conn.execute_batch("DELETE FROM users").unwrap();
        assert_eq!(live_role(d.path(), "u", 1), None);
    }
}
