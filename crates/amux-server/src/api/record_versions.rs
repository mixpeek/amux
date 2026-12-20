//! Versions of records (universal versioning, phase 3).
//!
//! A record asset (a CRM contact, account or deal, a calendar event, a
//! schedule, an outbound request, a memory, a card) has no blob in the file
//! store: its history is the state-events journal, where each change carries
//! the row as it stood after the change (`payload`) and who made it (`actor`,
//! from the interaction the write ran under). See `db::RECORD_TABLES` and
//! docs/design/universal-versioning.md.
//!
//! `GET  /api/record-versions?asset=<kind>:<id>` lists them, newest first.
//! `POST /api/record-versions/restore {asset, event}` puts the row back as
//! that event saw it. Owner only: a restore rewrites someone's record in one
//! step, and an outbound request restores its words only while it is held,
//! so a restore can never move a message past the owner's decision.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use super::AppState;
use crate::db::RECORD_TABLES;

/// The journal tag for a card is `task`; cards also send their own snapshots.
const TAGS_WITH_OWN_SNAPSHOTS: &[&str] = &["task"];

fn bad(status: StatusCode, code: &str, msg: impl Into<String>) -> Response {
    (status, Json(json!({"error": msg.into(), "code": code}))).into_response()
}

/// `crm_contact:PPL-1` into (`crm_contact`, `PPL-1`), when the kind is a
/// record asset. Outbound takes `OUT-12` or `12`.
fn parse_asset(raw: &str) -> Option<(String, String)> {
    let (kind, id) = raw.split_once(':')?;
    let (kind, mut id) = (kind.trim().to_string(), id.trim().to_string());
    let known = RECORD_TABLES.iter().any(|(t, _, _)| *t == kind) || TAGS_WITH_OWN_SNAPSHOTS.contains(&kind.as_str());
    if !known || id.is_empty() {
        return None;
    }
    if kind == "outbound" {
        id = id.trim_start_matches("OUT-").to_string();
    }
    Some((kind, id))
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/", get(list)).route("/restore", post(restore))
}

async fn list(State(state): State<AppState>, Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    let raw = q.get("asset").cloned().unwrap_or_default();
    let Some((kind, id)) = parse_asset(&raw) else {
        let kinds: Vec<&str> = RECORD_TABLES.iter().map(|(t, _, _)| *t).chain(TAGS_WITH_OWN_SNAPSHOTS.iter().copied()).collect();
        return bad(StatusCode::BAD_REQUEST, "bad_asset", format!("asset must be <kind>:<id> with kind one of {}", kinds.join(", ")));
    };
    let limit: i64 = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(200).clamp(1, 1000);
    let (k2, i2) = (kind.clone(), id.clone());
    let out = state
        .store
        .read_async(move |c| {
            let mut st = c.prepare(
                "SELECT id, rev, mutation, at, payload, actor FROM _amux_state_events
                 WHERE entity_type = ?1 AND entity_id = ?2 ORDER BY id DESC LIMIT ?3",
            )?;
            let rows = st
                .query_map(rusqlite::params![k2, i2, limit], |r| {
                    let mutation: String = r.get(2)?;
                    let payload: Option<String> = r.get(4)?;
                    Ok(json!({
                        "event": r.get::<_, i64>(0)?,
                        "rev": r.get::<_, i64>(1)?,
                        "mutation": serde_json::from_str::<Value>(&mutation).unwrap_or(Value::String(mutation)),
                        "at": r.get::<_, String>(3)?,
                        "actor": r.get::<_, Option<String>>(5)?,
                        "snapshot": payload.as_deref().and_then(|p| serde_json::from_str::<Value>(p).ok()),
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await;
    match out {
        Ok(rows) => {
            let without = rows.iter().filter(|r| r["snapshot"].is_null()).count();
            json_ok(json!({
                "asset": format!("{kind}:{id}"),
                "versions": rows,
                "measured": true,
                "n_considered": rows.len(),
                // Changes journaled before snapshots were kept, or deletes:
                // they say a change happened and cannot be restored.
                "without_snapshot": without,
            }))
        }
        Err(e) => {
            tracing::warn!(asset = %raw, error = %e, verdict = "record_versions_unread", "record history could not be read");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string(), "measured": false, "why_unmeasured": "the journal could not be read"}))).into_response()
        }
    }
}

fn json_ok(v: Value) -> Response {
    (StatusCode::OK, Json(v)).into_response()
}

/// The columns a restore may write back, for a table. Outbound restores its
/// words only; every other record restores every column it still has.
fn restorable(kind: &str, col: &str, key: &str) -> bool {
    if col == key {
        return false;
    }
    match kind {
        "outbound" => matches!(col, "body" | "context"),
        _ => true,
    }
}

async fn restore(State(state): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    if !super::standing_approvals::is_owner_request(&headers) {
        return bad(StatusCode::FORBIDDEN, "owner_only", "restoring a record is the owner's to do; edit it through its own API instead");
    }
    let raw = b.get("asset").and_then(Value::as_str).unwrap_or("").to_string();
    let Some((kind, id)) = parse_asset(&raw) else {
        return bad(StatusCode::BAD_REQUEST, "bad_asset", "asset must be <kind>:<id>");
    };
    let Some(event) = b.get("event").and_then(Value::as_i64) else {
        return bad(StatusCode::BAD_REQUEST, "missing_event", "event (the version's event id) is required");
    };
    let Some((_, table, key)) = RECORD_TABLES.iter().find(|(t, _, _)| *t == kind).copied() else {
        return bad(StatusCode::BAD_REQUEST, "not_restorable", format!("{kind} is restored through its own history"));
    };
    let (k2, i2) = (kind.clone(), id.clone());
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None::<&'static str>));
    let out_slot = slot.clone();
    let res = state
        .store
        .write_async(move |c| {
            let set = |o: &'static str| *out_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(o);
            let snap: Option<String> = rusqlite::OptionalExtension::optional(c.query_row(
                "SELECT payload FROM _amux_state_events WHERE id = ?1 AND entity_type = ?2 AND entity_id = ?3",
                rusqlite::params![event, k2, i2],
                |r| r.get(0),
            ))?
            .flatten();
            let Some(snap) = snap.and_then(|s| serde_json::from_str::<Value>(&s).ok()).and_then(|v| v.as_object().cloned()) else {
                set("no_snapshot");
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            };
            let cols: Vec<String> = c.prepare(&format!("SELECT * FROM {table} LIMIT 0"))?.column_names().map(|s| s.to_string()).collect();
            let keep: Vec<(&String, rusqlite::types::Value)> = cols
                .iter()
                .filter(|col| restorable(&k2, col, key))
                .filter_map(|col| snap.get(col.as_str()).map(|v| (col, to_sql(v))))
                .collect();
            let exists: bool = c.query_row(&format!("SELECT COUNT(*) FROM {table} WHERE {key} = ?1"), [&i2], |r| r.get::<_, i64>(0))? > 0;
            let n = if exists {
                if keep.is_empty() {
                    0
                } else {
                    let sets: Vec<String> = keep.iter().enumerate().map(|(i, (col, _))| format!("\"{col}\" = ?{}", i + 2)).collect();
                    let guard = if k2 == "outbound" { " AND state = 'held'" } else { "" };
                    let sql = format!("UPDATE {table} SET {} WHERE {key} = ?1{guard}", sets.join(", "));
                    let mut vals: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(i2.clone())];
                    vals.extend(keep.iter().map(|(_, v)| v.clone()));
                    c.execute(&sql, rusqlite::params_from_iter(vals))?
                }
            } else if k2 == "outbound" {
                0
            } else {
                // A deleted record comes back with every column it had.
                let names: Vec<String> = std::iter::once(format!("\"{key}\"")).chain(keep.iter().map(|(col, _)| format!("\"{col}\""))).collect();
                let marks: Vec<String> = (1..=names.len()).map(|i| format!("?{i}")).collect();
                let sql = format!("INSERT INTO {table} ({}) VALUES ({})", names.join(", "), marks.join(", "));
                let mut vals: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(i2.clone())];
                vals.extend(keep.iter().map(|(_, v)| v.clone()));
                c.execute(&sql, rusqlite::params_from_iter(vals))?
            };
            set(if n > 0 { if exists { "restored" } else { "recreated" } } else { "not_applied" });
            let ev = crate::db::PendingEvent {
                entity_type: match k2.as_str() {
                    "memory" => amux_core::revision::EntityType::Memory,
                    "schedule" => amux_core::revision::EntityType::Schedule,
                    other => amux_core::revision::EntityType::Other(other.to_string()),
                },
                entity_id: i2.clone(),
                mutation: if exists { amux_core::revision::MutationKind::Updated } else { amux_core::revision::MutationKind::Created },
                payload: None,
            };
            Ok(crate::db::WriteOutcome { applied: n > 0, events: if n > 0 { vec![ev] } else { vec![] } })
        })
        .await;
    let outcome = slot.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or("failed");
    let who = super::versions::actor(&headers);
    match res {
        Ok(r) => {
            tracing::info!(asset = %raw, event, outcome, by = %who, verdict = "record_restored", "a record was put back to an earlier version");
            let code = if r.applied { StatusCode::OK } else { StatusCode::CONFLICT };
            let why = match outcome {
                "no_snapshot" => "that version kept no snapshot (a delete, or a change journaled before snapshots were kept)",
                "not_applied" if kind == "outbound" => "an outbound request's words can be restored only while it is held",
                "not_applied" => "nothing to write back",
                _ => "",
            };
            (code, Json(json!({"ok": r.applied, "asset": format!("{kind}:{id}"), "event": event, "outcome": outcome, "why": why}))).into_response()
        }
        Err(e) => {
            tracing::warn!(asset = %raw, event, error = %e, verdict = "record_restore_failed", "a record restore failed");
            bad(StatusCode::INTERNAL_SERVER_ERROR, "restore_failed", e.to_string())
        }
    }
}

fn to_sql(v: &Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as S;
    match v {
        Value::Null => S::Null,
        Value::Bool(b) => S::Integer(*b as i64),
        Value::Number(n) => n.as_i64().map(S::Integer).or_else(|| n.as_f64().map(S::Real)).unwrap_or(S::Null),
        Value::String(s) => S::Text(s.clone()),
        other => S::Text(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_asset_names_a_record_kind_and_an_id() {
        assert_eq!(parse_asset("crm_contact:PPL-1"), Some(("crm_contact".into(), "PPL-1".into())));
        assert_eq!(parse_asset("outbound:OUT-12"), Some(("outbound".into(), "12".into())));
        assert_eq!(parse_asset("task:AMUX-1").map(|a| a.0), Some("task".into()));
        assert_eq!(parse_asset("file:/etc/hosts"), None, "files have their own history");
        assert_eq!(parse_asset("crm_contact:"), None);
        assert_eq!(parse_asset("sqlite_master:x"), None, "only listed tables");
    }

    #[test]
    fn an_outbound_restore_writes_its_words_and_never_its_state() {
        assert!(restorable("outbound", "body", "id"));
        assert!(!restorable("outbound", "state", "id"));
        assert!(!restorable("outbound", "decided_by", "id"));
        assert!(restorable("crm_contact", "email", "id"));
        assert!(!restorable("crm_contact", "id", "id"));
    }

    #[test]
    fn a_journaled_change_carries_the_row_after_it_and_who_made_it() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE crm_contacts (id TEXT PRIMARY KEY, name TEXT NOT NULL, email TEXT, score REAL);
             INSERT INTO crm_contacts VALUES ('PPL-1', 'Ada', 'a@x.io', 1.5);",
        )
        .unwrap();
        let snap = crate::db::record_snapshot(&c, "crm_contact", "PPL-1").unwrap();
        assert_eq!(snap, json!({"id": "PPL-1", "name": "Ada", "email": "a@x.io", "score": 1.5}));
        assert!(crate::db::record_snapshot(&c, "crm_contact", "PPL-2").is_none(), "a gone row has no snapshot");
        assert!(crate::db::record_snapshot(&c, "clipboard", "x").is_none(), "not a record asset");
    }
}
