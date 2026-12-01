//! /api/clipboard: the owner's clipboard history (MSG-122477). The watcher
//! that fills it is `runtime_jobs::clipboard`.
//!
//! - `GET /api/clipboard?q=&limit=` lists items, pinned first, then newest
//!   copied first, with the watcher's status beside them.
//! - `POST /api/clipboard/{id}/copy` puts that item back on this machine's
//!   clipboard (it then moves to the top).
//! - `POST /api/clipboard/{id}/pin {pinned}` keeps an item past the trim.
//! - `DELETE /api/clipboard/{id}` forgets one item; `DELETE /api/clipboard`
//!   forgets every unpinned item.

use super::AppState;
use crate::runtime_jobs::clipboard as watcher;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", axum::routing::get(list).delete(clear))
        .route("/{id}", axum::routing::delete(forget))
        .route("/{id}/copy", axum::routing::post(copy))
        .route("/{id}/pin", axum::routing::post(pin))
}

#[derive(Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    limit: Option<i64>,
}

fn err(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({"error": msg.into()}))).into_response()
}

fn changed() -> Vec<crate::db::PendingEvent> {
    vec![crate::db::PendingEvent {
        entity_type: amux_core::revision::EntityType::Other("clipboard".into()),
        entity_id: "history".into(),
        mutation: amux_core::revision::MutationKind::Updated,
        payload: None,
    }]
}

async fn list(State(state): State<AppState>, Query(q): Query<ListQuery>) -> Response {
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    };
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM clipboard_history", [], |r| r.get(0))
        .unwrap_or(0);
    let like = format!("%{}%", q.q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
    let mut stmt = match conn.prepare(
        "SELECT id, text, chars, source_app, first_copied_at, last_copied_at, copies, pinned
         FROM clipboard_history WHERE (?1 = '' OR text LIKE ?2 ESCAPE '\\')
         ORDER BY pinned DESC, last_copied_at DESC, id DESC LIMIT ?3",
    ) {
        Ok(s) => s,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let items: Vec<Value> = stmt
        .query_map(rusqlite::params![q.q, like, limit], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "text": r.get::<_, String>(1)?,
                "chars": r.get::<_, i64>(2)?,
                "source_app": r.get::<_, Option<String>>(3)?,
                "first_copied_at": r.get::<_, i64>(4)?,
                "last_copied_at": r.get::<_, i64>(5)?,
                "copies": r.get::<_, i64>(6)?,
                "pinned": r.get::<_, i64>(7)? != 0,
            }))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    let status = watcher::status();
    Json(json!({
        "items": items,
        "total": total,
        "measured": status.watching,
        "n_considered": total,
        "why_unmeasured": status.why_not_watching,
        "watcher": status,
    }))
    .into_response()
}

fn item_text(state: &AppState, id: i64) -> Result<String, Box<Response>> {
    let conn = state.store.read().map_err(|e| Box::new(err(StatusCode::SERVICE_UNAVAILABLE, e.to_string())))?;
    conn.query_row("SELECT text FROM clipboard_history WHERE id = ?1", [id], |r| r.get(0))
        .map_err(|_| Box::new(err(StatusCode::NOT_FOUND, format!("no clipboard item {id}"))))
}

async fn copy(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let text = match item_text(&state, id) {
        Ok(t) => t,
        Err(r) => return *r,
    };
    match watcher::copy_to_clipboard(&text).await {
        Ok(()) => {
            tracing::info!(target: "amux::clipboard", "verdict=clipboard_item_copied id={id} chars={}", text.chars().count());
            Json(json!({"ok": true, "id": id})).into_response()
        }
        Err(e) => err(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

#[derive(Deserialize)]
pub struct PinBody {
    #[serde(default = "yes")]
    pinned: bool,
}
fn yes() -> bool {
    true
}

async fn pin(State(state): State<AppState>, Path(id): Path<i64>, body: Option<Json<PinBody>>) -> Response {
    let pinned = body.map(|b| b.0.pinned).unwrap_or(true);
    let res = state
        .store
        .write_async(move |conn| {
            let n = conn.execute("UPDATE clipboard_history SET pinned = ?2 WHERE id = ?1", rusqlite::params![id, pinned as i64])?;
            Ok(crate::db::WriteOutcome { applied: n > 0, events: if n > 0 { changed() } else { vec![] } })
        })
        .await;
    match res {
        Ok(o) if o.applied => Json(json!({"ok": true, "id": id, "pinned": pinned})).into_response(),
        Ok(_) => err(StatusCode::NOT_FOUND, format!("no clipboard item {id}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn forget(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let res = state
        .store
        .write_async(move |conn| {
            let n = conn.execute("DELETE FROM clipboard_history WHERE id = ?1", [id])?;
            Ok(crate::db::WriteOutcome { applied: n > 0, events: if n > 0 { changed() } else { vec![] } })
        })
        .await;
    match res {
        Ok(o) if o.applied => Json(json!({"ok": true, "id": id})).into_response(),
        Ok(_) => err(StatusCode::NOT_FOUND, format!("no clipboard item {id}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn clear(State(state): State<AppState>) -> Response {
    let res = state
        .store
        .write_async(move |conn| {
            let n = conn.execute("DELETE FROM clipboard_history WHERE pinned = 0", [])?;
            Ok(crate::db::WriteOutcome { applied: n > 0, events: if n > 0 { changed() } else { vec![] } })
        })
        .await;
    match res {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use std::sync::Arc;
    use tower::ServiceExt;

    fn state() -> AppState {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("clipboard-test.db")).unwrap();
        crate::test_tempdirs::keep(dir);
        AppState {
            store: Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        if body.is_some() {
            req = req.header("content-type", "application/json");
        }
        let req = req.body(body.map(|b| Body::from(b.to_string())).unwrap_or_else(Body::empty)).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let code = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    fn texts(v: &Value) -> Vec<String> {
        v["items"].as_array().unwrap().iter().map(|i| i["text"].as_str().unwrap().to_string()).collect()
    }

    #[tokio::test]
    async fn list_search_pin_forget_and_clear() {
        let st = state();
        st.store
            .write_async(|conn| {
                watcher::record(conn, "first thing", Some("Safari"), 100, 10)?;
                watcher::record(conn, "second 100% thing", None, 200, 10)?;
                watcher::record(conn, "third", None, 300, 10)?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .await
            .unwrap();
        let app = Router::new().nest("/api/clipboard", routes()).with_state(st);

        let (code, v) = call(&app, "GET", "/api/clipboard", None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(texts(&v), vec!["third", "second 100% thing", "first thing"]);
        assert_eq!(v["total"], 3);
        assert!(v.get("measured").is_some() && v.get("why_unmeasured").is_some(), "{v}");

        // A search is literal: % matches only a real percent sign.
        let (_, v) = call(&app, "GET", "/api/clipboard?q=%25", None).await;
        assert_eq!(texts(&v), vec!["second 100% thing"]);

        let (code, _) = call(&app, "POST", "/api/clipboard/1/pin", Some(json!({"pinned": true}))).await;
        assert_eq!(code, StatusCode::OK);
        let (_, v) = call(&app, "GET", "/api/clipboard", None).await;
        assert_eq!(texts(&v)[0], "first thing", "a pinned item lists first");

        let (code, _) = call(&app, "DELETE", "/api/clipboard/3", None).await;
        assert_eq!(code, StatusCode::OK);
        let (code, _) = call(&app, "DELETE", "/api/clipboard/3", None).await;
        assert_eq!(code, StatusCode::NOT_FOUND);

        let (code, _) = call(&app, "DELETE", "/api/clipboard", None).await;
        assert_eq!(code, StatusCode::OK);
        let (_, v) = call(&app, "GET", "/api/clipboard", None).await;
        assert_eq!(texts(&v), vec!["first thing"], "clearing keeps pinned items");
    }
}
