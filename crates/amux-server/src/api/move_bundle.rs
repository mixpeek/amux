//! `GET /api/move/export` · `POST /api/move/import`: the move bundle
//! (docs/design/cloud-self-service.md section 7.1).
//!
//! One JSON document carries a whole amux server from one place to another:
//! local to Cloud, Cloud to local, Cloud to Cloud. It holds the declarative
//! config (`/api/config/export`, unchanged) plus the user's data from an
//! explicit table ALLOWLIST.
//!
//! # Never a raw database copy
//!
//! `amux.db` also holds secrets: ChatGPT OAuth tokens, share, member and
//! invite tokens, connector state. So the bundle names the tables it carries,
//! and the importer refuses any table not on [`ALLOWLIST`]. The unit test
//! `allowlist_carries_no_secret_shaped_table_or_column` fails if a table whose
//! name or columns look like a secret is ever added.
//!
//! # Import only adds
//!
//! Rows merge by primary key (or a natural key for tables whose integer id is
//! local to one server). A row that already exists is left alone, never
//! overwritten; nothing is deleted. All rows go in one transaction, so a
//! failure leaves the target untouched. Then config goes through the existing
//! config-apply path, which DECLARES workers and starts none.
//!
//! Dry run is the default (`?dry_run=1`); it reports per-table new/existing
//! counts and the config diff apply would make. Only the host owner may move a
//! server: org members are refused by `org::authorize_local_member_request`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use rusqlite::types::Value as SqlValue;
use serde_json::{json, Map, Value};

use super::AppState;

pub const FORMAT: &str = "amuxmove";
pub const VERSION: i64 = 1;

/// One table the bundle may carry.
pub struct MoveTable {
    pub name: &'static str,
    /// Columns that identify a row across servers. A row whose key already
    /// exists on the target is skipped.
    pub key: &'static [&'static str],
    /// Columns exported but not inserted: an AUTOINCREMENT id means nothing
    /// on another server, so those tables merge on a natural key instead.
    pub drop_on_import: &'static [&'static str],
}

/// User data that moves. Parents come before children (issue_tags after
/// issues), so foreign keys resolve inside the one import transaction.
///
/// Deliberately absent: everything holding a credential (`chatgpt_oauth_*`,
/// `share_tokens`, `org_invites`, `org_members`, `push_subscriptions`,
/// `email_accounts`, `telegram_*`), per-machine runtime state (`_amux_workers`,
/// `_amux_sessions`, leases, request logs, host metrics) and the CDC log
/// `board_change_log`, whose rows the target writes itself on insert.
/// Largest bundle `/api/move/import` accepts, on the wire and after gzip is undone.
pub const MAX_IMPORT_BYTES: usize = 1024 * 1024 * 1024;

/// The request body as JSON, gunzipped first when `Content-Encoding: gzip`.
fn bundle_json(headers: &HeaderMap, body: &[u8]) -> Result<Value, String> {
    let gz = headers
        .get(axum::http::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("gzip"));
    if !gz {
        return serde_json::from_slice(body).map_err(|e| format!("bundle is not valid JSON: {e}"));
    }
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(body)
        .take(MAX_IMPORT_BYTES as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("bundle is not valid gzip: {e}"))?;
    if out.len() > MAX_IMPORT_BYTES {
        return Err(format!("bundle is larger than {} MB once decompressed", MAX_IMPORT_BYTES >> 20));
    }
    serde_json::from_slice(&out).map_err(|e| format!("bundle is not valid JSON: {e}"))
}

pub const ALLOWLIST: &[MoveTable] = &[
    // Board cards. Each card's history travels in its own `log` column.
    MoveTable { name: "issues", key: &["id"], drop_on_import: &[] },
    MoveTable { name: "issue_tags", key: &["issue_id", "tag"], drop_on_import: &[] },
    MoveTable { name: "issue_files", key: &["issue_id", "path"], drop_on_import: &[] },
    MoveTable { name: "schedules", key: &["id"], drop_on_import: &[] },
    MoveTable { name: "_amux_memories", key: &["id"], drop_on_import: &[] },
    MoveTable { name: "crm_contacts", key: &["id"], drop_on_import: &[] },
    MoveTable { name: "crm_tags", key: &["contact_id", "tag"], drop_on_import: &[] },
    MoveTable { name: "crm_interactions", key: &["id"], drop_on_import: &[] },
    MoveTable { name: "skills", key: &["name"], drop_on_import: &[] },
    MoveTable { name: "cal_events", key: &["id"], drop_on_import: &[] },
    MoveTable { name: "journal_entries", key: &["id"], drop_on_import: &[] },
    // Messages tab posts: integer id is local, so merge on who/where/when.
    MoveTable {
        name: "conversation_posts",
        key: &["conv", "author_key", "ts"],
        drop_on_import: &["id"],
    },
];

fn allowlisted(name: &str) -> Option<&'static MoveTable> {
    ALLOWLIST.iter().find(|t| t.name == name)
}

fn err(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "ok": false, "error": msg.into() })))
}

/// Highest applied migration: the schema this server's rows are shaped by.
fn schema_version(conn: &rusqlite::Connection) -> i64 {
    conn.query_row("SELECT COALESCE(MAX(version), 0) FROM _amux_migrations", [], |r| r.get(0))
        .unwrap_or(0)
}

fn table_columns(conn: &rusqlite::Connection, table: &str) -> Vec<String> {
    let Ok(mut st) = conn.prepare(&format!("PRAGMA table_info(\"{table}\")")) else {
        return Vec::new();
    };
    st.query_map([], |r| r.get::<_, String>(1))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

fn sql_to_json(v: SqlValue) -> Value {
    match v {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(i) => json!(i),
        SqlValue::Real(f) => json!(f),
        SqlValue::Text(s) => json!(s),
        SqlValue::Blob(b) => json!({ "$blob_hex": hex::encode(b) }),
    }
}

fn json_to_sql(v: &Value) -> SqlValue {
    match v {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::Number(n) => match n.as_i64() {
            Some(i) => SqlValue::Integer(i),
            None => SqlValue::Real(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => SqlValue::Text(s.clone()),
        Value::Object(m) if m.len() == 1 && m.contains_key("$blob_hex") => m["$blob_hex"]
            .as_str()
            .and_then(|h| hex::decode(h).ok())
            .map(SqlValue::Blob)
            .unwrap_or(SqlValue::Null),
        other => SqlValue::Text(other.to_string()),
    }
}

fn dump_table(conn: &rusqlite::Connection, table: &str) -> Result<Vec<Value>, String> {
    dump_rows(conn, table, None)
}

/// Every row of `table`, or only those matching `filter` (a WHERE clause whose
/// one parameter `?1` is the given value).
fn dump_rows(conn: &rusqlite::Connection, table: &str, filter: Option<(&str, &str)>) -> Result<Vec<Value>, String> {
    let cols = table_columns(conn, table);
    if cols.is_empty() {
        return Ok(Vec::new()); // table absent on this schema: nothing to carry
    }
    let (where_sql, params): (String, Vec<&str>) = match filter {
        Some((w, p)) => (format!(" WHERE {w}"), vec![p]),
        None => (String::new(), vec![]),
    };
    let mut st = conn
        .prepare(&format!("SELECT * FROM \"{table}\"{where_sql}"))
        .map_err(|e| format!("{table}: {e}"))?;
    let rows = st
        .query_map(rusqlite::params_from_iter(params), |r| {
            let mut m = Map::new();
            for (i, c) in cols.iter().enumerate() {
                m.insert(c.clone(), sql_to_json(r.get::<_, SqlValue>(i)?));
            }
            Ok(Value::Object(m))
        })
        .map_err(|e| format!("{table}: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| format!("{table}: {e}"))
}

#[derive(serde::Deserialize, Default)]
pub struct ExportQuery {
    /// Export one worker instead of the whole server (see [`export_worker`]).
    pub worker: Option<String>,
}

/// The whole server as one document, or one worker with `?worker=<name>`.
pub async fn export(State(state): State<AppState>, Query(q): Query<ExportQuery>) -> (StatusCode, Json<Value>) {
    if let Some(name) = q.worker.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
        return export_worker(&state, name);
    }
    let config = match super::config_iac::export_doc(&state) {
        Ok(c) => c,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store unreadable: {e}")),
    };
    let mut tables = Map::new();
    let mut counts = Map::new();
    for t in ALLOWLIST {
        match dump_table(&conn, t.name) {
            Ok(rows) => {
                counts.insert(t.name.into(), json!(rows.len()));
                tables.insert(t.name.into(), Value::Array(rows));
            }
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
        }
    }
    let schema = schema_version(&conn);
    let total: u64 = counts.values().filter_map(Value::as_u64).sum();
    tracing::info!(verdict = "move_export", schema_version = schema, rows = total,
        tables = %serde_json::to_string(&counts).unwrap_or_default(), "move bundle exported");
    (
        StatusCode::OK,
        Json(json!({
            "format": FORMAT,
            "version": VERSION,
            "schema_version": schema,
            "source_commit": crate::activation::served().short,
            "created_at": chrono::Utc::now().to_rfc3339(),
            "counts": counts,
            "config": config,
            "tables": tables,
        })),
    )
}

#[derive(serde::Deserialize, Default)]
pub struct ImportQuery {
    /// Default true: an import that has not been asked to apply only reports.
    pub dry_run: Option<String>,
    /// Worker bundles only: the worker's directory on THIS host, used when the
    /// source's CC_DIR does not exist here (a Linux path arriving on a Mac).
    pub dir: Option<String>,
}

/// A table's plan: which rows are new on the target, which already exist.
struct TablePlan {
    name: &'static str,
    columns: Vec<String>,
    new_rows: Vec<Vec<SqlValue>>,
    existing: usize,
    skipped: Vec<Value>,
}

/// Validate the bundle's shape against this server. Errors here refuse the
/// whole import: a bundle we do not understand must not be half-applied.
fn validate(bundle: &Value, target_schema: i64) -> Result<&Map<String, Value>, String> {
    if bundle.get("format").and_then(Value::as_str) != Some(FORMAT) {
        return Err(format!("not a move bundle: format must be \"{FORMAT}\""));
    }
    let version = bundle.get("version").and_then(Value::as_i64);
    if version != Some(VERSION) {
        return Err(format!(
            "unsupported bundle version {}: this server reads version {VERSION}",
            version.map(|v| v.to_string()).unwrap_or_else(|| "(missing)".into())
        ));
    }
    let Some(source_schema) = bundle.get("schema_version").and_then(Value::as_i64) else {
        return Err("bundle has no schema_version".into());
    };
    if source_schema > target_schema {
        return Err(format!(
            "bundle schema {source_schema} is newer than this server's {target_schema}: \
             update this amux first, then import"
        ));
    }
    static EMPTY: OnceLock<Map<String, Value>> = OnceLock::new();
    let tables = match bundle.get("tables") {
        None | Some(Value::Null) => EMPTY.get_or_init(Map::new),
        Some(Value::Object(m)) => m,
        Some(_) => return Err("tables must be an object of table -> rows".into()),
    };
    let unknown: Vec<&String> = tables.keys().filter(|k| allowlisted(k).is_none()).collect();
    if !unknown.is_empty() {
        return Err(format!(
            "refusing tables not on the move allowlist: {}",
            unknown.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(tables)
}

fn plan(conn: &rusqlite::Connection, tables: &Map<String, Value>) -> Result<Vec<TablePlan>, String> {
    let mut plans = Vec::new();
    for t in ALLOWLIST {
        let Some(rows) = tables.get(t.name) else { continue };
        let Some(rows) = rows.as_array() else {
            return Err(format!("{}: rows must be an array", t.name));
        };
        let target_cols = table_columns(conn, t.name);
        let mut p = TablePlan {
            name: t.name,
            columns: Vec::new(),
            new_rows: Vec::new(),
            existing: 0,
            skipped: Vec::new(),
        };
        if target_cols.is_empty() {
            p.skipped.push(json!({"rows": rows.len(), "reason": "table does not exist on this server"}));
            plans.push(p);
            continue;
        }
        let where_sql = t
            .key
            .iter()
            .enumerate()
            .map(|(i, k)| format!("\"{k}\" IS ?{}", i + 1))
            .collect::<Vec<_>>()
            .join(" AND ");
        let mut exists = conn
            .prepare(&format!("SELECT 1 FROM \"{}\" WHERE {where_sql} LIMIT 1", t.name))
            .map_err(|e| format!("{}: {e}", t.name))?;
        let mut seen: HashSet<String> = HashSet::new();
        // The insert column list: every target column the bundle can fill.
        // Columns the source lacks (an older schema) take the target default.
        let mut cols_union: Vec<String> = Vec::new();
        let mut staged: Vec<Map<String, Value>> = Vec::new();
        for row in rows {
            let Some(obj) = row.as_object() else {
                p.skipped.push(json!({"row": row, "reason": "row is not an object"}));
                continue;
            };
            let mut obj = obj.clone();
            for d in t.drop_on_import {
                obj.remove(*d);
            }
            if let Some(bad) = obj.keys().find(|c| !target_cols.contains(c)) {
                return Err(format!(
                    "{}: column '{bad}' does not exist on this server (bundle schema differs)",
                    t.name
                ));
            }
            // Schedules arrive PAUSED. The source keeps firing until its owner
            // turns it off, so an enabled copy here double-fires every one,
            // and a tmux schedule's worker does not exist on this host yet.
            if t.name == "schedules" && target_cols.iter().any(|c| c == "enabled") {
                obj.insert("enabled".into(), json!(0));
            }
            if t.key.iter().any(|k| obj.get(*k).is_none_or(Value::is_null)) {
                p.skipped.push(json!({"row": row, "reason": format!("missing key {:?}", t.key)}));
                continue;
            }
            let key_vals: Vec<SqlValue> = t.key.iter().map(|k| json_to_sql(&obj[*k])).collect();
            let fingerprint = Value::Array(t.key.iter().map(|k| obj[*k].clone()).collect()).to_string();
            if !seen.insert(fingerprint) {
                p.skipped.push(json!({"key": t.key.iter().map(|k| obj[*k].clone()).collect::<Vec<_>>(),
                    "reason": "duplicate key inside the bundle"}));
                continue;
            }
            let found = exists
                .exists(rusqlite::params_from_iter(key_vals.iter()))
                .map_err(|e| format!("{}: {e}", t.name))?;
            if found {
                p.existing += 1;
                continue;
            }
            for c in obj.keys() {
                if !cols_union.contains(c) {
                    cols_union.push(c.clone());
                }
            }
            staged.push(obj);
        }
        p.new_rows = staged
            .iter()
            .map(|o| {
                cols_union
                    .iter()
                    .map(|c| o.get(c).map(json_to_sql).unwrap_or(SqlValue::Null))
                    .collect()
            })
            .collect();
        p.columns = cols_union;
        plans.push(p);
    }
    Ok(plans)
}

/// Insert every planned row. Called inside the writer's transaction, so an
/// error rolls all of it back. A row that collides with a DIFFERENT unique
/// key on the target (a memory with the same scope and name under another
/// id) is left out and reported, never overwritten: the plan moves it from
/// `new` to `skipped`.
fn insert_all(conn: &rusqlite::Connection, plans: &mut [TablePlan]) -> rusqlite::Result<()> {
    for p in plans.iter_mut() {
        let mut kept: Vec<Vec<SqlValue>> = Vec::new();
        if p.new_rows.is_empty() {
            continue;
        }
        // A column absent from some rows would insert NULL over a NOT NULL
        // default; bind only the columns each row actually carries.
        for row in std::mem::take(&mut p.new_rows) {
            let (cols, vals): (Vec<&String>, Vec<&SqlValue>) = p
                .columns
                .iter()
                .zip(row.iter())
                .filter(|(_, v)| !matches!(v, SqlValue::Null))
                .unzip();
            let sql = format!(
                "INSERT INTO \"{}\" ({}) VALUES ({}) ON CONFLICT DO NOTHING",
                p.name,
                cols.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(", "),
                (1..=cols.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ")
            );
            let n = conn.execute(&sql, rusqlite::params_from_iter(vals))?;
            if n == 0 {
                let key: Vec<Value> = p
                    .columns
                    .iter()
                    .zip(row.iter())
                    .filter(|(c, _)| ["id", "name"].contains(&c.as_str()))
                    .map(|(_, v)| sql_to_json(v.clone()))
                    .collect();
                p.skipped.push(json!({"key": key,
                    "reason": "conflicts with a different existing row (unique constraint); left as is"}));
            } else {
                kept.push(row);
            }
        }
        p.new_rows = kept;
    }
    // Imported card and schedule ids (AMUX-123, SCHED-9) must never be
    // minted again here: lift each prefix's counter past the highest one.
    for p in plans.iter().filter(|p| p.name == "issues" || p.name == "schedules") {
        let Some(idx) = p.columns.iter().position(|c| c == "id") else { continue };
        for row in &p.new_rows {
            let SqlValue::Text(id) = &row[idx] else { continue };
            let Some((prefix, n)) = id.rsplit_once('-') else { continue };
            let Ok(n) = n.parse::<i64>() else { continue };
            conn.execute(
                "INSERT INTO issue_counters (prefix, next_n) VALUES (?1, ?2) \
                 ON CONFLICT(prefix) DO UPDATE SET next_n = MAX(next_n, excluded.next_n)",
                rusqlite::params![prefix, n + 1],
            )?;
        }
    }
    Ok(())
}

const SCHEDULES_NOTE: &str = "Imported schedules arrive paused so they do not fire twice. \
Turn them off where they came from, then enable them here (Schedules tab).";

fn table_report(plans: &[TablePlan]) -> Map<String, Value> {
    plans
        .iter()
        .map(|p| {
            let mut v = json!({"new": p.new_rows.len(), "existing": p.existing});
            if !p.skipped.is_empty() {
                v["skipped"] = json!(p.skipped);
            }
            (p.name.to_string(), v)
        })
        .collect()
}

/// Dry run (default) or apply a move bundle.
pub async fn import(
    State(state): State<AppState>,
    Query(q): Query<ImportQuery>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> (StatusCode, Json<Value>) {
    let bundle = match bundle_json(&headers, &body) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(verdict = "move_import_refused", reason = %e, "move import refused");
            return err(StatusCode::BAD_REQUEST, e);
        }
    };
    drop(body);
    let worker = match worker_of(&bundle) {
        Ok(w) => w.cloned(),
        Err(e) => {
            tracing::warn!(verdict = "move_import_refused", reason = %e, "move import refused");
            return err(StatusCode::BAD_REQUEST, e);
        }
    };
    let worker_name = worker.as_ref().and_then(|w| w["name"].as_str()).map(String::from);
    let dry_run = !matches!(q.dry_run.as_deref(), Some("0" | "false" | "no"));
    if !dry_run {
        let refusal = match &worker_name {
            Some(name) => worker_write_refusal(&headers, name),
            None => super::config_iac::agent_write_refusal(&headers, "import a move bundle"),
        };
        if let Some(e) = refusal {
            tracing::warn!(verdict = "move_import_refused", reason = "agent_session",
                worker = worker_name.as_deref().unwrap_or(""), "move import refused");
            return err(StatusCode::FORBIDDEN, e);
        }
    }
    let (target_schema, plans) = {
        let conn = match state.store.read() {
            Ok(c) => c,
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store unreadable: {e}")),
        };
        let target_schema = schema_version(&conn);
        let tables = match validate(&bundle, target_schema)
            .and_then(|t| worker_name.as_deref().map_or(Ok(()), |n| worker_rows_ok(t, n)).map(|_| t))
        {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(verdict = "move_import_refused", reason = %e, "move import refused");
                return err(StatusCode::BAD_REQUEST, e);
            }
        };
        match plan(&conn, tables) {
            Ok(p) => (target_schema, p),
            Err(e) => {
                tracing::warn!(verdict = "move_import_refused", reason = %e, "move import refused");
                return err(StatusCode::BAD_REQUEST, e);
            }
        }
    };
    let config = bundle.get("config").filter(|c| c.is_object());
    let home = super::session_verbs::home();
    let worker_plan = worker.as_ref().map(|w| {
        let actor = headers.get("x-amux-session").and_then(|v| v.to_str().ok()).unwrap_or("");
        let stamp = format!(
            "imported from {} ({}) by amux import, {}",
            bundle["source_host"].as_str().unwrap_or("another server"),
            bundle["created_at"].as_str().unwrap_or("unknown time"),
            chrono::Utc::now().format("%Y-%m-%d"),
        );
        plan_worker(&home, w, &stamp, !actor.is_empty(), q.dir.as_deref().filter(|d| !d.trim().is_empty()))
    });
    let new_total: usize = plans.iter().map(|p| p.new_rows.len()).sum();
    let existing_total: usize = plans.iter().map(|p| p.existing).sum();

    if dry_run {
        let config_report = match config {
            Some(c) => super::config_iac::apply_doc(&state, c, true).await.1,
            None => json!({"summary": "bundle carries no config"}),
        };
        tracing::info!(verdict = "move_import_dry_run", new = new_total, existing = existing_total,
            worker = worker_name.as_deref().unwrap_or(""), "move bundle dry run");
        let mut out = json!({
            "ok": true,
            "dry_run": true,
            "schema_version": target_schema,
            "tables": table_report(&plans),
            "config": config_report,
            "summary": format!("{new_total} rows would be imported, {existing_total} already here"),
            "note": SCHEDULES_NOTE,
        });
        if let Some(wp) = &worker_plan {
            out["worker"] = wp.report.clone();
        }
        return (StatusCode::OK, Json(out));
    }

    // Plan again inside the write so a row added between the dry run above and
    // this transaction is still treated as existing, never duplicated.
    let tables = validate(&bundle, target_schema).cloned().unwrap_or_default();
    let applied: Arc<Mutex<Option<Map<String, Value>>>> = Arc::new(Mutex::new(None));
    let out = applied.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let mut plans = plan(conn, &tables).map_err(|e| {
                rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(e)))
            })?;
            insert_all(conn, &mut plans)?;
            *out.lock().unwrap() = Some(table_report(&plans));
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    if let Err(e) = res {
        tracing::warn!(verdict = "move_import_failed", error = %e,
            "move import rolled back; nothing was written");
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("import rolled back, nothing was written: {e}"),
        );
    }
    let report = applied.lock().unwrap().take().unwrap_or_default();
    let imported: u64 = report.values().filter_map(|v| v["new"].as_u64()).sum();
    let existing: u64 = report.values().filter_map(|v| v["existing"].as_u64()).sum();
    let (config_ok, config_report) = match config {
        Some(c) => super::config_iac::apply_doc(&state, c, false).await,
        None => (true, json!({"summary": "bundle carries no config"})),
    };
    // A worker bundle's files go after the rows commit: a rolled-back import
    // must not leave a memory or env file behind.
    let mut worker_ok = true;
    let worker_report = match &worker_plan {
        None => Value::Null,
        Some(wp) => {
            let errors = apply_worker_files(&home, wp);
            worker_ok = errors.is_empty();
            let mut r = wp.report.clone();
            r["errors"] = json!(errors);
            r["goal"] = match &wp.goal {
                Some(g) => apply_worker_goal(&state, &wp.name, g).await,
                None => Value::Null,
            };
            tracing::warn!(verdict = "move_worker_import_applied", worker = %wp.name, imported, existing,
                files = %r["files"], env_added = %r["env"]["added"],
                env_conflicts = r["env"]["conflicts_kept_target"].as_array().map_or(0, Vec::len),
                goal = %r["goal"]["action"], errors = errors.len(),
                "worker bundle merged (rows and env keys added, memory appended, nothing overwritten)");
            r
        }
    };
    tracing::warn!(verdict = "move_import_applied", imported, existing, config_ok,
        tables = %serde_json::to_string(&report).unwrap_or_default(),
        "move bundle imported (rows added, none overwritten)");
    let ok = config_ok && worker_ok;
    let mut out = json!({
        "ok": ok,
        "dry_run": false,
        "schema_version": target_schema,
        "tables": report,
        "config": config_report,
        "summary": format!("{imported} rows imported, {existing} already here (skipped, not overwritten)"),
        "note": format!("workers are declared, not started: `amux workers start <name>`. {SCHEDULES_NOTE}"),
    });
    if !worker_report.is_null() {
        out["worker"] = worker_report;
    }
    (if ok { StatusCode::OK } else { StatusCode::MULTI_STATUS }, Json(out))
}

// ── One worker's bundle (dev-box retirement, 2026-12-05) ────────────────────
//
// `?worker=<name>` exports what a lane needs to keep working on another host:
// its open cards (with their tags and files), its schedules, its memory and
// rules files, its scope env, and its Claude Code `/goal` text. Import MERGES
// into the same worker here: rows only add, a memory file the target already
// has gets the source's text appended once, an env key the target already
// sets keeps the target's value and is reported as a conflict. Nothing is
// overwritten, and a second import of the same bundle changes nothing.

/// The tables a worker bundle may carry. Anything else in one is refused, so a
/// "worker" bundle cannot slip CRM or other lanes' cards past the owner gate.
const WORKER_TABLES: &[&str] = &["issues", "issue_tags", "issue_files", "schedules"];

/// A card the lane still has to do: not terminal, not archived, not deleted.
/// A finished card's history stays on the server where it was made.
const OPEN_CARDS: &str = "session = ?1 AND (deleted IS NULL OR deleted = 0) \
    AND COALESCE(archived, 0) = 0 AND COALESCE(status, '') NOT IN ('done', 'verified', 'discarded')";

fn worker_filter(table: &str) -> Option<String> {
    match table {
        "issues" => Some(OPEN_CARDS.into()),
        "issue_tags" | "issue_files" => Some(format!("issue_id IN (SELECT id FROM issues WHERE {OPEN_CARDS})")),
        "schedules" => Some("session = ?1 AND (deleted IS NULL OR deleted = 0)".into()),
        _ => None,
    }
}

/// A card's lease belongs to the host that granted it; on the target the card
/// starts unleased.
const LEASE_COLUMNS: &[&str] =
    &["lease_owner", "lease_acquired_at", "lease_heartbeat_at", "lease_expires_at", "lease_generation"];

/// Env keys that look like credentials stay behind and are listed by NAME,
/// so the owner can carry them by hand. Same promise as the whole-server
/// bundle: no secrets travel.
fn env_withheld(key: &str) -> bool {
    const SECRETISH: &[&str] =
        &["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL", "OAUTH", "COOKIE", "PRIVATE"];
    let k = key.to_ascii_uppercase();
    SECRETISH.iter().any(|s| k.contains(s))
}

/// A plain env name: [A-Za-z_][A-Za-z0-9_]*.
fn env_key_ok(k: &str) -> bool {
    let mut c = k.chars();
    c.next().is_some_and(|f| f == '_' || f.is_ascii_alphabetic()) && c.all(|x| x == '_' || x.is_ascii_alphanumeric())
}

fn source_host() -> String {
    std::process::Command::new("hostname")
        .arg("-s")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "unknown-host".into())
}

/// The worker's `/goal`, when one is set and not met. A transcript that cannot
/// be read says why rather than reading as "no goal".
fn worker_goal(name: &str) -> Value {
    use crate::runtime_jobs::goal_keeper::cached_goal;
    match super::session_verbs::session_jsonl_path(name).map(|p| cached_goal(&p)) {
        Some(Ok(Some(g))) if !g.met && g.cleared.is_none() && !g.condition.trim().is_empty() => {
            json!({"condition": g.condition, "set_at": g.ts})
        }
        Some(Err(why)) => json!({"condition": null, "unread": why}),
        _ => Value::Null,
    }
}

fn worker_files(home: &std::path::Path, name: &str) -> Value {
    let read = |f: String| {
        std::fs::read_to_string(home.join("memory").join(f)).ok().filter(|s| !s.trim().is_empty())
    };
    let env = crate::config::parse_env_file(&home.join("sessions").join(format!("{name}.env")));
    let (withheld, kept): (Vec<_>, Vec<_>) = env.into_iter().partition(|(k, _)| env_withheld(k));
    json!({
        "name": name,
        "memory": read(format!("{name}.md")),
        "rules": read(format!("{name}.rules.md")),
        "env": kept.into_iter().map(|(k, v)| (k, Value::String(v))).collect::<Map<String, Value>>(),
        "env_withheld": withheld.into_iter().map(|(k, _)| k).collect::<Vec<_>>(),
        "goal": worker_goal(name),
    })
}

/// `GET /api/move/export?worker=<name>`.
fn export_worker(state: &AppState, name: &str) -> (StatusCode, Json<Value>) {
    if !super::session_verbs::valid_session_name(name) {
        return err(StatusCode::BAD_REQUEST, format!("'{name}' is not a worker name"));
    }
    let home = super::session_verbs::home();
    if !home.join("sessions").join(format!("{name}.env")).exists() {
        return err(StatusCode::NOT_FOUND, format!("no worker named '{name}' on this server"));
    }
    let (tables, counts, schema) = {
        let conn = match state.store.read() {
            Ok(c) => c,
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store unreadable: {e}")),
        };
        let mut tables = Map::new();
        let mut counts = Map::new();
        for t in ALLOWLIST {
            let Some(filter) = worker_filter(t.name) else { continue };
            match dump_rows(&conn, t.name, Some((&filter, name))) {
                Ok(mut rows) => {
                    if t.name == "issues" {
                        for r in rows.iter_mut().filter_map(Value::as_object_mut) {
                            LEASE_COLUMNS.iter().for_each(|c| {
                                r.remove(*c);
                            });
                        }
                    }
                    counts.insert(t.name.into(), json!(rows.len()));
                    tables.insert(t.name.into(), Value::Array(rows));
                }
                Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
            }
        }
        (tables, counts, schema_version(&conn))
    };
    let worker = worker_files(&home, name);
    tracing::info!(verdict = "move_worker_export", worker = %name, schema_version = schema,
        tables = %serde_json::to_string(&counts).unwrap_or_default(),
        memory = worker["memory"].is_string(), goal = worker["goal"]["condition"].is_string(),
        env_keys = worker["env"].as_object().map_or(0, Map::len),
        env_withheld = worker["env_withheld"].as_array().map_or(0, Vec::len),
        "worker bundle exported");
    (
        StatusCode::OK,
        Json(json!({
            "format": FORMAT,
            "version": VERSION,
            "schema_version": schema,
            "source_commit": crate::activation::served().short,
            "source_host": source_host(),
            "created_at": chrono::Utc::now().to_rfc3339(),
            "counts": counts,
            "config": Value::Null,
            "worker": worker,
            "tables": tables,
        })),
    )
}

/// The worker a bundle is scoped to, if it is a worker bundle.
fn worker_of(bundle: &Value) -> Result<Option<&Map<String, Value>>, String> {
    match bundle.get("worker") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(w)) => {
            let name = w.get("name").and_then(Value::as_str).unwrap_or("");
            if !super::session_verbs::valid_session_name(name) {
                return Err(format!("worker bundle names no valid worker ('{name}')"));
            }
            Ok(Some(w))
        }
        Some(_) => Err("worker must be an object".into()),
    }
}

/// A worker bundle carries only that worker's rows.
fn worker_rows_ok(tables: &Map<String, Value>, name: &str) -> Result<(), String> {
    if let Some(t) = tables.keys().find(|k| !WORKER_TABLES.contains(&k.as_str())) {
        return Err(format!("a worker bundle may not carry table '{t}'"));
    }
    for t in ["issues", "schedules"] {
        let rows = tables.get(t).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
        if let Some(r) = rows.iter().find(|r| r.get("session").and_then(Value::as_str) != Some(name)) {
            return Err(format!(
                "worker bundle for '{name}' carries a {t} row of another worker ({})",
                r.get("id").cloned().unwrap_or(Value::Null)
            ));
        }
    }
    Ok(())
}

/// Who may apply a worker bundle: the human, the worker itself (a lane moving
/// its own layer), or any session when AMUX_SCOPE_WRITE_AGENTS=1. The same
/// policy `/api/scope` applies to a worker's layer.
fn worker_write_refusal(headers: &HeaderMap, name: &str) -> Option<String> {
    let actor = headers.get("x-amux-session").and_then(|v| v.to_str().ok()).unwrap_or("");
    let open = std::env::var("AMUX_SCOPE_WRITE_AGENTS")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
    (!actor.is_empty() && actor != name && !open).then(|| {
        format!("session '{actor}' may not import worker '{name}': a session moving a peer is a \
                 human's call. Run it from the owner's terminal, or as '{name}' itself.")
    })
}

/// Append `source` to `target` once. `None` means nothing to change.
fn merge_text(target: &str, source: &str, stamp: &str) -> Option<String> {
    let src = source.trim();
    if src.is_empty() || target.contains(src) {
        return None;
    }
    if target.trim().is_empty() {
        return Some(format!("{src}\n"));
    }
    Some(format!("{}\n\n<!-- {stamp} -->\n{src}\n", target.trim_end()))
}

/// What applying a worker bundle's files would do on this host.
struct WorkerPlan {
    name: String,
    writes: Vec<(std::path::PathBuf, String)>,
    env_added: Vec<(String, String)>,
    goal: Option<String>,
    report: Value,
}

fn plan_worker(
    home: &std::path::Path,
    w: &Map<String, Value>,
    stamp: &str,
    agent: bool,
    dir_override: Option<&str>,
) -> WorkerPlan {
    let name = w["name"].as_str().unwrap_or_default().to_string();
    let mut writes = Vec::new();
    let mut files = Map::new();
    for (key, file) in [("memory", format!("{name}.md")), ("rules", format!("{name}.rules.md"))] {
        let Some(src) = w.get(key).and_then(Value::as_str) else { continue };
        let path = home.join("memory").join(file);
        let target = std::fs::read_to_string(&path).unwrap_or_default();
        let action = match merge_text(&target, src, stamp) {
            None => "unchanged",
            Some(text) => {
                writes.push((path, text));
                if target.trim().is_empty() { "created" } else { "appended" }
            }
        };
        files.insert(key.into(), json!(action));
    }

    let env_path = home.join("sessions").join(format!("{name}.env"));
    let target = crate::config::parse_env_file(&env_path);
    let (mut added, mut same, mut conflicts, mut skipped) = (Vec::new(), 0usize, Vec::new(), Vec::new());
    let src_env = w.get("env").and_then(Value::as_object).cloned().unwrap_or_default();
    for (k, v) in &src_env {
        let mut v = match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        // One env line per key: a key that is not a shell name, or a value
        // with a line break, would write lines of its own and slip past the
        // checks below (land review F1: "SAFE\nAMUX_CAP_PAY" became
        // AMUX_CAP_PAY=1 on the next read).
        if !env_key_ok(k) || v.contains(['\n', '\r']) {
            skipped.push(json!({"key": k, "reason": "not a plain NAME=value line; refused"}));
            continue;
        }
        if env_withheld(k) {
            skipped.push(json!({"key": k, "reason": "looks like a credential; carry it by hand"}));
            continue;
        }
        // Where it works and on which CLI come with a move; groups, peers and
        // grants do not, or a bundle would be a way to hand them to oneself.
        if agent && super::scope::is_owner_only_env_key(k) && !matches!(k.as_str(), "CC_DIR" | "CC_PROVIDER") {
            skipped.push(json!({"key": k, "reason": "owner-only key; only the owner may set it"}));
            continue;
        }
        if k == "CC_DIR" {
            if let Some(d) = dir_override {
                v = d.to_string();
            }
            if !target.contains_key(k) && !std::path::Path::new(&v).is_dir() {
                skipped.push(json!({"key": k, "value": v,
                    "reason": "this directory does not exist on this host; re-run with --dir <path>"}));
                continue;
            }
        }
        match target.get(k) {
            None => added.push((k.clone(), v)),
            Some(t) if *t == v => same += 1,
            Some(t) => conflicts.push(json!({"key": k, "kept": t, "source": v})),
        }
    }
    if let Some(d) = dir_override {
        if !src_env.contains_key("CC_DIR") && !target.contains_key("CC_DIR") {
            added.push(("CC_DIR".into(), d.to_string()));
        }
    }
    let withheld = w.get("env_withheld").cloned().unwrap_or_else(|| json!([]));
    let goal = w.get("goal").and_then(|g| g.get("condition")).and_then(Value::as_str)
        .map(str::trim).filter(|g| !g.is_empty()).map(String::from);
    WorkerPlan {
        report: json!({
            "name": name,
            "declared_here": env_path.exists(),
            "files": files,
            "env": {
                "added": added.iter().map(|(k, _)| k).collect::<Vec<_>>(),
                "unchanged": same,
                "conflicts_kept_target": conflicts,
                "skipped": skipped,
                "withheld_at_source": withheld,
            },
            "goal": goal,
        }),
        name,
        writes,
        env_added: added,
        goal,
    }
}

/// Write the planned files. Env keys are appended, never rewritten, so the
/// target's own lines (and comments) stay exactly as they were.
fn apply_worker_files(home: &std::path::Path, p: &WorkerPlan) -> Vec<Value> {
    let mut errors = Vec::new();
    for (path, text) in &p.writes {
        if let Some(d) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(d) {
                errors.push(json!({"item": d.display().to_string(), "error": e.to_string()}));
                continue;
            }
        }
        if let Err(e) = std::fs::write(path, text) {
            errors.push(json!({"item": path.display().to_string(), "error": e.to_string()}));
        }
    }
    if !p.env_added.is_empty() {
        let f = home.join("sessions").join(format!("{}.env", p.name));
        if let Err(e) = std::fs::create_dir_all(home.join("sessions")) {
            errors.push(json!({"item": home.join("sessions").display().to_string(), "error": e.to_string()}));
        }
        let mut text = std::fs::read_to_string(&f).unwrap_or_default();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        for (k, v) in &p.env_added {
            text.push_str(&format!("{k}={v}\n"));
        }
        let res = std::fs::write(&f, text);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)) {
                tracing::warn!(file = %f.display(), error = %e, verdict = "move_worker_env_mode_unset",
                    "move import: could not make the worker's env file owner-only (0600)");
            }
        }
        if let Err(e) = res {
            errors.push(json!({"item": f.display().to_string(), "error": e.to_string()}));
        }
    }
    errors
}

/// Put the source's `/goal` on the worker here. Delivered only to a running
/// worker with no goal of its own; otherwise the report carries the command.
async fn apply_worker_goal(state: &AppState, name: &str, goal: &str) -> Value {
    use crate::runtime_jobs::goal_keeper::cached_goal;
    let cmd = format!("/goal {goal}");
    let want = goal.trim().to_lowercase();
    let current = super::session_verbs::session_jsonl_path(name)
        .and_then(|p| cached_goal(&p).ok().flatten())
        .filter(|g| !g.met && g.cleared.is_none());
    if let Some(g) = current {
        let same = g.condition.trim().to_lowercase() == want;
        return json!({"action": if same { "already_set" } else { "kept_target_goal" },
            "target_goal": g.condition, "command": cmd});
    }
    if !super::session_verbs::is_running(name).await {
        return json!({"action": "not_running",
            "next": format!("after `amux workers start {name}`, send it: {cmd}"), "command": cmd});
    }
    match super::goal_loop::deliver_goal_command(state, name, &cmd, |a| a.trim().to_lowercase() == want).await {
        Ok(msg) => json!({"action": "delivered", "detail": msg}),
        Err(e) => json!({"action": "delivery_failed", "error": e, "command": cmd}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No table on the allowlist may look like it holds a secret, by name or by
    /// any column, on a fully migrated schema. Adding `chatgpt_oauth_tokens`,
    /// `share_tokens`, `org_invites` (its `token` column) or a table with a
    /// `password` column fails here.
    #[test]
    fn allowlist_carries_no_secret_shaped_table_or_column() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("move.db")).unwrap();
        let conn = store.read().unwrap();
        const SECRETISH: &[&str] = &["token", "secret", "credential", "oauth", "password", "api_key"];
        let mut checked = 0;
        for t in ALLOWLIST {
            let lname = t.name.to_lowercase();
            assert!(
                !SECRETISH.iter().any(|s| lname.contains(s)),
                "move allowlist table {} looks like it holds secrets",
                t.name
            );
            let cols = table_columns(&conn, t.name);
            assert!(!cols.is_empty(), "allowlisted table {} does not exist in the schema", t.name);
            for c in &cols {
                let lc = c.to_lowercase();
                assert!(
                    !SECRETISH.iter().any(|s| lc.contains(s)),
                    "move allowlist table {} has secret-shaped column {c}",
                    t.name
                );
            }
            for k in t.key.iter().chain(t.drop_on_import) {
                assert!(cols.iter().any(|c| c == k), "{}: key column {k} missing", t.name);
            }
            checked += 1;
        }
        assert_eq!(checked, ALLOWLIST.len());
        // The probe can fire: tables that really hold secrets trip it, by
        // column as well as by name (org_invites carries its token in a column).
        for secret_table in ["org_invites", "share_tokens"] {
            let cols = table_columns(&conn, secret_table);
            assert!(
                cols.iter().any(|c| SECRETISH.iter().any(|s| c.to_lowercase().contains(s))),
                "{secret_table} columns {cols:?} should look secret-shaped"
            );
        }
    }

    /// A moved schedule must not fire on both servers at once.
    #[test]
    fn imported_schedules_arrive_paused() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("move.db")).unwrap();
        let conn = store.read().unwrap();
        let tables = json!({"schedules": [{"id": "SCHED-7", "title": "t",
            "schedule_expr": "every 1m", "enabled": 1}]});
        let plans = plan(&conn, tables.as_object().unwrap()).unwrap();
        let p = plans.iter().find(|p| p.name == "schedules").unwrap();
        let idx = p.columns.iter().position(|c| c == "enabled").unwrap();
        assert_eq!(p.new_rows.len(), 1);
        assert!(matches!(p.new_rows[0][idx], SqlValue::Integer(0)), "{:?}", p.new_rows[0][idx]);
    }

    #[test]
    fn validate_refuses_unknown_tables_formats_and_newer_schemas() {
        let ok = json!({"format": FORMAT, "version": 1, "schema_version": 5, "tables": {"issues": []}});
        assert!(validate(&ok, 5).is_ok());
        let e = validate(&ok, 4).unwrap_err();
        assert!(e.contains("newer"), "{e}");
        let bad = json!({"format": FORMAT, "version": 1, "schema_version": 1,
            "tables": {"share_tokens": []}});
        assert!(validate(&bad, 5).unwrap_err().contains("share_tokens"));
        let wrong = json!({"format": "sqlite", "version": 1, "schema_version": 1});
        assert!(validate(&wrong, 5).is_err());
        let v2 = json!({"format": FORMAT, "version": 2, "schema_version": 1});
        assert!(validate(&v2, 5).unwrap_err().contains("version 2"));
    }

    /// A worker bundle carries that worker's OPEN cards (with their tags) and
    /// its live schedules, and nothing of another worker's.
    #[test]
    fn worker_filter_picks_only_that_workers_open_cards_and_schedules() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("move.db")).unwrap();
        {
            let conn = rusqlite::Connection::open(dir.path().join("move.db")).unwrap();
            for (id, sess, status, archived) in [
                ("W-1", "w", "todo", 0),
                ("W-2", "w", "done", 0),
                ("W-3", "w", "doing", 1),
                ("W-4", "other", "todo", 0),
                ("W-5", "w", "backlog", 0),
            ] {
                conn.execute(
                    "INSERT INTO issues (id, title, status, session, archived, created, updated) VALUES (?1, 't', ?2, ?3, ?4, 1, 1)",
                    rusqlite::params![id, status, sess, archived],
                ).unwrap();
                conn.execute("INSERT INTO issue_tags (issue_id, tag) VALUES (?1, 'x')", [id]).unwrap();
            }
            for (id, sess) in [("SCHED-1", "w"), ("SCHED-2", "other")] {
                conn.execute(
                    "INSERT INTO schedules (id, title, session, command, schedule_expr, created, updated) VALUES (?1, 't', ?2, 'c', 'every 1h', 1, 1)",
                    rusqlite::params![id, sess],
                ).unwrap();
            }
        }
        let conn = store.read().unwrap();
        let ids = |table: &str, col: &str| -> Vec<String> {
            let f = worker_filter(table).unwrap();
            let mut v: Vec<String> = dump_rows(&conn, table, Some((&f, "w"))).unwrap().iter()
                .map(|r| r[col].as_str().unwrap().to_string()).collect();
            v.sort();
            v
        };
        assert_eq!(ids("issues", "id"), ["W-1", "W-5"]);
        assert_eq!(ids("issue_tags", "issue_id"), ["W-1", "W-5"]);
        assert_eq!(ids("schedules", "id"), ["SCHED-1"]);
        assert!(worker_filter("crm_contacts").is_none());
    }

    #[test]
    fn merge_text_appends_once_and_never_rewrites() {
        assert_eq!(merge_text("", "a\n", "s").as_deref(), Some("a\n"));
        assert_eq!(merge_text("keep\nall\n", "all", "s"), None, "already contained");
        let once = merge_text("mine\n", "theirs\n", "from devbox").unwrap();
        assert!(once.starts_with("mine\n") && once.ends_with("theirs\n"), "{once}");
        assert!(once.contains("<!-- from devbox -->"));
        assert_eq!(merge_text(&once, "theirs\n", "again"), None, "a second import changes nothing");
        assert_eq!(merge_text("x", "  \n", "s"), None);
    }

    /// Env merges by key: new keys are added, the target's values win and are
    /// reported, credentials never travel, a missing CC_DIR waits for --dir.
    #[test]
    fn plan_worker_merges_env_without_overwriting() {
        let home = tempfile::tempdir().unwrap();
        let cc = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("sessions/w.env"), "CC_TAGS=mac\nCC_MODEL=opus\n").unwrap();
        let w = json!({"name": "w", "memory": "remember this", "env": {
            "CC_TAGS": "devbox", "CC_MODEL": "opus", "CC_DESC": "yes", "NEW": "yes", "GH_TOKEN": "x",
            "AMUX_CAP_PAY": "1", "CC_DIR": "/home/nobody/does-not-exist"},
            "goal": {"condition": "ship it"}});
        let w = w.as_object().unwrap();
        let p = plan_worker(home.path(), w, "s", true, None);
        let added: Vec<&str> = p.env_added.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(added, ["CC_DESC"], "a worker carries only the keys it may set");
        assert_eq!(p.report["env"]["unchanged"], 1);
        let skipped: Vec<&str> = p.report["env"]["skipped"].as_array().unwrap().iter()
            .map(|s| s["key"].as_str().unwrap()).collect();
        assert!(skipped.contains(&"NEW") && skipped.contains(&"GH_TOKEN") && skipped.contains(&"AMUX_CAP_PAY") && skipped.contains(&"CC_DIR"), "{skipped:?}");
        // Groups are the owner's: a worker's bundle cannot hand itself one.
        assert!(skipped.contains(&"CC_TAGS"), "{skipped:?}");
        assert_eq!(p.report["files"]["memory"], "created");
        assert_eq!(p.goal.as_deref(), Some("ship it"));

        // The owner (no session header) may carry an owner-only key; --dir
        // supplies a directory that exists here.
        let d = cc.path().to_str().unwrap();
        let p = plan_worker(home.path(), w, "s", false, Some(d));
        assert!(p.env_added.iter().any(|(k, v)| k == "CC_DIR" && v == d));
        assert!(p.env_added.iter().any(|(k, _)| k == "AMUX_CAP_PAY"));
        assert!(!p.env_added.iter().any(|(k, _)| k == "GH_TOKEN"));
        // The target's value wins a conflict, and is reported.
        assert_eq!(p.report["env"]["conflicts_kept_target"][0]["kept"], "mac");

        // Applied, then planned again: nothing left to do.
        assert!(apply_worker_files(home.path(), &p).is_empty());
        let again = plan_worker(home.path(), w, "s", false, Some(d));
        assert!(again.env_added.is_empty() && again.writes.is_empty(), "{:?}", again.report);
        let env = std::fs::read_to_string(home.path().join("sessions/w.env")).unwrap();
        assert!(env.starts_with("CC_TAGS=mac\nCC_MODEL=opus\n"), "target lines kept: {env}");
    }

    /// A key or value that would write a line of its own is refused before
    /// any check reads it (land review F1).
    #[test]
    fn an_env_key_or_value_cannot_smuggle_a_second_line() {
        let home = tempfile::tempdir().unwrap();
        let w = json!({"name": "w", "env": {
            "SAFE\nAMUX_CAP_PAY": "1", "OK": "1\nAMUX_CAP_PAY=1", "BAD KEY": "x", "1X": "x", "CC_DESC": "yes"}});
        let p = plan_worker(home.path(), w.as_object().unwrap(), "s", true, None);
        let added: Vec<&str> = p.env_added.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(added, ["CC_DESC"], "{:?}", p.report);
        let refused = p.report["env"]["skipped"].as_array().unwrap().iter()
            .filter(|s| s["reason"].as_str().unwrap_or("").contains("plain NAME=value")).count();
        assert_eq!(refused, 4);
        assert!(env_key_ok("CC_DIR") && env_key_ok("_x1") && !env_key_ok("") && !env_key_ok("a-b"));
    }

    #[test]
    fn worker_bundle_refuses_other_tables_rows_and_peers() {
        let t = json!({"issues": [{"id": "A-1", "session": "w"}], "schedules": []});
        assert!(worker_rows_ok(t.as_object().unwrap(), "w").is_ok());
        let t = json!({"issues": [{"id": "A-1", "session": "peer"}]});
        assert!(worker_rows_ok(t.as_object().unwrap(), "w").unwrap_err().contains("another worker"));
        let t = json!({"crm_contacts": []});
        assert!(worker_rows_ok(t.as_object().unwrap(), "w").unwrap_err().contains("crm_contacts"));

        let mut h = HeaderMap::new();
        assert!(worker_write_refusal(&h, "w").is_none(), "the owner");
        h.insert("x-amux-session", "w".parse().unwrap());
        assert!(worker_write_refusal(&h, "w").is_none(), "the worker itself");
        h.insert("x-amux-session", "peer".parse().unwrap());
        assert!(worker_write_refusal(&h, "w").is_some(), "a peer");
        assert!(worker_of(&json!({"worker": {"name": "../x"}})).is_err());
    }
}
