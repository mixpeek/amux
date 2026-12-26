//! /api/prefs — key/value preferences over the live `prefs` table.
//!
//! The SPA's most-referenced missing endpoint at extraction time (24 call
//! sites). Contract matches amux-server.py:67294-67313 exactly: GET with
//! ?key= returns {key, value|null}; GET bare returns the whole map as one
//! flat object; POST {key, value} upserts and echoes {ok, key, value}.

use super::AppState;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};

pub fn routes() -> Router<AppState> {
    Router::new().route("/", axum::routing::get(get_prefs).post(set_pref))
}

/// What a screen shows is each person's own: two people signed in to one server each keep their
/// layer of it (owner, 2026-12-16: one wants outcomes only, another tweaks the parts). The server's
/// own value is what everybody else sees, and what a person sees until they choose.
pub(crate) const PERSONAL: &[&str] = &["home", "tabs_shown", "view_home"];

/// What a member limited to a group or a worker may read: how the screen is laid out, and nothing
/// the owner keeps here (org.rs admits the call; this is its filter).
const LAYOUT: &[&str] = &["home", "tabs_shown", "view_home", "ui_chips", "peek_tab_layout"];

pub(crate) fn personal_key(key: &str, actor: &str) -> String {
    format!("{key}@{actor}")
}

/// Settings, "new workers start in YOLO mode": tools run without asking.
pub(crate) fn yolo_default(conn: &rusqlite::Connection) -> bool {
    conn.query_row("SELECT value FROM prefs WHERE key='yolo_default'", [], |r| r.get::<_, String>(0)).is_ok_and(|v| v.trim() == "1")
}

/// One pref as the person behind this request has it.
pub(crate) fn for_person(conn: &rusqlite::Connection, headers: &HeaderMap, key: &str) -> Option<String> {
    let get = |k: &str| conn.query_row("SELECT value FROM prefs WHERE key = ?1", [k], |r| r.get::<_, String>(0)).ok();
    super::org::local_member_actor(headers)
        .filter(|_| PERSONAL.contains(&key))
        .and_then(|a| get(&personal_key(key, a)))
        .filter(|v| !v.is_empty())
        .or_else(|| get(key))
}

#[derive(Deserialize)]
pub struct PrefsQuery {
    #[serde(default)]
    key: String,
    /// Several keys at once, comma-separated: the same flat object as the full
    /// read, holding only these. The full read was 6.5 MB on 2026-12-26 (1,962
    /// rows, most of them one per worker), and every page load made it twice to
    /// use a handful of keys.
    #[serde(default)]
    keys: String,
}

async fn get_prefs(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<PrefsQuery>) -> Response {
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response(),
    };
    let limited = super::org::local_member_scope(&headers).is_some_and(|s| !s.is_global());
    if limited && !q.key.is_empty() && !LAYOUT.contains(&q.key.as_str()) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "outside local member access scope", "resource": q.key}))).into_response();
    }
    if !q.key.is_empty() {
        let value = for_person(&conn, &headers, &q.key);
        return Json(json!({"key": q.key, "value": value})).into_response();
    }
    if !q.keys.is_empty() {
        let map: Map<String, Value> = q
            .keys
            .split(',')
            .map(str::trim)
            .filter(|k| !k.is_empty() && !k.contains("@member:") && (!limited || LAYOUT.contains(k)))
            .filter_map(|k| for_person(&conn, &headers, k).map(|v| (k.to_string(), Value::String(v))))
            .collect();
        return Json(Value::Object(map)).into_response();
    }
    let mut stmt = match conn.prepare("SELECT key, value FROM prefs") {
        Ok(s) => s,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
    let mut map = Map::new();
    if let Ok(rows) = rows {
        for row in rows.flatten() {
            // Another person's layer is theirs: a screen reads its own, under the plain names.
            if !row.0.contains("@member:") && (!limited || LAYOUT.contains(&row.0.as_str())) {
                map.insert(row.0, Value::String(row.1));
            }
        }
    }
    for key in PERSONAL {
        if let Some(v) = for_person(&conn, &headers, key) {
            map.insert((*key).into(), Value::String(v));
        }
    }
    Json(Value::Object(map)).into_response()
}

#[derive(Deserialize)]
pub struct SetPref {
    #[serde(default)]
    key: String,
    #[serde(default)]
    value: String,
}

async fn set_pref(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<SetPref>) -> Response {
    if body.key.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "key required"})),
        )
            .into_response();
    }
    // The owner's Claude profile names and hides: POST /api/usage/profiles,
    // which checks for the owner, is the one way to write them.
    if body.key == super::usage_profiles::PREF_KEY {
        tracing::warn!(measured = true, n_considered = 1, verdict = "pref_claude_profiles_refused",
            "the Claude profile choices were written as a plain preference; refused");
        return (StatusCode::FORBIDDEN, Json(json!({"code": "owner_only",
            "error": "Claude profile names and hides are set with POST /api/usage/profiles, by the owner"}))).into_response();
    }
    // A scope's connector grants live in this table, and this route asks nobody
    // who they are. /api/scope is the one way to write them.
    if body.key.starts_with("connectors:") {
        tracing::warn!(measured = true, n_considered = 1, verdict = "pref_connector_scope_refused",
            "a connector grant was written as a preference; refused");
        return (StatusCode::FORBIDDEN, Json(json!({"code": "owner_only_connectors",
            "error": "connector access is set with PUT /api/scope, by the owner"}))).into_response();
    }
    let key = match super::org::local_member_actor(&headers) {
        Some(a) if PERSONAL.contains(&body.key.as_str()) => personal_key(&body.key, a),
        _ => body.key.clone(),
    };
    let value = body.value.clone();
    let result = state
        .store
        .write_async(move |conn| {
            // Same-value upsert is a no-op: report it honestly (Invariant 37)
            // — the Python endpoint blindly rewrites, but a rev bump for an
            // unchanged pref would make every poll look like a change.
            let existing: Option<String> = conn
                .query_row("SELECT value FROM prefs WHERE key = ?1", [&key], |r| {
                    r.get(0)
                })
                .ok();
            if existing.as_deref() == Some(value.as_str()) {
                return Ok(crate::db::WriteOutcome {
                    applied: false,
                    events: vec![],
                });
            }
            conn.execute(
                "INSERT INTO prefs (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = ?2",
                rusqlite::params![key, value],
            )?;
            Ok(crate::db::WriteOutcome {
                applied: true,
                events: vec![crate::db::PendingEvent {
                    entity_type: amux_core::revision::EntityType::Other("pref".into()),
                    entity_id: key.clone(),
                    mutation: amux_core::revision::MutationKind::Updated,
                    payload: None,
                }],
            })
        })
        .await;
    match result {
        Ok(_) => Json(json!({"ok": true, "key": body.key, "value": body.value})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_connector_grant_is_not_a_preference() {
        use tower::ServiceExt;
        let app = routes().with_state(crate::api::standing_approvals::tests::test_state());
        for (key, want) in [("connectors:worker:w1", StatusCode::FORBIDDEN), ("connectors:global", StatusCode::FORBIDDEN), ("claude_profiles", StatusCode::FORBIDDEN), ("home", StatusCode::OK)] {
            let req = axum::http::Request::builder().method("POST").uri("/").header("content-type", "application/json")
                .body(axum::body::Body::from(json!({"key": key, "value": "{}"}).to_string())).unwrap();
            assert_eq!(app.clone().oneshot(req).await.unwrap().status(), want, "{key}");
        }
    }

    #[test]
    fn each_person_keeps_their_own_layer_and_everyone_else_the_servers() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE prefs (key TEXT PRIMARY KEY, value TEXT);
            INSERT INTO prefs VALUES ('home','intent'),('ui_theme','amux-light'),('home@member:b@x.io','fleet'),('ui_theme@member:b@x.io','z'),('home@member:c@x.io','');").unwrap();
        let who = |e: &str| crate::api::org::test_member_headers(e, false);
        assert_eq!(for_person(&c, &who("b@x.io"), "home").as_deref(), Some("fleet"), "their own");
        assert_eq!(for_person(&c, &who("a@x.io"), "home").as_deref(), Some("intent"), "never chose: the server's");
        assert_eq!(for_person(&c, &who("c@x.io"), "home").as_deref(), Some("intent"), "cleared: the server's again");
        assert_eq!(for_person(&c, &HeaderMap::new(), "home").as_deref(), Some("intent"));
        assert_eq!(for_person(&c, &who("b@x.io"), "ui_theme").as_deref(), Some("amux-light"), "only what a screen shows is personal");
    }
}
