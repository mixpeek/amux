//! Worker-backed page APIs: external callers hit HTTP endpoints whose logic
//! lives in a worker's judgment, with every call logged in both the page's
//! own SQLite and amux's central store.
//!
//! A page declares its routes in `routes.json`:
//! ```json
//! { "routes": [
//!   { "method": "GET",  "path": "/items",     "description": "List items" },
//!   { "method": "POST", "path": "/items",     "description": "Create an item" },
//!   { "method": "GET",  "path": "/items/:id", "description": "Get one item" }
//! ]}
//! ```
//!
//! An incoming request to `/pages/<name>/api/<path>` (authenticated, inside
//! amux) or `/pub/<id>/api/<path>` (public, with an API key) is:
//!
//! 1. Validated against `routes.json` (404 if no matching route).
//! 2. Written to the page's `api_calls` table with status `pending`.
//! 3. Delivered to the worker as an ask (the same mechanism pages already use).
//! 4. Waited on: the worker writes the response into `api_calls` and this
//!    handler polls for it, returning the result to the caller.
//!
//! The worker handles the request by reading the `api_calls` row, doing its
//! work, and updating the row with `status`, `response_status`, `response_body`
//! and `response_headers`. The page's CLAUDE.md contract tells it how.
//!
//! Log signal: `verdict=page_api_call` with method, path, page, status and
//! duration; `page_api_route_not_found` for a request that matched no route;
//! `page_api_timeout` when the worker did not respond in time.

use super::pages;
use super::AppState;
use axum::extract::{Path as UrlPath, Query};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures::Stream;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

static STATE: OnceLock<AppState> = OnceLock::new();

pub fn install_state(state: AppState) {
    _ = STATE.set(state);
}

/// `<link id> <where the app is served>`: `/pub/<id>/` or `https://<its domain>/`,
/// and empty inside amux. Set by the callers of [`handle_api_request`], over
/// anything a client sent.
const BASE_HEADER: &str = "x-amux-page-base";

pub(crate) fn at_base(mut headers: HeaderMap, id: &str, base: &str) -> HeaderMap {
    headers.insert(BASE_HEADER, header::HeaderValue::from_str(format!("{id} {base}").trim()).unwrap_or(header::HeaderValue::from_static("")));
    headers
}

/// Get the installed AppState, for use from handlers outside the auth layer.
pub(crate) fn app_state() -> Option<&'static AppState> {
    STATE.get()
}

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(200);

// ── Page DB schema additions ──

const API_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS api_calls (
    id INTEGER PRIMARY KEY,
    method TEXT NOT NULL,
    path TEXT NOT NULL,
    query TEXT,
    headers TEXT,
    body TEXT,
    caller TEXT,
    status TEXT NOT NULL DEFAULT 'pending',
    response_status INTEGER,
    response_headers TEXT,
    response_body TEXT,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    responded_at TEXT
);
CREATE TABLE IF NOT EXISTS api_keys (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL DEFAULT '',
    key_hash TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    revoked_at TEXT,
    last_used_at TEXT,
    routes TEXT,
    expires_at TEXT,
    params TEXT
);
";

const AUTH_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS users (
    id TEXT PRIMARY KEY,
    email TEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    role TEXT NOT NULL DEFAULT 'user',
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id),
    expires_at TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE TABLE IF NOT EXISTS response_chunks (
    id INTEGER PRIMARY KEY,
    call_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    data TEXT NOT NULL,
    chunk_type TEXT NOT NULL DEFAULT 'data',
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE INDEX IF NOT EXISTS idx_response_chunks_call ON response_chunks(call_id, seq);
CREATE INDEX IF NOT EXISTS idx_users_email ON users(email);
";

/// Ensure the API tables exist in the page's database.
fn ensure_api_tables(dir: &Path) -> rusqlite::Result<()> {
    let conn = open_page_db(dir)?;
    conn.execute_batch(API_SCHEMA)?;
    conn.execute_batch(AUTH_SCHEMA)?;
    super::page_admin::ensure_user_columns(&conn)?;
    Ok(())
}

/// The key table, with what a key is good for (`routes`, null: every route of the page) and until when
/// (`expires_at`, null: no end), and the one record it is held to (`params`), on pages made before keys had them.
pub(super) fn ensure_key_table(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(API_SCHEMA)?;
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_info('api_keys')")?;
    let have = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for col in ["routes", "expires_at", "params"] {
        if !have.iter().any(|h| h == col) {
            if let Err(e) = conn.execute_batch(&format!("ALTER TABLE api_keys ADD COLUMN {col} TEXT")) {
                // Another request added it first.
                if !e.to_string().contains("duplicate column") {
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}

fn open_page_db(dir: &Path) -> rusqlite::Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open(dir.join("page.db"))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    crate::db::enter_wal(&conn, Duration::from_secs(5))?;
    conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_ATTACHED, 0)?;
    Ok(conn)
}

// ── Route definitions ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteSpec {
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub description: String,
    /// Public routes require an API key by default. Set to false only for
    /// routes that are intentionally open (health checks, public reads).
    #[serde(default = "default_true")]
    pub auth_required: bool,
    #[serde(default)]
    pub rate_limit_rpm: Option<u32>,
    /// Handler type: "worker" (default) sends to AI worker, "sql" executes a
    /// template query directly, "auth" uses built-in user management, "proxy"
    /// answers from the service in `upstream` (page_gateway.rs).
    #[serde(default = "default_handler")]
    pub handler: String,
    /// SQL template for handler="sql". Named params :user_id (from JWT),
    /// :param (from path/body/query) are bound safely.
    #[serde(default)]
    pub sql_template: Option<String>,
    /// Require a valid user JWT (from /auth/login). Different from
    /// auth_required, which gates page-level API key access.
    #[serde(default)]
    pub user_auth: bool,
    /// The largest body this route takes, over the page's own `max_body_bytes`.
    /// An upload route takes 15 MB unless it says otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_body_bytes: Option<usize>,
    /// This route's own answer to the page's `typed_params`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed_params: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<super::page_gateway::Upstream>,
    /// Gateway policies of this route (page_gateway.rs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<super::page_gateway::Plugin>,
}

impl RouteSpec {
    fn max_body(&self, page: usize) -> usize {
        let own = self.max_body_bytes.or((self.handler == "upload").then_some(15 * 1024 * 1024));
        own.map_or(page, |n| n.min(super::page_files::MAX_FILE))
    }
}
fn default_true() -> bool { true }
fn default_handler() -> String { "worker".into() }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutesConfig {
    #[serde(default)]
    pub routes: Vec<RouteSpec>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Maximum request body size in bytes (default 1 MB).
    #[serde(default = "default_max_body")]
    pub max_body_bytes: usize,
    /// Global rate limit in requests per minute per API key (0 = no limit).
    #[serde(default)]
    pub rate_limit_rpm: Option<u32>,
    /// Allowed CORS origins. Empty = same-origin only. `["*"]` = any origin.
    #[serde(default)]
    pub cors_origins: Vec<String>,
    /// SQL routes bind JSON numbers as numbers and a missing value as NULL. Off,
    /// every value is text and a missing one is `''`, which older apps test for.
    #[serde(default)]
    pub typed_params: bool,
    /// Gateway policies of every route (page_gateway.rs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<super::page_gateway::Plugin>,
}

impl RoutesConfig {
    /// The most any route of this page takes: what may be read before the route is known.
    pub(crate) fn largest_body(&self) -> usize {
        self.routes.iter().map(|r| r.max_body(self.max_body_bytes)).max().unwrap_or(self.max_body_bytes)
    }
}
fn default_max_body() -> usize { 1_048_576 }

fn load_routes(dir: &Path) -> Option<RoutesConfig> {
    let text = std::fs::read_to_string(dir.join("routes.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// Load routes for a page directory (public, for use from public_links).
pub(crate) fn load_routes_pub(dir: &Path) -> Option<RoutesConfig> {
    load_routes(dir)
}

/// Match an incoming method+path against the declared routes. `:param`
/// segments match any single path segment, and a last `*` matches the rest.
fn match_route<'a>(routes: &'a [RouteSpec], method: &str, path: &str) -> Option<&'a RouteSpec> {
    let path_segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    for r in routes {
        if r.method != "*" && !r.method.eq_ignore_ascii_case(method) {
            continue;
        }
        let route_segs: Vec<&str> = r.path.trim_matches('/').split('/').collect();
        let rest = route_segs.last() == Some(&"*");
        if if rest { path_segs.len() + 1 < route_segs.len() } else { route_segs.len() != path_segs.len() } {
            continue;
        }
        let matched = route_segs
            .iter()
            .zip(path_segs.iter())
            .all(|(r, p)| r.starts_with(':') || (rest && *r == "*") || *r == *p);
        if matched {
            return Some(r);
        }
    }
    None
}

/// `GET items/7` as the declared route it matched, `GET /items/:id`.
pub(super) fn declared(routes: &[RouteSpec], method: &str, path: &str) -> Option<String> {
    match_route(routes, method, path).map(|r| format!("{method} /{}", r.path.trim_matches('/')))
}

// ── API key management ──

pub(super) fn hash_key(key: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// How long a key works when nobody says.
const KEY_DAYS: i64 = 90;

/// `METHOD /path`, as a declared route spells it: what a key can be limited to.
fn route_name(r: &RouteSpec) -> String {
    format!("{} /{}", r.method.to_ascii_uppercase(), r.path.trim_matches('/'))
}

/// The limits a new key asks for: `routes` (each one a route this page declares) and
/// `expires_in_days` (1 to 365; 0 is a deliberate "never"; absent is [`KEY_DAYS`]).
fn key_limits(body: &Value, cfg: Option<&RoutesConfig>) -> Result<(Option<Vec<String>>, i64), String> {
    let routes = match body.get("routes") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let declared: Vec<String> = cfg.map(|c| c.routes.iter().map(route_name).collect()).unwrap_or_default();
            let mut out = Vec::new();
            for raw in v.as_array().ok_or("routes is a list, such as [\"POST /orders\"]")? {
                let raw = raw.as_str().ok_or("each route is text, such as \"POST /orders\"")?;
                let (m, path) = raw.trim().split_once(' ').ok_or_else(|| format!("{raw:?}: write it as \"POST /orders\""))?;
                let want = format!("{} /{}", m.to_ascii_uppercase(), path.trim().trim_matches('/'));
                if !declared.contains(&want) {
                    return Err(format!("{want:?} is not a route of this page; it has: {}", declared.join(", ")));
                }
                if !out.contains(&want) {
                    out.push(want);
                }
            }
            if out.is_empty() {
                return Err("routes is empty: a key good for nothing. Leave it out for every route".into());
            }
            Some(out)
        }
    };
    let days = match body.get("expires_in_days") {
        None | Some(Value::Null) => KEY_DAYS,
        Some(v) => v.as_i64().filter(|d| (0..=365).contains(d)).ok_or("expires_in_days is a whole number from 1 to 365, or 0 for never")?,
    };
    Ok((routes, days))
}

/// Whether this key was limited to other routes. A key that cannot be read back is.
fn key_refuses(dir: &Path, key_id: &str, route: &RouteSpec) -> bool {
    let read = open_page_db(dir).and_then(|c| {
        ensure_key_table(&c)?;
        c.query_row("SELECT routes FROM api_keys WHERE id = ?1", [key_id], |r| r.get::<_, Option<String>>(0))
    });
    match read {
        Ok(None) => false,
        Ok(Some(list)) => !serde_json::from_str::<Vec<String>>(&list).is_ok_and(|l| l.contains(&route_name(route))),
        Err(e) => {
            tracing::warn!(target: "amux::page_api", key_id, error = %e, measured = false, n_considered = 0,
                verdict = "page_api_key_limits_unread", "an API key's limits could not be read; refused");
            true
        }
    }
}

fn mint_api_key() -> Option<(String, String)> {
    let mut b = [0u8; 24];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b))
        .ok()?;
    let key = format!("pgk_{}", hex::encode(b));
    let h = hash_key(&key);
    Some((key, h))
}

// ── User auth (JWT + password hashing) ──

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JwtClaims {
    sub: String,
    email: String,
    page: String,
    role: String,
    exp: usize,
    /// The user's `token_version` when it was issued: signing a user out raises it.
    #[serde(default)]
    ver: i64,
    /// Signed in with amux: the member session it came from. The token ends with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    amux_session: Option<String>,
    /// Signed in with amux: the person (people.rs), the same in every app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    person: Option<String>,
    /// The same person in every workspace, when single sign-on said who they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    global_person: Option<String>,
}

fn jwt_secret(dir: &Path) -> anyhow::Result<String> {
    let conn = open_page_db(dir)?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS _amux_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")?;
    let existing: Option<String> = conn
        .query_row(
            "SELECT value FROM _amux_meta WHERE key = 'jwt_secret'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(s) = existing {
        return Ok(s);
    }
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b))?;
    let secret = hex::encode(b);
    conn.execute(
        "INSERT OR REPLACE INTO _amux_meta (key, value) VALUES ('jwt_secret', ?1)",
        [&secret],
    )?;
    Ok(secret)
}

fn hash_password(password: &str) -> anyhow::Result<String> {
    use sha2::Sha256;
    let mut salt = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut salt))?;
    let salt_hex = hex::encode(salt);
    let mut dk = [0u8; 32];
    pbkdf2::pbkdf2::<hmac::Hmac<Sha256>>(password.as_bytes(), &salt, 100_000, &mut dk)
        .map_err(|e| anyhow::anyhow!("pbkdf2: {e}"))?;
    Ok(format!("pbkdf2${}${}", salt_hex, hex::encode(dk)))
}

fn verify_password(password: &str, stored: &str) -> bool {
    use sha2::Sha256;
    let parts: Vec<&str> = stored.splitn(3, '$').collect();
    if parts.len() != 3 || parts[0] != "pbkdf2" {
        return false;
    }
    let salt = match hex::decode(parts[1]) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let expected = match hex::decode(parts[2]) {
        Ok(e) => e,
        Err(_) => return false,
    };
    let mut dk = [0u8; 32];
    if pbkdf2::pbkdf2::<hmac::Hmac<Sha256>>(password.as_bytes(), &salt, 100_000, &mut dk).is_err() {
        return false;
    }
    dk[..] == expected[..]
}

fn sign_jwt(secret: &str, claims: &JwtClaims) -> Result<String, String> {
    let key = jsonwebtoken::EncodingKey::from_secret(secret.as_bytes());
    let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    jsonwebtoken::encode(&header, claims, &key).map_err(|e| e.to_string())
}

fn verify_jwt(secret: &str, token: &str) -> Result<JwtClaims, String> {
    let key = jsonwebtoken::DecodingKey::from_secret(secret.as_bytes());
    let mut v = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256);
    v.validate_exp = true;
    v.required_spec_claims.clear();
    jsonwebtoken::decode::<JwtClaims>(token, &key, &v)
        .map(|d| d.claims)
        .map_err(|e| e.to_string())
}

fn extract_user_jwt(dir: &Path, headers: &HeaderMap, page_name: &str) -> Option<JwtClaims> {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())?;
    let token = auth.strip_prefix("Bearer ")?;
    if token.starts_with("pgk_") {
        return None;
    }
    let secret = jwt_secret(dir).ok()?;
    let claims = verify_jwt(&secret, token).ok()?;
    if claims.page != page_name {
        return None;
    }
    // The role is read from the row, so a change reaches tokens already issued.
    let role = super::page_admin::live_role(dir, &claims.sub, claims.ver)?;
    Some(JwtClaims { role, ..claims })
}

fn handle_auth_request(
    dir: &Path,
    page_name: &str,
    api_path: &str,
    body: &str,
    headers: &HeaderMap,
) -> Response {
    let body_val: Value = serde_json::from_str(body).unwrap_or(Value::Null);

    match api_path.trim_matches('/') {
        "auth/signup" => {
            let email = body_val.get("email").and_then(Value::as_str).unwrap_or("");
            let password = body_val.get("password").and_then(Value::as_str).unwrap_or("");
            let name = body_val
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("");

            if email.is_empty() || password.is_empty() {
                return problem(StatusCode::BAD_REQUEST, "Bad Request", "email and password required");
            }
            if !email.contains('@') || email.len() > 255 {
                return problem(StatusCode::BAD_REQUEST, "Bad Request", "invalid email format");
            }
            if password.len() < 8 {
                return problem(StatusCode::BAD_REQUEST, "Bad Request", "password must be at least 8 characters");
            }

            let pw_hash = match hash_password(password) {
                Ok(h) => h,
                Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, format!("hash: {e}")),
            };
            let user_id = ulid::Ulid::new().to_string().to_lowercase();
            let conn = match open_page_db(dir) {
                Ok(c) => c,
                Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
            };
            if let Err(e) = conn.execute_batch(AUTH_SCHEMA) { tracing::warn!("auth schema: {e}"); }

            match conn.execute(
                "INSERT INTO users (id, email, password_hash, name) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![user_id, email, pw_hash, name],
            ) {
                Ok(_) => {}
                Err(e) if e.to_string().contains("UNIQUE") => {
                    return problem(StatusCode::CONFLICT, "Conflict", "email already registered");
                }
                Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
            }

            let secret = match jwt_secret(dir) {
                Ok(s) => s,
                Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, format!("jwt secret: {e}")),
            };
            let exp = (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                + 86400 * 7) as usize;
            let claims = JwtClaims {
                sub: user_id.clone(),
                email: email.to_string(),
                page: page_name.to_string(),
                role: "user".into(),
                exp,
                ver: 0,
                amux_session: None,
                person: None,
                global_person: None,
            };
            match sign_jwt(&secret, &claims) {
                Ok(token) => Json(json!({
                    "token": token,
                    "user": { "id": user_id, "email": email, "name": name, "role": "user" },
                    "expires_in": 86400 * 7,
                }))
                .into_response(),
                Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("jwt: {e}")),
            }
        }
        "auth/login" => {
            let email = body_val.get("email").and_then(Value::as_str).unwrap_or("");
            let password = body_val.get("password").and_then(Value::as_str).unwrap_or("");
            if email.is_empty() || password.is_empty() {
                return problem(StatusCode::BAD_REQUEST, "Bad Request", "email and password required");
            }
            let conn = match open_page_db(dir) {
                Ok(c) => c,
                Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
            };
            if let Err(e) = conn.execute_batch(AUTH_SCHEMA) { tracing::warn!("auth schema: {e}"); }

            type UserRow = (String, String, String, String, i64, bool);
            let row: Option<UserRow> = conn
                .query_row(
                    "SELECT id, password_hash, name, role, token_version, blocked_at IS NOT NULL FROM users WHERE email = ?1",
                    [email],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()
                .ok()
                .flatten();

            match row {
                Some((_, pw_hash, _, _, _, true)) if verify_password(password, &pw_hash) => {
                    problem(StatusCode::FORBIDDEN, "Forbidden", "this account is blocked")
                }
                Some((user_id, pw_hash, name, role, ver, _)) if verify_password(password, &pw_hash) => {
                    if let Err(e) = conn.execute(
                        "UPDATE users SET last_sign_in_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?1",
                        [&user_id],
                    ) { tracing::warn!("last_sign_in_at: {e}"); }
                    let secret = match jwt_secret(dir) {
                        Ok(s) => s,
                        Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, format!("jwt secret: {e}")),
                    };
                    let exp = (std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs()
                        + 86400 * 7) as usize;
                    let claims = JwtClaims {
                        sub: user_id.clone(),
                        email: email.to_string(),
                        page: page_name.to_string(),
                        role: role.clone(),
                        exp,
                        ver,
                        amux_session: None,
                        person: None,
                        global_person: None,
                    };
                    match sign_jwt(&secret, &claims) {
                        Ok(token) => Json(json!({
                            "token": token,
                            "user": { "id": user_id, "email": email, "name": name, "role": role },
                            "expires_in": 86400 * 7,
                        }))
                        .into_response(),
                        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("jwt: {e}")),
                    }
                }
                _ => problem(StatusCode::UNAUTHORIZED, "Unauthorized", "invalid email or password"),
            }
        }
        "auth/me" => {
            match extract_user_jwt(dir, headers, page_name) {
                Some(claims) => {
                    let conn = match open_page_db(dir) {
                        Ok(c) => c,
                        Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
                    };
                    if let Err(e) = conn.execute_batch(AUTH_SCHEMA) { tracing::warn!("auth schema: {e}"); }
                    let row: Option<(String, String, String)> = conn
                        .query_row(
                            "SELECT name, role, created_at FROM users WHERE id = ?1",
                            [&claims.sub],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()
                        .ok()
                        .flatten();
                    match row {
                        Some((name, role, created_at)) => Json(json!({
                            "user": {
                                "id": claims.sub,
                                "person_id": claims.person,
                                "global_person_id": claims.global_person,
                                "email": claims.email,
                                "name": name,
                                "role": role,
                                "created_at": created_at,
                            }
                        }))
                        .into_response(),
                        None => problem(StatusCode::NOT_FOUND, "Not Found", "user not found"),
                    }
                }
                None => problem(StatusCode::UNAUTHORIZED, "Unauthorized", "valid JWT required"),
            }
        }
        _ => problem(StatusCode::NOT_FOUND, "Not Found", format!("unknown auth endpoint: {api_path}")),
    }
}

/// `GET auth/amux`: sign in to a public app with this server's own account.
/// Only amux's own address knows who is signed in to amux: a cloud server's
/// proxy strips every cookie from `/pub/`, and an app's domain never has one.
/// So the app hands over to `/app-signin/<id>` there ([`app_sign_in`]).
fn to_app_sign_in(query: &str, headers: &HeaderMap) -> Response {
    let Some((id, base)) = headers.get(BASE_HEADER).and_then(|v| v.to_str().ok()).and_then(|v| v.split_once(' ')) else {
        return problem(StatusCode::BAD_REQUEST, "Bad Request", "sign in with amux works at the app's public address");
    };
    let (amux, host) = match base.strip_prefix("https://") {
        None => (String::new(), String::new()),
        Some(h) => match super::static_files::public_links::public_url(&crate::config::amux_home()) {
            Some(u) => (u, format!("&host={}", h.trim_end_matches('/'))),
            None => return problem(StatusCode::SERVICE_UNAVAILABLE, "Service Unavailable", "this amux does not know its own address yet; set AMUX_PUBLIC_URL"),
        },
    };
    see_other(&format!("{amux}/app-signin/{id}?state={}{host}", sign_in_state(query)))
}

/// The page's own value, handed back so it can tell a sign-in it started from a link someone sent.
fn sign_in_state(query: &str) -> String {
    super::fs::parse_qs(query).into_iter().find(|(k, _)| k == "state")
        .map(|(_, s)| s.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).take(128).collect()).unwrap_or_default()
}

/// `GET /app-signin/<id>` at amux's own address. `host` must be one of the
/// app's own domains; the way back is built from the link, never from the request.
pub(crate) async fn app_sign_in(
    axum::extract::State(state): axum::extract::State<AppState>, axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap, uri: axum::http::Uri,
) -> Response {
    use super::static_files::public_links;
    let query = uri.query().unwrap_or("");
    let link = public_links::load(&crate::config::amux_home()).into_iter().find(|l| l.id == id && l.kind == "page" && l.is_live());
    let dir = link.as_ref().map(|l| super::pages::root().join(&l.path));
    let on = |d: &Path| load_routes_pub(d).is_some_and(|c| c.routes.iter().any(|r| r.handler == "auth" && r.path.trim_matches('/') == "auth/amux"));
    let (Some(link), Some(dir)) = (link, dir.filter(|d| on(d))) else { return public_links::not_found() };
    let host = super::fs::parse_qs(query).into_iter().find(|(k, _)| k == "host").map(|(_, h)| h).unwrap_or_default();
    let base = match link.domains.iter().find(|d| d.host == host) {
        Some(d) => format!("https://{}/", d.host),
        None if host.is_empty() => format!("/pub/{}/", link.id),
        None => return public_links::not_found(),
    };
    let here = format!("/app-signin/{}?state={}{}", link.id, sign_in_state(query), if host.is_empty() { String::new() } else { format!("&host={host}") });
    // Asked for a signed-in person only: a stranger cannot use this to call the domain service.
    if !host.is_empty() && matches!(super::org::signed_in_member(&state, &headers, &here).await, Ok(Some(_)))
        && !super::static_files::domains::proven(&crate::config::amux_home(), &link, &host).await {
        tracing::warn!(target: "amux::page_api", page = %link.path, host, measured = true, n_considered = 1, verdict = "app_sign_in_domain_unproven",
            "a sign-in was not sent to a domain that is not live yet");
        return problem(StatusCode::CONFLICT, "Conflict", "this domain is not live yet, so nobody can sign in through it; the app's owner sees what is missing under Domains");
    }
    sign_in_with_amux(&state, &dir, &link.path, query, &headers, &base, &here).await
}

/// The sign-in itself, at amux's own address (`here`).
///
/// A signed-in member is asked once whether this app may have their address,
/// then returns to it with `#amux_token=<token>&state=<state>`, the same token
/// `/auth/login` answers. Anyone else goes through single sign-on first. The
/// redirect only ever goes to the app itself. `state` is the page's own value,
/// handed back so it can tell a sign-in it started from a link someone sent.
async fn sign_in_with_amux(state: &AppState, dir: &Path, page_name: &str, query: &str, headers: &HeaderMap, base: &str, here: &str) -> Response {
    let q: HashMap<String, String> = super::fs::parse_qs(query).into_iter().collect();
    let st = sign_in_state(query);
    let super::org::SignedIn { email, session, person, global_person } = match super::org::signed_in_member(state, headers, here).await {
        Ok(Some(m)) => m,
        Ok(None) => return see_other(&format!("/sso/login?next={}", crate::integrations::email::urlencode(here))),
        Err(owed) => return *owed,
    };
    let (d, page, e2, s2) = (dir.to_path_buf(), page_name.to_string(), email.clone(), session.clone());
    // Only a page that saw this answer knows `go`, so a link from elsewhere cannot skip the question.
    let go = match tokio::task::spawn_blocking(move || jwt_secret(&d).map(|s| hash_key(&format!("{s}|go|{s2}|{e2}")))).await {
        Ok(Ok(g)) => g,
        _ => return bad(StatusCode::INTERNAL_SERVER_ERROR, "sign-in: the app's key could not be read"),
    };
    if q.get("go") != Some(&go) {
        let esc = |t: &str| t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
        let html = format!(
            "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>Sign in with amux</title>\
             <style>:root{{color-scheme:light dark}}body{{font:16px/1.5 system-ui;max-width:400px;margin:15vh auto;padding:0 20px;display:grid;gap:16px}}\
             a{{display:block;box-sizing:border-box;padding:10px;min-height:44px;border:1px solid;border-radius:8px;text-align:center;color:inherit;text-decoration:none;overflow-wrap:anywhere}}</style>\
             <h1 style=\"font-size:22px;margin:0\">Sign in to {app}?</h1><div>It will see your email address, {who}.</div>\
             <a href=\"{here}&amp;go={go}\">Continue as {who}</a><a href=\"{base}\">Cancel</a>",
            app = esc(page_name), who = esc(&email), here = esc(here), base = esc(base));
        return (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8"),
            // no-transform: Cloudflare otherwise shows every address as "[email protected]".
            (header::CACHE_CONTROL, "no-store, no-transform"), (header::REFERRER_POLICY, "no-referrer"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'")], html).into_response();
    }
    let (d, log_email) = (dir.to_path_buf(), email.clone());
    let token = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<String>> {
        ensure_api_tables(&d)?;
        let conn = open_page_db(&d)?;
        let Some((sub, role, ver)) = amux_user(&conn, &person, &email)? else { return Ok(None) };
        let exp = usize::try_from(chrono::Utc::now().timestamp())? + 86400 * 7;
        sign_jwt(&jwt_secret(&d)?, &JwtClaims { sub, email, page, role, exp, ver, amux_session: Some(session), person: Some(person), global_person }).map(Some).map_err(|e| anyhow::anyhow!(e))
    })
    .await;
    match token {
        Ok(Ok(Some(t))) => {
            tracing::info!(target: "amux::page_api", page = %page_name, member = %log_email, measured = true, n_considered = 1,
                verdict = "page_amux_sign_in", "a member signed in to an app with their amux account");
            see_other(&format!("{base}#amux_token={t}&state={st}"))
        }
        Ok(Ok(None)) => problem(StatusCode::FORBIDDEN, "Forbidden", "this account is blocked"),
        Ok(Err(e)) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("sign-in: {e}")),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

fn see_other(to: &str) -> Response {
    (StatusCode::SEE_OTHER, [(header::LOCATION, to.to_string()), (header::CACHE_CONTROL, "no-store".to_string())]).into_response()
}

/// Not a hash, so no password matches it.
const NO_PASSWORD: &str = "amux";

/// The app's user for a person (people.rs) with this verified email: (id, role,
/// token version), or `None` when blocked. A new one takes the person's own id,
/// so the same person has the same id in every app. A row from before keeps its
/// id, which the app's data already names. Sign-up never checked who owns an
/// address, so a row someone else made with this one loses its password and its
/// sessions here. A row of ANOTHER person with this address is left to them,
/// under a name that frees the address.
fn amux_user(conn: &rusqlite::Connection, person: &str, email: &str) -> rusqlite::Result<Option<(String, String, i64)>> {
    let tx = conn.unchecked_transaction()?;
    let mine: Option<String> = tx.query_row("SELECT id FROM users WHERE person_id = ?1", [person], |r| r.get(0)).optional()?;
    let id = match mine {
        Some(id) => id,
        None => {
            let same_address: Option<String> = tx.query_row(
                "SELECT id FROM users WHERE lower(email) = lower(?1) AND person_id IS NULL ORDER BY created_at LIMIT 1", [email], |r| r.get(0)).optional()?;
            same_address.unwrap_or_else(|| person.to_string())
        }
    };
    tx.execute("UPDATE users SET email = 'former-' || id || ':' || email WHERE lower(email) = lower(?1) AND id <> ?2", [email, &id])?;
    tx.execute("INSERT OR IGNORE INTO users (id, email, password_hash, person_id) VALUES (?1, ?2, ?3, ?4)", rusqlite::params![id, email, NO_PASSWORD, person])?;
    tx.execute(
        "UPDATE users SET token_version = token_version + (password_hash <> ?2), password_hash = ?2, person_id = ?3, email = ?4,
            last_sign_in_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE id = ?1 AND blocked_at IS NULL",
        rusqlite::params![id, NO_PASSWORD, person, email],
    )?;
    let user = tx.query_row("SELECT id, role, token_version FROM users WHERE id = ?1 AND blocked_at IS NULL", [&id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    tx.commit()?;
    Ok(user)
}

// ── SQL direct handler ──

/// Params a request may never set: they come from the user's JWT or not at all.
pub(super) const IDENTITY_PARAMS: [&str; 5] = ["user_id", "user_email", "user_role", "person_id", "global_person_id"];

/// The named params a SQL route binds, lowest precedence first: query string,
/// then body, then path params, then the JWT claims. The identity params
/// (`IDENTITY_PARAMS`) are dropped from the query and body, so a caller cannot
/// act as another user or role; the second value names any that were tried.
fn sql_params(
    body_val: &Value,
    query_string: &str,
    path_params: &HashMap<String, String>,
    user_claims: Option<&JwtClaims>,
    pins: &super::page_files::Pins,
    typed: bool,
) -> (HashMap<String, Value>, Vec<String>) {
    let mut params: HashMap<String, Value> = HashMap::new();
    let mut refused: Vec<String> = Vec::new();
    let mut take = |params: &mut HashMap<String, Value>, k: &str, v: Value| {
        if IDENTITY_PARAMS.contains(&k) {
            if !refused.iter().any(|r| r == k) { refused.push(k.to_string()); }
        } else {
            params.insert(k.to_string(), v);
        }
    };
    let from_url = |v: String| if typed { url_value(v) } else { Value::String(v) };
    // Decoded before the identity check, so `user%5Fid` is refused like `user_id`.
    for (k, v) in super::fs::parse_qs(query_string) {
        take(&mut params, &k, from_url(v));
    }
    if let Value::Object(map) = body_val {
        for (k, v) in map {
            let val = match v {
                Value::Null if !typed => continue,
                v if typed => v.clone(),
                v => Value::String(super::page_files::text(v)),
            };
            take(&mut params, k, val);
        }
    }
    for (k, v) in path_params {
        params.insert(k.clone(), from_url(v.clone()));
    }
    for (k, v) in pins {
        params.insert(k.clone(), if typed { v.clone() } else { Value::String(super::page_files::text(v)) });
    }
    if let Some(claims) = user_claims {
        params.insert("user_id".into(), json!(claims.sub));
        params.insert("user_email".into(), json!(claims.email));
        params.insert("user_role".into(), json!(claims.role));
        // Empty for an account made in this app: it proves no address, so it is nobody elsewhere.
        params.insert("person_id".into(), json!(claims.person.clone().unwrap_or_default()));
        params.insert("global_person_id".into(), json!(claims.global_person.clone().unwrap_or_default()));
    }
    (params, refused)
}

/// A URL carries only text. One that is exactly how a whole number is written
/// is that number; `007`, `+1` and `1e3` stay text.
fn url_value(v: String) -> Value {
    match v.parse::<i64>() {
        Ok(n) if n.to_string() == v => json!(n),
        _ => Value::String(v),
    }
}

/// Runs a route's one statement with its named params. A statement with columns
/// (SELECT, WITH, RETURNING) answers its rows, any other what it changed.
fn run_template(conn: &rusqlite::Connection, template: &str, params: &HashMap<String, Value>, typed: bool) -> rusqlite::Result<Value> {
    let mut stmt = conn.prepare(template)?;
    for i in 1..=stmt.parameter_count() {
        let given = stmt.parameter_name(i).and_then(|n| params.get(&n[1..])).cloned();
        let missing = if typed { Value::Null } else { json!("") };
        stmt.raw_bind_parameter(i, pages::to_sql(&given.unwrap_or(missing)))?;
    }
    if stmt.column_count() == 0 {
        let changes = stmt.raw_execute()?;
        return Ok(json!({ "changes": changes, "last_insert_id": conn.last_insert_rowid() }));
    }
    let cols: Vec<String> = stmt.column_names().map(String::from).collect();
    // A read gives JSON columns back as JSON; what a write returns is as stored.
    let parse = stmt.readonly();
    let mut data = Vec::new();
    let mut rows = stmt.raw_query();
    while let Some(row) = rows.next()? {
        let mut obj = serde_json::Map::new();
        for (i, name) in cols.iter().enumerate() {
            let val = match row.get_ref(i)? {
                rusqlite::types::ValueRef::Null => Value::Null,
                rusqlite::types::ValueRef::Integer(n) => json!(n),
                rusqlite::types::ValueRef::Real(f) => json!(f),
                rusqlite::types::ValueRef::Text(t) => {
                    let s = String::from_utf8_lossy(t);
                    serde_json::from_str::<Value>(&s).ok().filter(|v| parse && (v.is_object() || v.is_array())).unwrap_or_else(|| json!(s))
                }
                rusqlite::types::ValueRef::Blob(b) => json!(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b)),
            };
            obj.insert(name.clone(), val);
        }
        data.push(Value::Object(obj));
    }
    let n = data.len();
    Ok(json!({ "data": data, "count": n }))
}

/// What a SQL, upload or file route is answered from.
struct Call<'a> {
    route: &'a RouteSpec,
    query: &'a str,
    path_params: &'a HashMap<String, String>,
    user: Option<&'a JwtClaims>,
    pins: &'a super::page_files::Pins,
    typed: bool,
}

impl Call<'_> {
    fn params(&self, body: &Value) -> HashMap<String, Value> {
        let (params, refused) = sql_params(body, self.query, self.path_params, self.user, self.pins, self.typed);
        if !refused.is_empty() {
            tracing::warn!(
                verdict = "page_sql_identity_param_refused",
                route = %self.route.path,
                keys = ?refused,
                "a request tried to set the signed-in user's identity; the JWT's values were bound"
            );
        }
        params
    }
}

fn handle_sql_request(dir: &Path, call: &Call, body: &str) -> Response {
    let template = match &call.route.sql_template {
        Some(t) if !t.is_empty() => t,
        _ => return problem(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error", "route has no sql_template"),
    };
    let params = call.params(&serde_json::from_str(body).unwrap_or(Value::Null));
    let conn = match open_page_db(dir) {
        Ok(c) => c,
        Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
    };
    if let Err(e) = conn.execute_batch(AUTH_SCHEMA) { tracing::warn!("auth schema: {e}"); }
    match run_template(&conn, template, &params, call.typed) {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad(StatusCode::BAD_REQUEST, format!("sql error: {e}")),
    }
}

/// Keep the request's bytes as a file, and the row that names it when the route has SQL.
fn handle_upload(dir: &Path, call: &Call, body: &[u8], by: &str) -> Response {
    let conn = match open_page_db(dir) {
        Ok(c) => c,
        Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
    };
    let f = match super::page_files::store(&conn, dir, body, call.pins, by) {
        Ok(Some(f)) => f,
        Ok(None) => return problem(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Unsupported Media Type", "send the bytes of a JPEG, PNG, WebP or HEIC photo, or a PDF"),
        Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, format!("file: {e}")),
    };
    let mut out = json!({ "id": f.id, "type": f.kind, "bytes": f.bytes });
    if let Some(sql) = call.route.sql_template.as_deref().filter(|t| !t.is_empty()) {
        let mut params = call.params(&Value::Null);
        params.insert("file_id".into(), json!(f.id));
        params.insert("file_type".into(), json!(f.kind));
        params.insert("file_bytes".into(), json!(f.bytes));
        match run_template(&conn, sql, &params, call.typed) {
            // Nothing written: the record it was for is not there.
            Ok(v) if v["changes"] == 0 || v["count"] == 0 => {
                super::page_files::discard(&conn, &f);
                return problem(StatusCode::NOT_FOUND, "Not Found", "there is no such record to add a file to");
            }
            Ok(v) => out["result"] = v,
            Err(e) => {
                super::page_files::discard(&conn, &f);
                return bad(StatusCode::BAD_REQUEST, format!("sql error: {e}"));
            }
        }
    }
    (StatusCode::CREATED, Json(out)).into_response()
}

fn handle_file(dir: &Path, call: &Call) -> Response {
    let id = call.path_params.get("id").map(String::as_str).unwrap_or("");
    match open_page_db(dir).map_err(anyhow::Error::from).and_then(|c| super::page_files::load(&c, dir, id, call.pins)) {
        Ok(Some((kind, bytes))) => (
            [(header::CONTENT_TYPE, kind), (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()), (header::CACHE_CONTROL, "private, no-store".into())],
            bytes,
        ).into_response(),
        Ok(None) => problem(StatusCode::NOT_FOUND, "Not Found", "no such file"),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("file: {e}")),
    }
}

/// The values a key is held to. One that cannot be read is an error, never "none".
fn key_pins(dir: &Path, key_id: &str) -> anyhow::Result<super::page_files::Pins> {
    if key_id.is_empty() {
        return Ok(Default::default());
    }
    let conn = open_page_db(dir)?;
    ensure_key_table(&conn)?;
    let raw: Option<String> = conn.query_row("SELECT params FROM api_keys WHERE id = ?1", [key_id], |r| r.get(0))?;
    Ok(match raw {
        Some(t) => serde_json::from_str(&t)?,
        None => Default::default(),
    })
}

fn extract_path_params(route_path: &str, actual_path: &str) -> HashMap<String, String> {
    let mut params = HashMap::new();
    let route_segs: Vec<&str> = route_path.trim_matches('/').split('/').collect();
    let actual_segs: Vec<&str> = actual_path.trim_matches('/').split('/').collect();
    for (r, a) in route_segs.iter().zip(actual_segs.iter()) {
        if let Some(name) = r.strip_prefix(':') {
            params.insert(name.to_string(), a.to_string());
        }
    }
    params
}

// ── SSE streaming for worker responses ──

fn stream_worker_response(
    dir: std::path::PathBuf,
    call_id: i64,
    timeout: Duration,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let (tx, rx) = tokio::sync::mpsc::channel::<Event>(64);
    tokio::spawn(async move {
        _ = tx.send(Event::default().event("connected").data(format!("{{\"call_id\":{call_id}}}"))).await;
        let start = Instant::now();
        let mut last_seq: i64 = -1;
        loop {
            if start.elapsed() > timeout {
                _ = tx.send(Event::default().event("timeout").data("{}")).await;
                break;
            }
            let d = dir.clone();
            let seq = last_seq;
            if let Ok(Ok((chunks, status))) = tokio::task::spawn_blocking(move || -> rusqlite::Result<_> {
                let conn = open_page_db(&d)?;
                let mut stmt = conn.prepare(
                    "SELECT seq, data, chunk_type FROM response_chunks WHERE call_id = ?1 AND seq > ?2 ORDER BY seq"
                )?;
                let chunks: Vec<(i64, String, String)> = stmt
                    .query_map(rusqlite::params![call_id, seq], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let status: Option<String> = conn
                    .query_row(
                        "SELECT status FROM api_calls WHERE id = ?1",
                        [call_id],
                        |r| r.get(0),
                    )
                    .ok();
                Ok((chunks, status))
            })
            .await
            {
                for (s, data, chunk_type) in &chunks {
                    last_seq = *s;
                    _ = tx.send(Event::default().event(chunk_type.as_str()).data(data.as_str())).await;
                }
                if status.as_deref() == Some("done") || status.as_deref() == Some("error") {
                    let d2 = dir.clone();
                    if let Ok(Ok(Some(resp))) = tokio::task::spawn_blocking(move || read_response(&d2, call_id)).await {
                        _ = tx.send(Event::default().event("complete").data(
                            json!({"status": resp.status, "body": resp.body}).to_string()
                        )).await;
                    }
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    });
    futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|ev| (Ok(ev), rx))
    })
}

// ── The request handler ──

struct ApiRequest {
    method: String,
    path: String,
    query: String,
    headers: Value,
    body: String,
    caller: String,
}

/// Insert an API call row and return its id.
fn insert_call(dir: &Path, req: &ApiRequest) -> rusqlite::Result<i64> {
    let conn = open_page_db(dir)?;
    if let Err(e) = conn.execute_batch(API_SCHEMA) { tracing::warn!("api schema: {e}"); }
    conn.execute(
        "INSERT INTO api_calls (method, path, query, headers, body, caller)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![req.method, req.path, req.query, req.headers.to_string(), req.body, req.caller],
    )?;
    Ok(conn.last_insert_rowid())
}

#[derive(Debug)]
struct ApiResponse {
    status: u16,
    headers: Value,
    body: String,
}

/// The worker's response to an API call, once it has one. `error` is an answer
/// too: read as none, the caller waited out the timeout and got a 504 in place
/// of the worker's own status and message.
fn read_response(dir: &Path, call_id: i64) -> rusqlite::Result<Option<ApiResponse>> {
    let conn = open_page_db(dir)?;
    conn.query_row(
        "SELECT response_status, response_headers, response_body, status FROM api_calls
         WHERE id = ?1 AND status IN ('done', 'error')",
        [call_id],
        |r| {
            let failed = r.get::<_, String>(3).is_ok_and(|s| s == "error");
            Ok(ApiResponse {
                status: r.get::<_, i64>(0).ok().and_then(|s| u16::try_from(s).ok()).unwrap_or(if failed { 500 } else { 200 }),
                headers: r
                    .get::<_, String>(1)
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or(Value::Null),
                body: r.get::<_, String>(2).unwrap_or_default(),
            })
        },
    )
    .optional()
}

fn delivery_text_for_api(name: &str, dir: &Path, call_id: i64, method: &str, path: &str) -> String {
    format!(
        "[page {name} API] call #{call_id}: {method} {path}\n\
        Read the full request: `sqlite3 -json {db} \"select * from api_calls where id={call_id}\"`\n\
        Process it, then update the row:\n\
        ```sql\n\
        UPDATE api_calls SET status='done', response_status=200,\n\
          response_body='{{\"your\":\"response\"}}',\n\
          response_headers='{{\"content-type\":\"application/json\"}}',\n\
          responded_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')\n\
        WHERE id={call_id};\n\
        ```\n\
        Set response_status to the HTTP status code. The caller is waiting (up to 30s).\n\
        The contract is in {dir}/CLAUDE.md.",
        db = dir.join("page.db").display(),
        dir = dir.display(),
    )
}

#[allow(clippy::too_many_arguments)]
fn log_central(
    store: &crate::db::SharedStore,
    page: &str,
    method: &str,
    path: &str,
    status: Option<u16>,
    caller: &str,
    api_key_id: &str,
    worker: &str,
    request_body: &str,
    response_body: &str,
    duration_ms: u64,
) {
    let store = store.clone();
    let page = page.to_string();
    let method = method.to_string();
    let path = path.to_string();
    let caller = caller.to_string();
    let api_key_id = api_key_id.to_string();
    let worker = worker.to_string();
    let req_body = request_body.chars().take(10000).collect::<String>();
    let resp_body = response_body.chars().take(10000).collect::<String>();
    tokio::spawn(async move {
        if let Err(e) = store
            .write_async(move |conn| {
                conn.execute(
                    "INSERT INTO page_api_calls (page, method, path, status, caller, api_key_id, worker, request_body, response_body, duration_ms, responded_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, strftime('%Y-%m-%dT%H:%M:%f','now'))",
                    rusqlite::params![page, method, path, status.map(|s| s as i64), caller, api_key_id, worker, req_body, resp_body, duration_ms as i64],
                )?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .await { tracing::warn!("page_api log_central: {e}"); }
    });
}

// ── Rate limiting ──

use std::collections::HashMap;
use std::sync::Mutex;

/// Calls a minute from one key, or from everyone without one, when the page sets no limit.
const PUBLIC_RPM: u32 = 600;
/// Sign-in and sign-up calls a minute.
const SIGN_INS_PER_ADDRESS: u32 = 10;
const SIGN_INS_PER_APP: u32 = 300;

struct RateBucket {
    count: u32,
    window_start: Instant,
}

static RATE_LIMITS: OnceLock<Mutex<HashMap<String, RateBucket>>> = OnceLock::new();

fn rate_limiter() -> &'static Mutex<HashMap<String, RateBucket>> {
    RATE_LIMITS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns true if the request should be allowed, false if rate-limited.
fn check_rate_limit(page: &str, key_id: &str, limit_rpm: u32) -> bool {
    if limit_rpm == 0 {
        return true;
    }
    let bucket_key = format!("{page}:{key_id}");
    let mut map = rate_limiter().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if map.len() > 10_000 {
        map.retain(|_, b| now.duration_since(b.window_start) < Duration::from_secs(60));
    }
    let bucket = map.entry(bucket_key).or_insert(RateBucket {
        count: 0,
        window_start: now,
    });
    if now.duration_since(bucket.window_start) >= Duration::from_secs(60) {
        bucket.count = 0;
        bucket.window_start = now;
    }
    if bucket.count >= limit_rpm {
        return false;
    }
    bucket.count += 1;
    true
}

// ── RFC 7807 Problem Details error responses ──

pub(super) fn problem(status: StatusCode, title: &str, detail: impl Into<String>) -> Response {
    let body = json!({
        "type": format!("https://amux.dev/problems/{}", title.to_lowercase().replace(' ', "-")),
        "title": title,
        "status": status.as_u16(),
        "detail": detail.into(),
    });
    (
        status,
        [(header::CONTENT_TYPE, "application/problem+json")],
        body.to_string(),
    )
        .into_response()
}

fn bad(status: StatusCode, msg: impl Into<String>) -> Response {
    let m = msg.into();
    problem(status, status.canonical_reason().unwrap_or("Error"), m)
}

/// Handle an API request to a page. Called from the pages view route and from
/// the public links serve path.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_api_request(
    state: &AppState,
    page_name: &str,
    page_dir: &Path,
    method: &Method,
    api_path: &str,
    query: &str,
    headers: &HeaderMap,
    body_bytes: &[u8],
    caller: &str,
    api_key_id: &str,
) -> Response {
    // Path sanitization: reject traversal attempts.
    if api_path.contains("..") || api_path.contains('\0') {
        return problem(StatusCode::BAD_REQUEST, "Bad Request", "invalid path");
    }

    let routes_cfg = match load_routes(page_dir) {
        Some(cfg) => cfg,
        None => {
            return problem(
                StatusCode::NOT_FOUND,
                "Not Found",
                "this page has no API routes defined (add routes.json)",
            );
        }
    };

    let route = match match_route(&routes_cfg.routes, method.as_str(), api_path) {
        Some(r) => r.clone(),
        None => {
            tracing::info!(
                target: "amux::page_api",
                page = %page_name, method = %method, path = %api_path,
                measured = true, n_considered = routes_cfg.routes.len(),
                verdict = "page_api_route_not_found",
                "API request matched no declared route"
            );
            return problem(StatusCode::NOT_FOUND, "Not Found", format!("no route for {method} {api_path}"));
        }
    };

    // Body size enforcement.
    let max_body = route.max_body(routes_cfg.max_body_bytes);
    if body_bytes.len() > max_body {
        return problem(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Payload Too Large",
            format!("request body is {} bytes; maximum is {max_body}", body_bytes.len()),
        );
    }

    // Auth enforcement: require a valid API key for public routes.
    // Internal callers (from the dashboard, behind bearer auth) always pass.
    let is_internal = caller != "anonymous" && !caller.starts_with("api_key:");
    if route.auth_required && api_key_id.is_empty() && !is_internal {
        tracing::info!(
            target: "amux::page_api",
            page = %page_name, method = %method, path = %api_path,
            measured = true, n_considered = 1,
            verdict = "page_api_auth_required",
            "API request rejected: missing or invalid API key"
        );
        return problem(
            StatusCode::UNAUTHORIZED,
            "Unauthorized",
            "this endpoint requires a valid API key (Authorization: Bearer pgk_...)",
        );
    }
    if route.auth_required && !is_internal && key_refuses(page_dir, api_key_id, &route) {
        tracing::info!(
            target: "amux::page_api",
            page = %page_name, method = %method, path = %api_path, key_id = %api_key_id,
            measured = true, n_considered = 1,
            verdict = "page_api_key_not_for_route",
            "API request rejected: the key is limited to other routes"
        );
        return problem(StatusCode::FORBIDDEN, "Forbidden", format!("this key is not for {}", route_name(&route)));
    }

    // A key held to one record reaches that record and no other.
    let path_params = extract_path_params(&route.path, api_path);
    let pins = match key_pins(page_dir, api_key_id) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(target: "amux::page_api", page = %page_name, key_id = %api_key_id, error = %e, measured = false, n_considered = 0,
                verdict = "page_api_key_limits_unread", "an API key's record could not be read; refused");
            return problem(StatusCode::FORBIDDEN, "Forbidden", "this key could not be checked");
        }
    };
    if !pins.is_empty() {
        let mut given: Vec<(String, String)> = path_params.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        given.extend(super::fs::parse_qs(query));
        if let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(body_bytes) {
            given.extend(m.iter().map(|(k, v)| (k.clone(), super::page_files::text(v))));
        }
        let wrong = super::page_files::contradicted(&pins, &given).map(|k| format!("this link is not for that {k}"))
            .or_else(|| super::page_files::cannot_hold(&route.handler, route.sql_template.as_deref(), &pins));
        if let Some(why) = wrong {
            tracing::info!(target: "amux::page_api", page = %page_name, path = %api_path, key_id = %api_key_id, measured = true, n_considered = pins.len(),
                verdict = "page_key_wrong_record", "a key held to one record was used for another");
            return problem(StatusCode::FORBIDDEN, "Forbidden", why);
        }
    }

    // Rate limiting. A public caller has a limit even when the page sets none; 0 is a deliberate "no limit".
    let rpm = route
        .rate_limit_rpm
        .or(routes_cfg.rate_limit_rpm)
        .unwrap_or(if is_internal { 0 } else { PUBLIC_RPM });
    let rate_key = if api_key_id.is_empty() { caller } else { api_key_id };
    if !check_rate_limit(page_name, rate_key, rpm) {
        tracing::info!(
            target: "amux::page_api",
            page = %page_name, method = %method, path = %api_path,
            rate_key, rpm,
            measured = true, n_considered = 1,
            verdict = "page_api_rate_limited",
            "API request rate-limited"
        );
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [
                (header::CONTENT_TYPE, "application/problem+json"),
                (header::RETRY_AFTER, "60"),
            ],
            json!({
                "type": "https://amux.dev/problems/rate-limited",
                "title": "Too Many Requests",
                "status": 429,
                "detail": format!("rate limit of {rpm} requests per minute exceeded"),
            })
            .to_string(),
        )
            .into_response();
    }

    let started = Instant::now();
    let body_str = match std::str::from_utf8(body_bytes) {
        Ok(t) => t.to_string(),
        Err(_) if matches!(route.handler.as_str(), "upload" | "proxy") => String::new(),
        // Read as text, a photo was stored as nothing and answered 200.
        Err(_) => return problem(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Unsupported Media Type", "this route takes text; send a file to a route with handler \"upload\""),
    };
    // Passwords can be guessed here and each guess costs a slow hash, so these
    // have limits of their own: per address, and for the app as a whole.
    if route.handler == "auth" && *method == Method::POST {
        let who = serde_json::from_str::<Value>(&body_str).ok()
            .and_then(|b| b.get("email").and_then(Value::as_str).map(|e| hash_key(&e.trim().to_lowercase()))).unwrap_or_default();
        if !check_rate_limit(page_name, &format!("sign-in:{who}"), SIGN_INS_PER_ADDRESS) || !check_rate_limit(page_name, "sign-in", SIGN_INS_PER_APP) {
            tracing::warn!(target: "amux::page_api", page = %page_name, path = %api_path, measured = true, n_considered = 1,
                verdict = "page_sign_in_limited", "too many sign-ins to an app in a minute");
            return (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "60")], Json(json!({"title": "Too Many Requests", "status": 429,
                "detail": "too many sign-in attempts; try again in a minute"}))).into_response();
        }
    }

    // User JWT auth: extract claims if present. Required for user_auth routes.
    let user_claims = extract_user_jwt(page_dir, headers, page_name);
    if let Some(id) = user_claims.as_ref().and_then(|c| c.amux_session.as_deref()) {
        if !super::org_sessions::is_live(state, id).await {
            return problem(StatusCode::UNAUTHORIZED, "Unauthorized", "the amux sign-in behind this token has ended");
        }
    }
    if route.user_auth && user_claims.is_none() {
        return problem(
            StatusCode::UNAUTHORIZED,
            "Unauthorized",
            "this endpoint requires a user token (login first, then use Authorization: Bearer <jwt>)",
        );
    }

    // ── Gateway policies, then the handler ──
    let who = super::page_gateway::Caller {
        page: page_name,
        key_id: api_key_id,
        identity: format!("{caller}|{api_key_id}|{}", user_claims.as_ref().map(|c| format!("{}|{}", c.sub, c.role)).unwrap_or_default()),
    };
    let mut inbound = headers.clone();
    if route.handler == "proxy" {
        super::page_gateway::drop_credentials(&mut inbound);
    }
    let plan = super::page_gateway::plan(&routes_cfg, &route, api_key_id);
    let pass = match super::page_gateway::admit(&plan, &route, &who, method, api_path, query, &inbound) {
        Ok(p) => p,
        Err(answer) => return *answer,
    };
    let call = Admitted { page_name, page_dir, method, api_path, query: &pass.query, headers: &pass.headers, body_bytes, caller, api_key_id, route: &route, cfg: &routes_cfg, path_params, pins, user_claims, started };
    let answer = if route.handler == "proxy" {
        let r = super::page_gateway::proxy(page_name, &route, method, api_path, &pass, body_bytes.to_vec().into(), api_key_id).await;
        log_central(&state.store, page_name, method.as_str(), api_path, Some(r.status().as_u16()), caller, api_key_id, "builtin:proxy", &body_str, "", started.elapsed().as_millis() as u64);
        r
    } else {
        dispatch(state, call, body_str).await
    };
    super::page_gateway::finish(page_name, answer, &pass).await
}

/// One admitted call, for its handler.
struct Admitted<'a> {
    page_name: &'a str,
    page_dir: &'a Path,
    method: &'a Method,
    api_path: &'a str,
    query: &'a str,
    headers: &'a HeaderMap,
    body_bytes: &'a [u8],
    caller: &'a str,
    api_key_id: &'a str,
    route: &'a RouteSpec,
    cfg: &'a RoutesConfig,
    path_params: HashMap<String, String>,
    pins: super::page_files::Pins,
    user_claims: Option<JwtClaims>,
    started: Instant,
}

async fn dispatch(state: &AppState, call: Admitted<'_>, body_str: String) -> Response {
    let Admitted { page_name, page_dir, method, api_path, query, headers, body_bytes, caller, api_key_id, route, cfg: routes_cfg, path_params, pins, user_claims, started } = call;
    match route.handler.as_str() {
        "auth" if api_path.trim_matches('/') == "auth/amux" => {
            let resp = to_app_sign_in(query, headers);
            log_central(&state.store, page_name, method.as_str(), api_path, Some(resp.status().as_u16()), caller, api_key_id, "builtin:auth", "", "", started.elapsed().as_millis() as u64);
            return resp;
        }
        "auth" => {
            let d = page_dir.to_path_buf();
            let pn = page_name.to_string();
            let ap = api_path.to_string();
            let bs = body_str.clone();
            let hdrs = headers.clone();
            let resp = tokio::task::spawn_blocking(move || {
                if let Err(e) = ensure_api_tables(&d) { tracing::warn!("ensure_api_tables: {e}"); }
                handle_auth_request(&d, &pn, &ap, &bs, &hdrs)
            })
            .await
            .unwrap_or_else(|e| bad(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")));
            let elapsed_ms = started.elapsed().as_millis() as u64;
            // Never the body: it is an email and a password.
            log_central(&state.store, page_name, method.as_str(), api_path, Some(resp.status().as_u16()), caller, api_key_id, "builtin:auth", "", "", elapsed_ms);
            return resp;
        }
        kind @ ("sql" | "upload" | "file") => {
            let d = page_dir.to_path_buf();
            let r = route.clone();
            let qs = query.to_string();
            let uc = user_claims.clone();
            let typed = route.typed_params.unwrap_or(routes_cfg.typed_params);
            // An upload's body is a file: it is kept once, and never in a log.
            let logged = if kind == "sql" { body_str.clone() } else { String::new() };
            let bytes = if kind == "upload" { body_bytes.to_vec() } else { Vec::new() };
            let by = uc.as_ref().map(|c| c.email.clone()).unwrap_or_else(|| caller.to_string());
            let resp = tokio::task::spawn_blocking(move || {
                if let Err(e) = ensure_api_tables(&d) { tracing::warn!("ensure_api_tables: {e}"); }
                let call = Call { route: &r, query: &qs, path_params: &path_params, user: uc.as_ref(), pins: &pins, typed };
                match r.handler.as_str() {
                    "upload" => handle_upload(&d, &call, &bytes, &by),
                    "file" => handle_file(&d, &call),
                    _ => handle_sql_request(&d, &call, &body_str),
                }
            })
            .await
            .unwrap_or_else(|e| bad(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")));
            let elapsed_ms = started.elapsed().as_millis() as u64;
            log_central(&state.store, page_name, method.as_str(), api_path, Some(resp.status().as_u16()), caller, api_key_id, &format!("builtin:{kind}"), &logged, "", elapsed_ms);
            return resp;
        }
        _ => {} // "worker" handler falls through to the worker delivery below
    }

    let hdr_map: Value = {
        let mut m = serde_json::Map::new();
        for (k, v) in headers.iter() {
            if let Ok(s) = v.to_str() {
                let key = k.as_str().to_lowercase();
                if !["authorization", "cookie", "x-amux-app-token", BASE_HEADER, super::page_gateway::IP_HEADER].contains(&key.as_str()) {
                    m.insert(key, json!(s));
                }
            }
        }
        Value::Object(m)
    };

    let req = ApiRequest {
        method: method.to_string(),
        path: api_path.to_string(),
        query: query.to_string(),
        headers: hdr_map,
        body: body_str.clone(),
        caller: caller.to_string(),
    };

    let d = page_dir.to_path_buf();
    let call_id = match tokio::task::spawn_blocking(move || {
        // A worker edits routes.json by hand too, and its message sends it to CLAUDE.md.
        pages::refresh_api_guide(&d);
        ensure_api_tables(&d)?;
        insert_call(&d, &req)
    })
    .await
    {
        Ok(Ok(id)) => id,
        Ok(Err(e)) => return bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db error: {e}")),
        Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    };

    // SSE streaming: if Accept includes text/event-stream, stream the response
    let wants_stream = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("text/event-stream"))
        .unwrap_or(false);

    let worker = pages::worker_for(page_name);
    let text = delivery_text_for_api(page_name, page_dir, call_id, method.as_str(), api_path);
    let guard = format!("page-api:{page_name}:{call_id}");
    let out = super::session_verbs::deliver_automated(state, &worker, &text, &guard).await;

    if out.refused {
        tracing::warn!(
            target: "amux::page_api",
            page = %page_name, call_id, worker = %worker,
            reason = %out.message,
            measured = true, n_considered = 1,
            verdict = "page_api_delivery_refused",
            "API call delivery to worker was refused"
        );
        return bad(StatusCode::SERVICE_UNAVAILABLE, "the page's worker could not be reached");
    }

    let timeout = routes_cfg
        .timeout_secs
        .map(|s| Duration::from_secs(s.min(120)))
        .unwrap_or(RESPONSE_TIMEOUT);

    if wants_stream {
        let stream = stream_worker_response(page_dir.to_path_buf(), call_id, timeout);
        return Sse::new(stream)
            .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
            .into_response();
    }

    let dir = page_dir.to_path_buf();
    let resp = tokio::time::timeout(timeout, async {
        loop {
            let d = dir.clone();
            let cid = call_id;
            if let Ok(Ok(Some(r))) = tokio::task::spawn_blocking(move || read_response(&d, cid)).await {
                return Some(r);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await;

    let elapsed_ms = started.elapsed().as_millis() as u64;

    match resp {
        Ok(Some(api_resp)) => {
            tracing::info!(
                target: "amux::page_api",
                page = %page_name, call_id, method = %method, path = %api_path,
                status = api_resp.status, duration_ms = elapsed_ms,
                worker = %worker,
                measured = true, n_considered = 1,
                verdict = "page_api_call",
                "API call completed"
            );

            log_central(
                &state.store,
                page_name,
                method.as_str(),
                api_path,
                Some(api_resp.status),
                caller,
                api_key_id,
                &worker,
                &body_str,
                &api_resp.body,
                elapsed_ms,
            );

            let status =
                StatusCode::from_u16(api_resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let content_type = api_resp
                .headers
                .get("content-type")
                .and_then(Value::as_str)
                .unwrap_or("application/json");

            (
                status,
                [(header::CONTENT_TYPE, content_type.to_string())],
                api_resp.body,
            )
                .into_response()
        }
        _ => {
            tracing::warn!(
                target: "amux::page_api",
                page = %page_name, call_id, method = %method, path = %api_path,
                timeout_ms = timeout.as_millis() as u64,
                worker = %worker,
                measured = true, n_considered = 1,
                verdict = "page_api_timeout",
                "API call timed out waiting for worker response"
            );

            log_central(
                &state.store,
                page_name,
                method.as_str(),
                api_path,
                Some(504),
                caller,
                api_key_id,
                &worker,
                &body_str,
                "",
                elapsed_ms,
            );

            bad(StatusCode::GATEWAY_TIMEOUT, "the page's worker did not respond in time")
        }
    }
}

// ── Dashboard API routes for managing page APIs ──

pub fn routes() -> Router<AppState> {
    Router::new()
        // Global: all pages with APIs, all calls across pages
        .route("/", get(global_api_list))
        .route("/calls", get(global_calls))
        .route("/ui", get(api_management_ui))
        // Per-page management
        .route("/{name}/routes", get(get_routes).put(put_routes))
        .route("/{name}/api-keys", get(list_keys).post(create_key))
        .route("/{name}/api-keys/{key_id}", axum::routing::delete(revoke_key))
        .route("/{name}/calls", get(list_calls))
        .route("/{name}/openapi", get(openapi_spec))
        .route("/{name}/gateway", get(gateway_status))
        .route("/{name}/gateway/cache", axum::routing::delete(gateway_clear))
        .merge(super::page_admin::routes())
        .merge(super::page_parts::routes())
}

/// GET /api/page-api/{name}/openapi: generate an OpenAPI 3.1 spec from routes.json.
async fn openapi_spec(UrlPath(name): UrlPath<String>) -> Response {
    let Some(dir) = pages::valid_name(&name).then(|| pages::root().join(&name)) else {
        return bad(StatusCode::BAD_REQUEST, "invalid page name");
    };
    if !dir.join("index.html").is_file() {
        return bad(StatusCode::NOT_FOUND, format!("no page named {name}"));
    }
    let cfg = load_routes(&dir).unwrap_or_else(empty_config);
    let spec = generate_openapi(&name, &cfg);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string_pretty(&spec).unwrap_or_default(),
    )
        .into_response()
}

fn generate_openapi(page_name: &str, cfg: &RoutesConfig) -> Value {
    let mut paths = serde_json::Map::new();
    for route in &cfg.routes {
        let openapi_path = route
            .path
            .split('/')
            .map(|seg| {
                if let Some(param) = seg.strip_prefix(':') {
                    format!("{{{param}}}")
                } else {
                    seg.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("/");

        let method_lower = route.method.to_ascii_lowercase();
        let methods = if method_lower == "*" {
            vec!["get", "post", "put", "patch", "delete"]
        } else {
            vec![method_lower.as_str()]
        };

        let path_entry = paths
            .entry(openapi_path)
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        for m in methods {
            let mut op = serde_json::Map::new();
            if !route.description.is_empty() {
                op.insert("summary".into(), json!(route.description));
            }
            if route.auth_required {
                op.insert("security".into(), json!([{"ApiKeyAuth": []}]));
            }
            op.insert(
                "responses".into(),
                json!({"200": {"description": "Success"}}),
            );
            if let Value::Object(ref mut m2) = path_entry {
                m2.insert(m.to_string(), Value::Object(op));
            }
        }
    }
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": format!("{page_name} API"),
            "version": "1.0.0",
        },
        "paths": paths,
        "components": {
            "securitySchemes": {
                "ApiKeyAuth": {
                    "type": "http",
                    "scheme": "bearer",
                    "description": "Page API key (pgk_...)"
                }
            }
        }
    })
}

/// Build CORS headers for the configured origins.
pub(crate) fn cors_headers(cfg: &RoutesConfig, origin: Option<&str>) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    // The app's own page: a public app is served in a sandbox, so its origin is
    // `null` and every call to its own API is cross-origin. Any site can make a
    // `null` origin too, so on a private network a page someone visits could read
    // this app's OPEN public routes; no cookie rides along, so nothing more.
    let own = origin == Some("null");
    if cfg.cors_origins.is_empty() && !own {
        return headers;
    }
    let allowed = if own {
        "null".to_string()
    } else if cfg.cors_origins.iter().any(|o| o == "*") {
        "*".to_string()
    } else if let Some(o) = origin {
        if cfg.cors_origins.iter().any(|a| a == o) {
            o.to_string()
        } else {
            return headers;
        }
    } else {
        return headers;
    };
    headers.push(("access-control-allow-origin".into(), allowed));
    headers.push(("vary".into(), "Origin".into()));
    headers.push((
        "access-control-allow-methods".into(),
        "GET, POST, PUT, PATCH, DELETE, OPTIONS".into(),
    ));
    headers.push((
        "access-control-allow-headers".into(),
        "Authorization, Content-Type".into(),
    ));
    headers.push(("access-control-max-age".into(), "600".into()));
    headers
}

async fn get_routes(UrlPath(name): UrlPath<String>) -> Response {
    let Some(dir) = pages::valid_name(&name).then(|| pages::root().join(&name)) else {
        return bad(StatusCode::BAD_REQUEST, "invalid page name");
    };
    if !dir.join("index.html").is_file() {
        return bad(StatusCode::NOT_FOUND, format!("no page named {name}"));
    }
    match load_routes(&dir) {
        Some(cfg) => Json(json!({
            "routes": cfg.routes,
            "timeout_secs": cfg.timeout_secs,
            "max_body_bytes": cfg.max_body_bytes,
            "rate_limit_rpm": cfg.rate_limit_rpm,
            "cors_origins": cfg.cors_origins,
            "plugins": cfg.plugins,
            "measured": true,
            "n_considered": cfg.routes.len(),
        }))
        .into_response(),
        None => Json(json!({
            "routes": [],
            "measured": true,
            "n_considered": 0,
        }))
        .into_response(),
    }
}

async fn put_routes(UrlPath(name): UrlPath<String>, Json(body): Json<Value>) -> Response {
    let Some(dir) = pages::valid_name(&name).then(|| pages::root().join(&name)) else {
        return bad(StatusCode::BAD_REQUEST, "invalid page name");
    };
    if !dir.join("index.html").is_file() {
        return bad(StatusCode::NOT_FOUND, format!("no page named {name}"));
    }
    let routes: Vec<RouteSpec> = match body.get("routes").and_then(Value::as_array) {
        Some(arr) => match serde_json::from_value::<Vec<RouteSpec>>(Value::Array(arr.clone())) {
            Ok(r) => r,
            Err(e) => return bad(StatusCode::BAD_REQUEST, format!("invalid routes: {e}")),
        },
        None => return bad(StatusCode::BAD_REQUEST, "routes array is required"),
    };
    for r in &routes {
        let m = r.method.to_ascii_uppercase();
        if !["GET", "POST", "PUT", "PATCH", "DELETE", "*"].contains(&m.as_str()) {
            return bad(
                StatusCode::BAD_REQUEST,
                format!("invalid method {:?} in route {}", r.method, r.path),
            );
        }
        if !r.path.starts_with('/') {
            return bad(
                StatusCode::BAD_REQUEST,
                format!("route path must start with /: {}", r.path),
            );
        }
        if !["worker", "sql", "auth", "upload", "file", "proxy"].contains(&r.handler.as_str()) {
            return bad(
                StatusCode::BAD_REQUEST,
                format!("invalid handler {:?} for route {} (must be worker, sql, auth, upload, file or proxy)", r.handler, r.path),
            );
        }
        if r.handler == "sql" && r.sql_template.as_ref().map(|s| s.is_empty()).unwrap_or(true) {
            return bad(
                StatusCode::BAD_REQUEST,
                format!("route {} has handler=sql but no sql_template", r.path),
            );
        }
        if r.handler == "file" && !r.path.split('/').any(|p| p == ":id") {
            return bad(StatusCode::BAD_REQUEST, format!("route {} has handler=file, so its path needs :id", r.path));
        }
    }
    // A setting the body leaves out keeps its value; null clears it.
    let old = load_routes(&dir);
    let kept = |k: &str, v: Value| body.get(k).cloned().unwrap_or(v);
    let cfg = RoutesConfig {
        routes,
        timeout_secs: kept("timeout_secs", json!(old.as_ref().and_then(|c| c.timeout_secs))).as_u64(),
        max_body_bytes: kept("max_body_bytes", json!(old.as_ref().map(|c| c.max_body_bytes)))
            .as_u64()
            .map(|v| v as usize)
            .unwrap_or_else(default_max_body),
        rate_limit_rpm: kept("rate_limit_rpm", json!(old.as_ref().and_then(|c| c.rate_limit_rpm)))
            .as_u64()
            .map(|v| v as u32),
        typed_params: kept("typed_params", json!(old.as_ref().is_some_and(|c| c.typed_params))).as_bool().unwrap_or(false),
        cors_origins: serde_json::from_value(kept("cors_origins", json!(old.as_ref().map(|c| c.cors_origins.clone()))))
            .unwrap_or_default(),
        plugins: match serde_json::from_value(kept("plugins", json!(old.as_ref().map(|c| c.plugins.clone()).unwrap_or_default()))) {
            Ok(p) => p,
            Err(e) => return bad(StatusCode::BAD_REQUEST, format!("invalid plugins: {e}")),
        },
    };
    if let Err(e) = super::page_gateway::validate(&cfg.plugins, &cfg.routes) {
        return bad(StatusCode::BAD_REQUEST, e);
    }
    super::page_gateway::clear_cache(&name);
    match std::fs::write(
        dir.join("routes.json"),
        serde_json::to_string_pretty(&cfg).unwrap_or_default(),
    ) {
        Ok(()) => {
            pages::refresh_api_guide(&dir);
            Json(json!({ "ok": true, "routes": cfg.routes.len() })).into_response()
        }
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// GET /api/page-api/{name}/gateway: the policies there are, and what they did.
async fn gateway_status(UrlPath(name): UrlPath<String>) -> Response {
    match api_dir(&name) {
        Ok(dir) => Json(super::page_gateway::status(&name, &load_routes(&dir).unwrap_or_else(empty_config))).into_response(),
        Err(r) => *r,
    }
}

async fn gateway_clear(UrlPath(name): UrlPath<String>) -> Response {
    match api_dir(&name) {
        Ok(_) => Json(json!({ "ok": true, "cleared": super::page_gateway::clear_cache(&name) })).into_response(),
        Err(r) => *r,
    }
}

fn api_dir(name: &str) -> Result<std::path::PathBuf, Box<Response>> {
    let Some(dir) = pages::valid_name(name).then(|| pages::root().join(name)) else {
        return Err(Box::new(bad(StatusCode::BAD_REQUEST, "invalid page name")));
    };
    if !dir.join("index.html").is_file() {
        return Err(Box::new(bad(StatusCode::NOT_FOUND, format!("no page named {name}"))));
    }
    Ok(dir)
}

pub(super) fn empty_config() -> RoutesConfig {
    RoutesConfig { routes: vec![], timeout_secs: None, max_body_bytes: default_max_body(), rate_limit_rpm: None, cors_origins: vec![], typed_params: false, plugins: vec![] }
}

async fn create_key(
    UrlPath(name): UrlPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(dir) = pages::valid_name(&name).then(|| pages::root().join(&name)) else {
        return bad(StatusCode::BAD_REQUEST, "invalid page name");
    };
    if !dir.join("index.html").is_file() {
        return bad(StatusCode::NOT_FOUND, format!("no page named {name}"));
    }
    let key_name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let (routes, days) = match key_limits(&body, load_routes(&dir).as_ref()) {
        Ok(l) => l,
        Err(e) => return bad(StatusCode::BAD_REQUEST, e),
    };
    let pins = match super::page_files::pins_asked(&body) {
        Ok(p) => p,
        Err(e) => return bad(StatusCode::BAD_REQUEST, e),
    };
    if !pins.is_empty() {
        let Some(named) = &routes else {
            return bad(StatusCode::BAD_REQUEST, "a key held to one record names its routes too, such as \"routes\": [\"GET /violation\"]");
        };
        for r in load_routes(&dir).map(|c| c.routes).unwrap_or_default().iter().filter(|r| named.contains(&route_name(r))) {
            if let Some(why) = super::page_files::cannot_hold(&r.handler, r.sql_template.as_deref(), &pins) {
                return bad(StatusCode::BAD_REQUEST, format!("{}: {why}", route_name(r)));
            }
        }
    }
    let Some((key, key_hash)) = mint_api_key() else {
        return bad(StatusCode::INTERNAL_SERVER_ERROR, "could not generate key");
    };
    let id = ulid::Ulid::new().to_string().to_lowercase();
    let created_by = headers
        .get("x-amux-session")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("owner")
        .to_string();
    let d = dir.clone();
    let id2 = id.clone();
    let name2 = key_name.clone();
    let kh = key_hash.clone();
    let limited = routes.as_ref().map(|r| json!(r).to_string());
    let held = (!pins.is_empty()).then(|| json!(pins).to_string());
    match tokio::task::spawn_blocking(move || -> rusqlite::Result<Option<String>> {
        let conn = open_page_db(&d)?;
        ensure_key_table(&conn)?;
        insert_key(&conn, &id2, &name2, &kh, limited.as_deref(), held.as_deref(), days)
    })
    .await
    {
        Ok(Ok(expires_at)) => {
            tracing::info!(
                target: "amux::page_api",
                page = %name, key_id = %id, key_name = %key_name,
                created_by = %created_by, expires_at = ?expires_at, routes = ?routes,
                measured = true, n_considered = 1,
                verdict = "page_api_key_created",
                "API key created for page"
            );
            Json(json!({
                "id": id,
                "name": key_name,
                "key": key,
                "created_by": created_by,
                "routes": routes,
                "params": pins,
                "expires_at": expires_at,
                "note": "Save this key; it will not be shown again."
            }))
            .into_response()
        }
        Ok(Err(e)) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db error: {e}")),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

/// Store a key's hash and limits, and return when it ends.
fn insert_key(conn: &rusqlite::Connection, id: &str, name: &str, hash: &str, routes: Option<&str>, params: Option<&str>, days: i64) -> rusqlite::Result<Option<String>> {
    let end = (days > 0).then(|| format!("+{days} days"));
    conn.execute(
        "INSERT INTO api_keys (id, name, key_hash, created_at, routes, expires_at, params) \
         VALUES (?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ','now'), ?4, CASE WHEN ?5 IS NULL THEN NULL ELSE strftime('%Y-%m-%dT%H:%M:%fZ','now',?5) END, ?6)",
        rusqlite::params![id, name, hash, routes, end, params],
    )?;
    conn.query_row("SELECT expires_at FROM api_keys WHERE id = ?1", [id], |r| r.get(0))
}

async fn list_keys(UrlPath(name): UrlPath<String>) -> Response {
    let Some(dir) = pages::valid_name(&name).then(|| pages::root().join(&name)) else {
        return bad(StatusCode::BAD_REQUEST, "invalid page name");
    };
    if !dir.join("index.html").is_file() {
        return bad(StatusCode::NOT_FOUND, format!("no page named {name}"));
    }
    let d = dir.clone();
    match tokio::task::spawn_blocking(move || -> rusqlite::Result<Vec<Value>> {
        let conn = open_page_db(&d)?;
        ensure_key_table(&conn)?;
        let mut stmt =
            conn.prepare("SELECT id, name, created_at, revoked_at, last_used_at, routes, expires_at, params FROM api_keys ORDER BY created_at DESC")?;
        let rows = stmt
            .query_map([], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "name": r.get::<_, String>(1)?,
                    "created_at": r.get::<_, String>(2)?,
                    "revoked_at": r.get::<_, Option<String>>(3)?,
                    "last_used_at": r.get::<_, Option<String>>(4)?,
                    "routes": r.get::<_, Option<String>>(5)?.and_then(|t| serde_json::from_str::<Value>(&t).ok()),
                    "expires_at": r.get::<_, Option<String>>(6)?,
                    "params": r.get::<_, Option<String>>(7)?.and_then(|t| serde_json::from_str::<Value>(&t).ok()),
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })
    .await
    {
        Ok(Ok(keys)) => {
            let n = keys.len();
            Json(json!({ "keys": keys, "measured": true, "n_considered": n })).into_response()
        }
        Ok(Err(e)) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db error: {e}")),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

async fn revoke_key(UrlPath((name, key_id)): UrlPath<(String, String)>) -> Response {
    let Some(dir) = pages::valid_name(&name).then(|| pages::root().join(&name)) else {
        return bad(StatusCode::BAD_REQUEST, "invalid page name");
    };
    if !dir.join("index.html").is_file() {
        return bad(StatusCode::NOT_FOUND, format!("no page named {name}"));
    }
    let d = dir.clone();
    let kid = key_id.clone();
    match tokio::task::spawn_blocking(move || -> rusqlite::Result<usize> {
        let conn = open_page_db(&d)?;
        if let Err(e) = conn.execute_batch(API_SCHEMA) { tracing::warn!("api schema: {e}"); }
        conn.execute(
            "UPDATE api_keys SET revoked_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?1 AND revoked_at IS NULL",
            [&kid],
        )
    })
    .await
    {
        Ok(Ok(1)) => {
            tracing::info!(
                target: "amux::page_api",
                page = %name, key_id = %key_id,
                measured = true, n_considered = 1,
                verdict = "page_api_key_revoked",
                "API key revoked"
            );
            Json(json!({ "ok": true })).into_response()
        }
        Ok(Ok(_)) => bad(StatusCode::NOT_FOUND, "key not found or already revoked"),
        Ok(Err(e)) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db error: {e}")),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

#[derive(Deserialize)]
struct CallsQuery {
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    status: String,
}
fn default_limit() -> usize { 50 }

async fn list_calls(UrlPath(name): UrlPath<String>, Query(q): Query<CallsQuery>) -> Response {
    let Some(dir) = pages::valid_name(&name).then(|| pages::root().join(&name)) else {
        return bad(StatusCode::BAD_REQUEST, "invalid page name");
    };
    if !dir.join("index.html").is_file() {
        return bad(StatusCode::NOT_FOUND, format!("no page named {name}"));
    }
    let d = dir.clone();
    let limit = q.limit.min(500);
    let status_filter = q.status.clone();
    match tokio::task::spawn_blocking(move || -> rusqlite::Result<Vec<Value>> {
        let conn = open_page_db(&d)?;
        if let Err(e) = conn.execute_batch(API_SCHEMA) { tracing::warn!("api schema: {e}"); }
        let sql = if status_filter.is_empty() {
            format!(
                "SELECT id, method, path, query, caller, status, response_status, created_at, responded_at
                 FROM api_calls ORDER BY id DESC LIMIT {limit}"
            )
        } else {
            format!(
                "SELECT id, method, path, query, caller, status, response_status, created_at, responded_at
                 FROM api_calls WHERE status = ?1 ORDER BY id DESC LIMIT {limit}"
            )
        };
        let mut stmt = conn.prepare(&sql)?;
        let rows = if status_filter.is_empty() {
            stmt.query_map([], row_to_value)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            stmt.query_map([&status_filter], row_to_value)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows)
    })
    .await
    {
        Ok(Ok(calls)) => {
            let n = calls.len();
            Json(json!({ "calls": calls, "measured": true, "n_considered": n })).into_response()
        }
        Ok(Err(e)) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db error: {e}")),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

fn row_to_value(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, i64>(0)?,
        "method": r.get::<_, String>(1)?,
        "path": r.get::<_, String>(2)?,
        "query": r.get::<_, Option<String>>(3)?,
        "caller": r.get::<_, Option<String>>(4)?,
        "status": r.get::<_, String>(5)?,
        "response_status": r.get::<_, Option<i64>>(6)?,
        "created_at": r.get::<_, String>(7)?,
        "responded_at": r.get::<_, Option<String>>(8)?,
    }))
}

/// Authenticate an API request using the `Authorization: Bearer pgk_...`
/// header or `?api_key=pgk_...` query param. Returns the key id or None: unknown, revoked or
/// past its end. What the key is good for is checked against the route (handle_api_request).
pub(crate) fn authenticate_api_key(dir: &Path, headers: &HeaderMap, query: &str) -> Option<String> {
    let key = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(String::from)
        .or_else(|| {
            query
                .split('&')
                .find_map(|p| p.strip_prefix("api_key="))
                .map(String::from)
        })?;

    if !key.starts_with("pgk_") {
        return None;
    }

    let h = hash_key(&key);
    let conn = open_page_db(dir).ok()?;
    if let Err(e) = ensure_key_table(&conn) {
        tracing::warn!("api schema: {e}");
        return None;
    }
    let found: Option<(String, bool)> = conn
        .query_row(
            "SELECT id, expires_at IS NOT NULL AND expires_at <= strftime('%Y-%m-%dT%H:%M:%fZ','now') FROM api_keys WHERE key_hash = ?1 AND revoked_at IS NULL",
            [&h],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    if let Some((kid, true)) = &found {
        tracing::info!(target: "amux::page_api", key_id = %kid, measured = true, n_considered = 1,
            verdict = "page_api_key_expired", "an API key past its end was refused");
    }
    let id = found.filter(|(_, ended)| !ended).map(|(id, _)| id);

    if let Some(ref kid) = id {
        if let Err(e) = conn.execute(
            "UPDATE api_keys SET last_used_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?1",
            [kid],
        ) { tracing::warn!("api_key last_used_at: {e}"); }
    }

    id
}

// ── CLAUDE.md contract addendum for API pages ──

pub(crate) fn api_contract_section(routes: &[RouteSpec]) -> String {
    let mut s = String::from("\n## API endpoints\n\n\
        This page exposes API endpoints with six handler types:\n\n\
        - **worker**: requests are delivered to you for AI-powered processing\n\
        - **sql**: queries execute directly against page.db (no worker needed)\n\
        - **auth**: built-in user management (signup, login, JWT tokens)\n\
        - **upload**: keeps the request's bytes as a file (JPEG, PNG, WebP, HEIC or PDF)\n\
        - **file**: gives one back; its path has `:id`\n\
        - **proxy**: answered by a service elsewhere, named in the route's `upstream`\n\n\
        ### Gateway policies\n\n\
        `plugins` in routes.json, for the whole app or in one route, limit, cache, block or\n\
        change calls. `GET $AMUX_URL/api/page-api/<name>/gateway` lists every policy and its\n\
        fields, and what each has done. Save with `PUT /api/page-api/<name>/routes`, which\n\
        refuses a policy it cannot carry out.\n\n\
        ### Worker-handled routes\n\n\
        When you receive an API call message:\n\n\
        1. Read it: `sqlite3 -json page.db \"select * from api_calls where status='pending'\"`\n\
        2. Process the request using the method, path, query, headers and body fields.\n\
        3. Write your response:\n\
        ```sql\n\
        UPDATE api_calls SET status='done', response_status=200,\n\
          response_body='{\"result\": \"your data\"}',\n\
          response_headers='{\"content-type\": \"application/json\"}',\n\
          responded_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')\n\
        WHERE id=<call_id>;\n\
        ```\n\
        For streaming responses, write chunks to `response_chunks`:\n\
        ```sql\n\
        INSERT INTO response_chunks (call_id, seq, data) VALUES (<id>, 1, 'chunk...');\n\
        ```\n\
        Then set status='done' when finished. Clients using `Accept: text/event-stream`\n\
        receive chunks via SSE as they are written.\n\n\
        ### SQL routes\n\n\
        Routes with `handler: \"sql\"` execute their `sql_template` directly against page.db.\n\
        Named params (`:user_id`, `:title`, etc.) bind from JWT claims, path params,\n\
        request body and query string, in that order of precedence: a path param beats\n\
        the body, the body beats the query. `:user_id`, `:person_id`,\n\
        `:global_person_id`, `:user_email` and `:user_role` come only from the signed-in user's JWT; the body or query cannot set them.\n\
        No worker delivery needed.\n\
        Set `typed_params: true` beside `routes` in a new app: JSON numbers bind as numbers and\n\
        a missing value is NULL. Without it every value is text and a missing one is `''`.\n\n\
        ### Files\n\n\
        POST the raw bytes (not a form) to an `upload` route; it answers `{ id, type, bytes }`.\n\
        Give the route a `sql_template` to write the row that names the file in the same call:\n\
        `:file_id`, `:file_type` and `:file_bytes` are bound. If it writes nothing the file is\n\
        dropped and the answer is 404. `max_body_bytes` on the route raises its 15 MB (up to 40).\n\n\
        ### A link for one record, with no sign-in\n\n\
        POST /api/page-api/<name>/api-keys with `routes` and `params`, such as\n\
        `{ \"routes\": [\"GET /violation\", \"POST /photo\"], \"params\": { \"violation\": \"V-1\" } }`.\n\
        The key reaches that record only: its values are bound over whatever the caller sends, and\n\
        another value is refused. Put it after `#` in the link and send it as the Bearer key.\n\
        Revoke it like any key.\n\n\
        ### Auth routes\n\n\
        Lead with \"Sign in with amux\" (`/auth/amux`): one person then has the same `person_id`\n\
        in every app, and no password to make. Key data shared between apps on `:person_id`; it\n\
        is empty for someone who signed up with a password. For data shared with another amux\n\
        server use `:global_person_id`, the same on every server the person enters through the\n\
        same single sign-on, and empty when they came by an invite alone. Offer signup and login as well only\n\
        when people with no amux account use the app.\n\n\
        Users table created automatically.\n\
        - POST /auth/signup: { email, password, name } -> { token, user }\n\
        - POST /auth/login: { email, password } -> { token, user }\n\
        - GET /auth/me: (JWT required) -> { user }\n\
        - GET /auth/amux?state=<random>: open it as a link (not fetch) to sign in with this\n\
          server's own account; it returns to the page with `#amux_token=<token>&state=<state>`.\n\
          Use the token only when state is the one you made (keep it in the page's URL or a\n\
          window.name), then clear the hash. It works at the app's public address.\n\
        Declare each one in routes.json with `handler: \"auth\"` and `auth_required: false`.\n\n\
        Routes with `user_auth: true` require a valid user JWT from Authorization header.\n\
        The JWT carries user_id, email, role, scoped to this page.\n\n\
        ### Security model\n\n\
        Two auth layers can be combined:\n\
        - `auth_required: true` (default): external callers need `Authorization: Bearer pgk_...` (API key)\n\
        - `user_auth: true`: callers need a valid user JWT from /auth/login\n\
        Rate limits can be set per route or globally in routes.json.\n\
        Passwords are hashed with PBKDF2-SHA256 (100k iterations).\n\
        JWTs use HS256, scoped per page, 7-day expiry.\n\n\
        ### Declared routes\n\n");
    for r in routes {
        let auth_note = if r.auth_required { " [api-key]" } else { " [public]" };
        let user_note = if r.user_auth { " [user-jwt]" } else { "" };
        let handler_note = match r.handler.as_str() {
            "sql" => " [sql]",
            "auth" => " [auth]",
            "upload" => " [upload]",
            "file" => " [file]",
            "proxy" => " [proxy]",
            _ => " [worker]",
        };
        s.push_str(&format!(
            "- `{} {}`{}{}{} {}\n",
            r.method, r.path, handler_note, auth_note, user_note, r.description
        ));
    }
    s
}

// ── Global API management endpoints ──

async fn global_api_list() -> Response {
    let root = pages::root();
    let mut result = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let dir = root.join(&name);
            if !dir.join("routes.json").is_file() {
                continue;
            }
            let cfg = load_routes(&dir);
            let page_json: Value = std::fs::read_to_string(dir.join("page.json"))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(Value::Null);
            let worker = page_json
                .get("worker")
                .and_then(Value::as_str)
                .unwrap_or(&name)
                .to_string();
            let route_count = cfg.as_ref().map(|c| c.routes.len()).unwrap_or(0);
            let handlers: Vec<String> = cfg
                .as_ref()
                .map(|c| {
                    let mut h: Vec<String> = c.routes.iter().map(|r| r.handler.clone()).collect();
                    h.sort();
                    h.dedup();
                    h
                })
                .unwrap_or_default();
            result.push(json!({
                "name": name,
                "worker": worker,
                "route_count": route_count,
                "handlers": handlers,
                "title": page_json.get("title").and_then(Value::as_str).unwrap_or(&name),
                "description": page_json.get("description").and_then(Value::as_str).unwrap_or(""),
                "routes": cfg.map(|c| c.routes).unwrap_or_default(),
            }));
        }
    }
    let n = result.len();
    Json(json!({ "pages": result, "measured": true, "n_considered": n })).into_response()
}

#[derive(Deserialize)]
struct GlobalCallsQuery {
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    page: String,
    #[serde(default)]
    worker: String,
    #[serde(default)]
    method: String,
    /// `2xx`, `4xx` or `5xx`.
    #[serde(default)]
    status: String,
    /// Part of the path.
    #[serde(default)]
    q: String,
    since_h: Option<i64>,
    /// Only calls older than this id: the next page.
    before: Option<i64>,
}

async fn global_calls(Query(q): Query<GlobalCallsQuery>) -> Response {
    let state = match app_state() {
        Some(s) => s,
        None => return bad(StatusCode::INTERNAL_SERVER_ERROR, "state not ready"),
    };
    let limit = q.limit.min(500);
    let page_filter = q.page.clone();
    let worker_filter = q.worker.clone();
    let store = state.store.clone();
    match store.read_async(move |conn| -> anyhow::Result<Vec<Value>> {
        let mut conditions = vec!["1=1".to_string()];
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        let mut idx = 1;
        if !page_filter.is_empty() {
            conditions.push(format!("page = ?{idx}"));
            params.push(Box::new(page_filter));
            idx += 1;
        }
        if !worker_filter.is_empty() {
            conditions.push(format!("worker = ?{idx}"));
            params.push(Box::new(worker_filter));
            idx += 1;
        }
        let mut also = |sql: &str, v: Box<dyn rusqlite::types::ToSql>| {
            conditions.push(sql.replace('?', &format!("?{idx}")));
            params.push(v);
            idx += 1;
        };
        if !q.method.is_empty() {
            also("method = ?", Box::new(q.method.to_uppercase()));
        }
        if let Some(class) = q.status.strip_suffix("xx").and_then(|c| c.parse::<i64>().ok()) {
            also("status / 100 = ?", Box::new(class));
        }
        if !q.q.is_empty() {
            also("instr(path, ?) > 0", Box::new(q.q.clone()));
        }
        if let Some(h) = q.since_h {
            also("created_at >= strftime('%Y-%m-%dT%H:%M:%f','now', ?)", Box::new(format!("-{} hours", h.clamp(1, 720))));
        }
        if let Some(id) = q.before {
            also("id < ?", Box::new(id));
        }
        let sql = format!(
            "SELECT page, method, path, status, caller, api_key_id, worker, duration_ms, responded_at, id
             FROM page_api_calls WHERE {} ORDER BY id DESC LIMIT {}",
            conditions.join(" AND "),
            limit
        );
        let mut stmt = conn.prepare(&sql)?;
        let refs: Vec<&dyn rusqlite::types::ToSql> = params.iter().map(|p| p.as_ref()).collect();
        let rows = stmt
            .query_map(refs.as_slice(), |r| {
                Ok(json!({
                    "id": r.get::<_, i64>(9)?,
                    "page": r.get::<_, String>(0)?,
                    "method": r.get::<_, String>(1)?,
                    "path": r.get::<_, String>(2)?,
                    "status": r.get::<_, Option<i64>>(3)?,
                    "caller": r.get::<_, Option<String>>(4)?,
                    "api_key_id": r.get::<_, Option<String>>(5)?,
                    "worker": r.get::<_, Option<String>>(6)?,
                    "duration_ms": r.get::<_, Option<i64>>(7)?,
                    "responded_at": r.get::<_, Option<String>>(8)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })
    .await
    {
        Ok(calls) => {
            let n = calls.len();
            Json(json!({ "calls": calls, "measured": true, "n_considered": n })).into_response()
        }
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, format!("db error: {e}")),
    }
}

async fn api_management_ui() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        API_MANAGEMENT_HTML,
    )
        .into_response()
}

const API_MANAGEMENT_HTML: &str = include_str!("page_api_ui.html");

#[cfg(test)]
mod sql_param_tests {
    use super::*;

    fn claims() -> JwtClaims {
        JwtClaims { sub: "user-a".into(), email: "a@x.test".into(), page: "p".into(), role: "user".into(), exp: 0, ver: 0, amux_session: None, person: None, global_person: None }
    }

    #[test]
    fn body_and_query_cannot_set_the_signed_in_identity() {
        let body = json!({"user_id": "user-b", "user_role": "admin", "user_email": "b@x.test", "title": "t"});
        let c = claims();
        let (p, refused) = sql_params(&body, "user_id=user-c&user_role=admin", &HashMap::new(), Some(&c), &Default::default(), false);
        assert_eq!(p["user_id"], "user-a");
        assert_eq!(p["user_email"], "a@x.test");
        assert_eq!(p["user_role"], "user");
        assert_eq!(p["title"], "t");
        let mut refused = refused;
        refused.sort();
        assert_eq!(refused, ["user_email", "user_id", "user_role"]);
    }

    #[test]
    fn an_encoded_identity_key_is_refused_too() {
        let (p, refused) = sql_params(&Value::Null, "user%5Fid=user-b&q=a%20b", &HashMap::new(), Some(&claims()), &Default::default(), false);
        assert_eq!(p["user_id"], "user-a");
        assert_eq!(p["q"], "a b");
        assert_eq!(refused, ["user_id"]);
    }

    #[test]
    fn without_a_jwt_the_identity_params_stay_unset() {
        let body = json!({"user_id": "user-b"});
        let (p, refused) = sql_params(&body, "user_role=admin", &HashMap::new(), None, &Default::default(), false);
        assert!(!p.contains_key("user_id"));
        assert!(!p.contains_key("user_role"));
        assert_eq!(refused.len(), 2);
    }

    #[test]
    fn a_path_param_beats_the_body_and_the_body_beats_the_query() {
        let path: HashMap<String, String> = [("id".to_string(), "7".to_string())].into();
        let body = json!({"id": 99, "title": "from-body"});
        let (p, refused) = sql_params(&body, "id=5&title=from-query&limit=3", &path, None, &Default::default(), false);
        assert_eq!(p["id"], "7");
        assert_eq!(p["title"], "from-body");
        assert_eq!(p["limit"], "3");
        assert!(refused.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(sql: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        ensure_api_tables(d.path()).unwrap();
        open_page_db(d.path()).unwrap().execute_batch(sql).unwrap();
        d
    }

    fn sql_route(template: &str) -> RouteSpec {
        serde_json::from_value(json!({"method": "GET", "path": "/x", "handler": "sql", "sql_template": template})).unwrap()
    }

    async fn answer(r: Response) -> Value {
        serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap()
    }

    #[test]
    fn a_workers_error_is_its_answer() {
        let d = page("INSERT INTO api_calls (id, method, path, status, response_status, response_body) VALUES \
            (1,'GET','/x','error',400,'{\"error\":\"bad input\"}'), (2,'GET','/x','pending',NULL,NULL), (3,'GET','/x','error',NULL,NULL);");
        let r = read_response(d.path(), 1).unwrap().expect("an error is an answer");
        assert_eq!((r.status, r.body.as_str()), (400, r#"{"error":"bad input"}"#));
        assert!(read_response(d.path(), 2).unwrap().is_none(), "a pending call has none yet");
        assert_eq!(read_response(d.path(), 3).unwrap().unwrap().status, 500, "an error that names no status is not a 200");
    }

    #[tokio::test]
    async fn an_outside_systems_key_does_its_one_action_until_its_end() {
        // A page from before keys had limits: the old table gains the columns, the old key still works.
        let d = page("DROP TABLE api_keys; CREATE TABLE api_keys (id TEXT PRIMARY KEY, name TEXT NOT NULL DEFAULT '', key_hash TEXT NOT NULL, \
            created_at TEXT NOT NULL DEFAULT '', revoked_at TEXT, last_used_at TEXT); CREATE TABLE orders (what TEXT);");
        std::fs::write(d.path().join("routes.json"), r#"{"routes":[
            {"method":"POST","path":"/orders","handler":"sql","sql_template":"INSERT INTO orders (what) VALUES (:what)"},
            {"method":"GET","path":"/orders","handler":"sql","sql_template":"SELECT what FROM orders"},
            {"method":"GET","path":"/open","handler":"sql","sql_template":"SELECT 1 AS ok","auth_required":false}]}"#).unwrap();
        let cfg = load_routes(d.path()).unwrap();
        let conn = open_page_db(d.path()).unwrap();
        conn.execute("INSERT INTO api_keys (id, key_hash) VALUES ('old', ?1)", [hash_key("pgk_old")]).unwrap();
        ensure_key_table(&conn).unwrap();
        ensure_key_table(&conn).unwrap();
        let (routes, days) = key_limits(&json!({"routes": ["post orders/"], "expires_in_days": 30}), Some(&cfg)).unwrap();
        assert_eq!((routes.as_deref(), days), (Some(&["POST /orders".to_string()][..]), 30));
        let end = insert_key(&conn, "one", "feed", &hash_key("pgk_one"), Some(&json!(routes).to_string()), None, days).unwrap().expect("a key has an end");
        let left: f64 = conn.query_row("SELECT julianday(?1) - julianday('now')", [&end], |r| r.get(0)).unwrap();
        assert!((29.9..=30.1).contains(&left), "{end}");

        let state = super::super::conversations::tests::test_state(d.path());
        let ask = async |key: &str, method: Method, path: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::AUTHORIZATION, format!("Bearer {key}").parse().unwrap());
            let id = authenticate_api_key(d.path(), &h, "");
            let caller = id.as_deref().map(|k| format!("api_key:{k}")).unwrap_or_else(|| "anonymous".into());
            handle_api_request(&state, "p", d.path(), &method, path, "", &h, br#"{"what":"fix the tap"}"#, &caller, id.as_deref().unwrap_or("")).await.status().as_u16()
        };
        assert_eq!(ask("pgk_one", Method::POST, "orders").await, 200, "its one action");
        assert_eq!(ask("pgk_one", Method::GET, "orders").await, 403, "and no other route");
        assert_eq!(ask("pgk_one", Method::GET, "open").await, 200, "a route open to everyone stays open");
        assert_eq!(ask("pgk_old", Method::GET, "orders").await, 200, "a key from before this keeps every route");
        assert_eq!(ask("pgk_none", Method::POST, "orders").await, 401);
        conn.execute("UPDATE api_keys SET expires_at = strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 seconds') WHERE id = 'one'", []).unwrap();
        assert_eq!(ask("pgk_one", Method::POST, "orders").await, 401, "past its end");
        conn.execute("UPDATE api_keys SET expires_at = NULL, routes = 'not a list' WHERE id = 'one'", []).unwrap();
        assert_eq!(ask("pgk_one", Method::POST, "orders").await, 403, "limits that cannot be read refuse");

        assert_eq!(key_limits(&json!({}), Some(&cfg)).unwrap(), (None, KEY_DAYS), "an end by default");
        assert_eq!(key_limits(&json!({"expires_in_days": 0}), Some(&cfg)).unwrap().1, 0, "never, when asked for");
        for bad in [json!({"routes": []}), json!({"routes": ["POST /nope"]}), json!({"routes": "POST /orders"}), json!({"routes": ["/orders"]}),
                    json!({"expires_in_days": 366}), json!({"expires_in_days": -1}), json!({"expires_in_days": "30"})] {
            assert!(key_limits(&bad, Some(&cfg)).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_query_value_is_decoded_before_the_sql() {
        let d = page("");
        let v = answer(handle_sql_request(d.path(), &Call { route: &sql_route("SELECT :q AS q"), query: "q=caf%C3%A9+au%20lait%26", path_params: &HashMap::new(), user: None, pins: &Default::default(), typed: false }, "")).await;
        assert_eq!(v["data"][0]["q"], "caf\u{e9} au lait&", "{v}");
    }

    #[tokio::test]
    async fn what_a_caller_sends_never_replaces_who_they_signed_in_as() {
        let d = page("CREATE TABLE t (user_id TEXT, title TEXT); INSERT INTO t VALUES ('me','mine'), ('victim','theirs');");
        let me = JwtClaims { sub: "me".into(), email: "me@x.io".into(), page: "p".into(), role: "user".into(), exp: 0, ver: 0, amux_session: None, person: None, global_person: None };
        let route = sql_route("SELECT title FROM t WHERE user_id = :user_id");
        let path = HashMap::from([("user_id".to_string(), "victim".to_string())]);
        for (body, query, path) in [(r#"{"user_id":"victim"}"#, "", HashMap::new()), ("", "user_id=victim", HashMap::new()), ("", "", path)] {
            let v = answer(handle_sql_request(d.path(), &Call { route: &route, query, path_params: &path, user: Some(&me), pins: &Default::default(), typed: false }, body)).await;
            assert_eq!(v["data"], json!([{"title": "mine"}]), "body {body} query {query}: {v}");
        }
    }

    #[tokio::test]
    async fn a_member_signs_in_to_a_public_app_with_their_amux_account() {
        let d = page("INSERT INTO users (id, email, password_hash) VALUES ('squat','A@x.io','pbkdf2$00$00');");
        std::fs::write(d.path().join("routes.json"),
            r#"{"routes":[{"method":"GET","path":"/auth/me","handler":"auth","auth_required":false}]}"#).unwrap();
        let state = super::super::conversations::tests::test_state(d.path());
        state.store.write_async(|c| {
            c.execute_batch("INSERT INTO org_members (id,email,name,joined_at) VALUES ('m','a@x.io','A',1);
                INSERT INTO org_invites (token,email,created_at,expires_at,used_at,used_by) VALUES ('tok','a@x.io',1,2,5,'m'), ('open',NULL,1,2,5,'m');")?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        let go = |base: &'static str, cookie: &'static str, query: String| {
            let mut h = HeaderMap::new();
            h.insert(header::COOKIE, cookie.parse().unwrap());
            let (state, dir) = (state.clone(), d.path().to_path_buf());
            async move {
                let r = sign_in_with_amux(&state, &dir, "p", &query, &h, base, "/app-signin/shop?state=abc").await;
                let (code, to) = (r.status(), r.headers().get(header::LOCATION).map(|l| l.to_str().unwrap().to_string()).unwrap_or_default());
                (code, to, String::from_utf8(axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap())
            }
        };
        let q = || "state=abc".to_string();
        assert_eq!(go("/pub/shop/", "amux_member=open", q()).await.0, StatusCode::FORBIDDEN, "an open invite proves no address");
        let (code, to, _) = go("/pub/shop/", "amux_member=nope", q()).await;
        assert!(code == StatusCode::SEE_OTHER && to.starts_with("/sso/login?next=%2Fapp-signin%2Fshop"), "{to}");
        let (code, _, html) = go("/pub/shop/", "amux_member=tok", q()).await;
        assert!(code == StatusCode::OK && html.contains("a@x.io"), "asked first: {html}");
        assert_eq!(go("/pub/shop/", "amux_member=tok", "state=abc&go=1".into()).await.0, StatusCode::OK, "a guessed link asks again");
        let ok = html.split("&amp;go=").nth(1).unwrap().split('"').next().unwrap().to_string();
        let (code, to, _) = go("/pub/shop/", "amux_member=tok", format!("state=abc&go={ok}")).await;
        let token = to.strip_prefix("/pub/shop/#amux_token=").and_then(|t| t.strip_suffix("&state=abc")).unwrap_or_else(|| panic!("{code} {to}")).to_string();
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        assert_eq!(extract_user_jwt(d.path(), &h, "p").unwrap().sub, "squat", "one user per address");
        let person = extract_user_jwt(d.path(), &h, "p").unwrap().person.unwrap();
        assert!(person.starts_with("per_"), "{person}");
        assert_eq!(sql_params(&json!({"person_id": "per_other"}), "", &HashMap::new(), extract_user_jwt(d.path(), &h, "p").as_ref(), &Default::default(), false).0["person_id"], person);
        let bound = |c: Option<&JwtClaims>| sql_params(&json!({"global_person_id": "gpr_other"}), "", &HashMap::new(), c, &Default::default(), false).0.get("global_person_id").cloned();
        let mut mine = extract_user_jwt(d.path(), &h, "p").unwrap();
        assert_eq!(bound(Some(&mine)), Some(json!("")), "an invite alone names nobody elsewhere");
        mine.global_person = Some("gpr_me".into());
        assert_eq!(bound(Some(&mine)), Some(json!("gpr_me")));
        assert_eq!(bound(None), None, "nobody signed in, and the caller cannot say");
        assert_eq!(super::super::page_admin::live_role(d.path(), "squat", 0), None, "whoever signed up with it before is signed out");
        assert!(!verify_password("x", NO_PASSWORD));
        let me = || handle_api_request(&state, "p", d.path(), &Method::GET, "auth/me", "", &h, b"", "anonymous", "");
        assert_eq!(me().await.status(), StatusCode::OK);
        state.store.write_async(|c| { c.execute("DELETE FROM org_invites WHERE token='tok'", [])?; Ok(crate::db::WriteOutcome { applied: true, events: vec![] }) }).await.unwrap();
        assert_eq!(me().await.status(), StatusCode::UNAUTHORIZED, "the app token ends with the amux sign-in");
    }

    #[test]
    fn one_person_is_the_same_user_in_every_app() {
        let (one, two) = (page(""), page("INSERT INTO users (id, email, password_hash) VALUES ('old','a@x.io','pbkdf2$00$00');"));
        let (one, two) = (open_page_db(one.path()).unwrap(), open_page_db(two.path()).unwrap());
        assert_eq!(amux_user(&one, "per_a", "a@x.io").unwrap().unwrap().0, "per_a");
        assert_eq!(amux_user(&two, "per_a", "a@x.io").unwrap().unwrap().0, "old", "the app's data already names this id");
        assert_eq!(amux_user(&two, "per_a", "new@x.io").unwrap().unwrap().0, "old", "a new address is the same user");
        // The address is given to someone else: they get none of what was there.
        assert_eq!(amux_user(&one, "per_b", "A@x.io").unwrap().unwrap().0, "per_b");
        assert_eq!(amux_user(&one, "per_a", "a2@x.io").unwrap().unwrap().0, "per_a");
        one.execute("UPDATE users SET blocked_at = 'now' WHERE id = 'per_a'", []).unwrap();
        assert_eq!(amux_user(&one, "per_a", "a3@x.io").unwrap(), None, "blocked here, under any address");
        assert!(amux_user(&two, "per_a", "a3@x.io").unwrap().is_some(), "and only here");
    }

    #[test]
    #[allow(clippy::await_holding_lock)]
    fn an_app_hands_its_sign_in_to_amuxs_own_address() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        std::fs::write(home.path().join("server.env"), "AMUX_PUBLIC_URL=https://amux.example\n").unwrap();
        let to = |id: &str, base: &str| {
            let r = to_app_sign_in("state=a%2F..b&host=evil.example", &at_base(HeaderMap::new(), id, base));
            (r.status(), r.headers().get(header::LOCATION).map(|l| l.to_str().unwrap().to_string()).unwrap_or_default())
        };
        assert_eq!(to("", "").0, StatusCode::BAD_REQUEST, "inside amux there is nobody else to sign in");
        assert_eq!(to("shop", "/pub/shop/").1, "/app-signin/shop?state=ab");
        assert_eq!(to("shop", "https://shop.example/").1, "https://amux.example/app-signin/shop?state=ab&host=shop.example");
    }

    #[tokio::test]
    async fn guessing_one_persons_password_is_limited() {
        let d = page("");
        std::fs::write(d.path().join("routes.json"),
            r#"{"routes":[{"method":"POST","path":"/auth/login","handler":"auth","auth_required":false}]}"#).unwrap();
        let state = super::super::conversations::tests::test_state(d.path());
        let name = format!("guess-{}", ulid::Ulid::new());
        let try_as = |email: &'static str| {
            let body = json!({"email": email, "password": "wrong-one-1"}).to_string();
            let (state, name, dir) = (&state, &name, d.path());
            async move { handle_api_request(state, name, dir, &Method::POST, "auth/login", "", &HeaderMap::new(), body.as_bytes(), "anonymous", "").await.status() }
        };
        for _ in 0..SIGN_INS_PER_ADDRESS {
            assert_eq!(try_as("a@x.io").await, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(try_as("A@x.io ").await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(try_as("b@x.io").await, StatusCode::UNAUTHORIZED, "others still sign in");
    }

    #[tokio::test]
    async fn an_unsigned_caller_cannot_say_who_they_are() {
        let d = page("");
        let v = answer(handle_sql_request(d.path(), &Call { route: &sql_route("SELECT :user_id AS u"), query: "user_id=victim", path_params: &HashMap::new(), user: None, pins: &Default::default(), typed: false }, r#"{"user_id":"victim"}"#)).await;
        assert_eq!(v["data"][0]["u"], "", "{v}");
        let path = HashMap::from([("user_id".to_string(), "7".to_string())]);
        let v = answer(handle_sql_request(d.path(), &Call { route: &sql_route("SELECT :user_id AS u"), query: "", path_params: &path, user: None, pins: &Default::default(), typed: false }, r#"{"user_id":"victim"}"#)).await;
        assert_eq!(v["data"][0]["u"], "7", "a route that names it in its path: {v}");
    }

    #[test]
    fn a_public_app_may_call_its_own_api_and_other_sites_only_when_named() {
        let cfg: RoutesConfig = serde_json::from_str("{}").unwrap();
        let allow = |c: &RoutesConfig, o| cors_headers(c, Some(o)).first().map(|(_, v)| v.clone());
        assert_eq!(allow(&cfg, "null").as_deref(), Some("null"));
        assert_eq!(allow(&cfg, "https://a.test"), None);
        let named = RoutesConfig { cors_origins: vec!["https://a.test".into()], ..cfg };
        assert_eq!(allow(&named, "https://a.test").as_deref(), Some("https://a.test"));
        assert_eq!(allow(&named, "https://b.test"), None);
    }

    #[tokio::test]
    async fn a_sign_in_is_logged_without_its_password() {
        let d = page("");
        std::fs::write(d.path().join("routes.json"),
            r#"{"routes":[{"method":"POST","path":"/auth/signup","handler":"auth","auth_required":false}]}"#).unwrap();
        let state = super::super::conversations::tests::test_state(d.path());
        let r = handle_api_request(&state, "p", d.path(), &Method::POST, "auth/signup", "", &HeaderMap::new(),
            br#"{"email":"me@x.io","password":"hunter2-long","name":"Me"}"#, "owner", "").await;
        assert!(r.status().is_success(), "{}", r.status());
        let mut logged = None;
        for _ in 0..100 {
            logged = state.store.read().unwrap()
                .query_row("SELECT request_body FROM page_api_calls WHERE path='auth/signup'", [], |r| r.get::<_, String>(0)).optional().unwrap();
            if logged.is_some() { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(logged.as_deref(), Some(""), "the call is logged and its body is not");
    }

    fn plain(dir: &Path, route: &RouteSpec, body: &str, typed: bool) -> Response {
        handle_sql_request(dir, &Call { route, query: "n=3&code=007", path_params: &HashMap::new(), user: None, pins: &Default::default(), typed }, body)
    }

    #[tokio::test]
    async fn typed_values_are_an_apps_choice_and_older_apps_keep_theirs() {
        let d = page("");
        let r = sql_route("WITH x AS (SELECT 5 > :n AS more, :code AS code, :gone = '' AS empty, :gone IS NULL AS absent) SELECT * FROM x");
        let row = |v: Value| v["data"][0].clone();
        assert_eq!(row(answer(plain(d.path(), &r, "", true)).await), json!({"more": 1, "code": "007", "empty": null, "absent": 1}));
        // `:status = ''` is how an app written before this says "no filter".
        assert_eq!(row(answer(plain(d.path(), &r, "", false)).await), json!({"more": 0, "code": "007", "empty": 1, "absent": 0}));
        let b = sql_route("SELECT typeof(:a) AS a, typeof(:b) AS b, typeof(:c) AS c");
        assert_eq!(row(answer(plain(d.path(), &b, r#"{"a":1.5,"b":true,"c":null}"#, true)).await), json!({"a": "real", "b": "integer", "c": "null"}));
    }

    /// A property manager's violations board: a super opens one violation from a
    /// link, with no account, and sends a photo of the repair from a phone.
    #[tokio::test]
    async fn a_link_for_one_violation_takes_its_photo_and_opens_no_other() {
        let d = page("CREATE TABLE violations (id TEXT PRIMARY KEY, class TEXT, days INTEGER); INSERT INTO violations VALUES ('V-1','C',21),('V-2','B',90);
            CREATE TABLE photos (violation TEXT, file_id TEXT, bytes INTEGER); CREATE TABLE notes (violation TEXT, note TEXT);
            CREATE TRIGGER notes_kept BEFORE UPDATE ON notes BEGIN SELECT RAISE(ABORT, 'notes are add-only'); END;");
        std::fs::write(d.path().join("routes.json"), r#"{"typed_params":true,"routes":[
            {"method":"GET","path":"/violation","handler":"sql","sql_template":"SELECT id, class FROM violations WHERE id = :violation"},
            {"method":"GET","path":"/all","handler":"sql","sql_template":"SELECT id FROM violations"},
            {"method":"POST","path":"/note","handler":"sql","sql_template":"INSERT INTO notes SELECT id, :note FROM violations WHERE id = :violation"},
            {"method":"PUT","path":"/note","handler":"sql","sql_template":"UPDATE notes SET note = :note WHERE violation = :violation"},
            {"method":"POST","path":"/photo","handler":"upload","sql_template":"INSERT INTO photos SELECT id, :file_id, :file_bytes FROM violations WHERE id = :violation"},
            {"method":"GET","path":"/photo/:id","handler":"file"}]}"#).unwrap();
        let conn = open_page_db(d.path()).unwrap();
        let every = json!(["GET /violation", "POST /note", "PUT /note", "POST /photo", "GET /photo/:id"]).to_string();
        for (id, v) in [("one", "V-1"), ("two", "V-2"), ("gone", "V-9")] {
            insert_key(&conn, id, "super", &hash_key(&format!("pgk_{id}")), Some(&every), Some(&json!({"violation": v}).to_string()), 30).unwrap();
        }
        let state = super::super::conversations::tests::test_state(d.path());
        let ask = async |key: &str, method: Method, path: &str, query: &str, body: &[u8]| {
            let r = handle_api_request(&state, "p", d.path(), &method, path, query, &HeaderMap::new(), body, &format!("api_key:{key}"), key).await;
            let status = r.status().as_u16();
            (status, axum::body::to_bytes(r.into_body(), 1 << 24).await.unwrap().to_vec())
        };
        let read = |b: &[u8]| serde_json::from_slice::<Value>(b).unwrap();
        let (s, b) = ask("one", Method::GET, "violation", "", b"").await;
        assert_eq!((s, read(&b)["data"].clone()), (200, json!([{"id": "V-1", "class": "C"}])));
        assert_eq!(ask("one", Method::GET, "violation", "violation=V-2", b"").await.0, 403, "another record is refused");
        assert_eq!(ask("one", Method::POST, "note", "", br#"{"violation":"V-2","note":"x"}"#).await.0, 403);
        assert_eq!(ask("one", Method::GET, "all", "", b"").await.0, 403, "and so is a route the key does not name");
        assert_eq!(ask("one", Method::POST, "note", "", br#"{"note":"fixed the leak"}"#).await.0, 200);
        assert_eq!(ask("one", Method::PUT, "note", "", br#"{"note":"never happened"}"#).await.0, 400, "a note stays as written");

        let mut photo = b"\xFF\xD8\xFF\xE0".to_vec();
        photo.resize(3 * 1024 * 1024, 0x9C);
        let (s, b) = ask("one", Method::POST, "photo", "", &photo).await;
        assert_eq!(s, 201, "{}", String::from_utf8_lossy(&b));
        let id = read(&b)["id"].as_str().unwrap().to_string();
        assert!(ask("one", Method::GET, &format!("photo/{id}"), "", b"").await == (200, photo), "the bytes come back as sent");
        assert_eq!(ask("two", Method::GET, &format!("photo/{id}"), "", b"").await.0, 404, "another super's link does not see it");
        assert_eq!(ask("one", Method::POST, "photo", "", b"<svg onload=alert(1)>").await.0, 415);
        assert_eq!(ask("one", Method::POST, "note", "", b"\xFF\xD8\xFF\xE0").await.0, 415, "a photo sent to a text route is refused, not stored as nothing");
        assert_eq!(ask("gone", Method::POST, "photo", "", b"%PDF-1.7").await.0, 404);
        let kept: (i64, i64, i64) = conn.query_row("SELECT (SELECT count(*) FROM photos), (SELECT count(*) FROM _files), (SELECT bytes FROM photos)", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(kept, (1, 1, 3 * 1024 * 1024));
        assert_eq!(std::fs::read_dir(d.path().join("files")).unwrap().count(), 1, "a refused upload leaves nothing behind");
    }

    #[tokio::test]
    async fn a_public_route_has_a_limit_when_its_page_sets_none() {
        let d = page("");
        std::fs::write(d.path().join("routes.json"), r#"{"routes":[{"method":"GET","path":"/open","handler":"sql","sql_template":"SELECT 1 AS ok","auth_required":false}]}"#).unwrap();
        let state = super::super::conversations::tests::test_state(d.path());
        let ask = async |who: &str| handle_api_request(&state, "limit-test", d.path(), &Method::GET, "open", "", &HeaderMap::new(), b"", who, "").await.status().as_u16();
        for _ in 0..PUBLIC_RPM { assert!(check_rate_limit("limit-test", "anonymous", PUBLIC_RPM)); }
        assert_eq!(ask("anonymous").await, 429);
        assert_eq!(ask("owner").await, 200, "people inside amux are not counted with the public");
    }
}
