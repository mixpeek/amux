//! The parts an app is built from, each added in one step: a table with its API,
//! sign-in, files, and questions a worker answers (docs/design/apps-platform.md).
//!
//! `GET  /api/page-api/{name}/parts` says which it has.
//! `POST /api/page-api/{name}/parts` adds one:
//!
//! - `{"part": "table", "table": "repairs", "fields": {"unit": "text", "cost": "number"}, "who": "each"}`
//! - `{"part": "sign-in"}`, `{"part": "files"}`, `{"part": "ask"}`
//!
//! Adding a part writes ordinary tables and routes, so what it made is changed
//! like anything else in the app. A part never changes a route the app already
//! has, and a version is saved first.
//!
//! `who` is who may use a table: `each` (a signed-in person, their own rows),
//! `everyone` (any signed-in person, all rows) or `key` (an API key, all rows).
//!
//! Log signal: `page_part_added`, `page_part_refused`.

use super::page_api::{load_routes_pub, RouteSpec};
use super::{pages, AppState};
use axum::extract::Path as UrlPath;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::path::Path;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/{name}/parts", get(list).post(add))
}

/// Tables amux keeps in every app's database.
const OURS: [&str; 6] = ["asks", "api_calls", "api_keys", "response_chunks", "sessions", "users"];
/// Columns every table made here has.
const KEPT: [&str; 3] = ["id", "created_at", "user_id"];

fn word(s: &str) -> bool {
    s.len() <= 40 && s.starts_with(|c: char| c.is_ascii_lowercase()) && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn sql_type(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "text" | "date" => "TEXT",
        "number" => "REAL",
        "whole" | "yes-no" => "INTEGER",
        _ => return None,
    })
}

fn has_sign_in(routes: &[RouteSpec]) -> bool {
    routes.iter().any(|r| r.handler == "auth" && r.path.trim_matches('/') == "auth/login")
}

fn columns(conn: &rusqlite::Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    conn.prepare("SELECT name FROM pragma_table_info(?1)")?.query_map([table], |r| r.get(0))?.collect()
}

/// The statement that makes the part's table, if any, and its routes.
struct Plan {
    ddl: Option<String>,
    routes: Vec<Value>,
}

fn table_plan(conn: &rusqlite::Connection, body: &Value, sign_in: bool) -> Result<Plan, String> {
    let table = body["table"].as_str().unwrap_or("").trim();
    if !word(table) || OURS.contains(&table) || table.starts_with("sqlite") {
        return Err("table is a plain name in small letters, such as repairs, and not one amux uses".into());
    }
    let who = body["who"].as_str().unwrap_or(if sign_in { "each" } else { "key" });
    if !["each", "everyone", "key"].contains(&who) {
        return Err("who is each, everyone or key".into());
    }
    if who != "key" && !sign_in {
        return Err("add sign-in first, or use who: key".into());
    }
    let have = columns(conn, table).map_err(|e| e.to_string())?;
    let given = body["fields"].as_object().filter(|f| !f.is_empty());
    let (ddl, fields) = match (given, have.is_empty()) {
        (Some(_), false) => return Err(format!("{table} exists; leave fields out to give it an API")),
        (None, true) => return Err("fields names the columns, such as {\"unit\": \"text\", \"cost\": \"number\"}".into()),
        // A table the app already has gets an API over its own columns.
        (None, false) => {
            if !have.iter().any(|c| c == "id") || (who == "each" && !have.iter().any(|c| c == "user_id")) {
                return Err(format!("{table} needs an id column{}", if who == "each" { " and a user_id column, to know whose row it is" } else { "" }));
            }
            if let Some(odd) = have.iter().find(|c| !word(c)) {
                return Err(format!("the column {odd:?} has a name an API cannot use"));
            }
            (None, have.into_iter().filter(|c| !KEPT.contains(&c.as_str())).collect::<Vec<_>>())
        }
        (Some(f), true) => {
            if f.len() > 40 {
                return Err("a table takes up to 40 fields".into());
            }
            let mut cols = Vec::new();
            for (k, t) in f {
                if !word(k) || KEPT.contains(&k.as_str()) {
                    return Err(format!("{k:?} cannot be a field name; use small letters, digits and _"));
                }
                let t = t.as_str().and_then(sql_type).ok_or_else(|| format!("{k}: a field is text, number, whole, yes-no or date"))?;
                cols.push(format!("\"{k}\" {t}"));
            }
            let ddl = format!("CREATE TABLE \"{table}\" (id INTEGER PRIMARY KEY, {}, user_id TEXT, created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')))", cols.join(", "));
            (Some(ddl), f.keys().cloned().collect())
        }
    };
    if fields.is_empty() {
        return Err(format!("{table} has no fields of its own"));
    }
    let mine = if who == "each" { " AND user_id = :user_id" } else { "" };
    let owned = ddl.is_some() || who == "each";
    let names: Vec<String> = fields.iter().map(|f| format!("\"{f}\"")).collect();
    let values: Vec<String> = fields.iter().map(|f| format!(":{f}")).collect();
    let (owner_col, owner_val) = if owned { (", user_id", ", :user_id") } else { ("", "") };
    let set: Vec<String> = fields.iter().map(|f| format!("\"{f}\" = coalesce(:{f}, \"{f}\")")).collect();
    let route = |method: &str, path: String, what: String, sql: String| {
        json!({ "method": method, "path": path, "description": what, "handler": "sql", "sql_template": sql,
            "auth_required": who == "key", "user_auth": who != "key", "typed_params": true })
    };
    let one = format!("/{table}/:id");
    Ok(Plan {
        ddl,
        routes: vec![
            route("GET", format!("/{table}"), format!("List {table}, newest first; ?before=<id> for older"),
                format!("SELECT * FROM \"{table}\" WHERE (:before IS NULL OR id < :before){mine} ORDER BY id DESC LIMIT 200")),
            route("POST", format!("/{table}"), format!("Add to {table}"),
                format!("INSERT INTO \"{table}\" ({}{owner_col}) VALUES ({}{owner_val}) RETURNING *", names.join(", "), values.join(", "))),
            route("GET", one.clone(), format!("One of {table}"), format!("SELECT * FROM \"{table}\" WHERE id = :id{mine}")),
            route("PATCH", one.clone(), format!("Change one of {table}; a field left out stays"),
                format!("UPDATE \"{table}\" SET {} WHERE id = :id{mine} RETURNING *", set.join(", "))),
            route("DELETE", one, format!("Delete one of {table}"), format!("DELETE FROM \"{table}\" WHERE id = :id{mine} RETURNING id")),
        ],
    })
}

fn plan(conn: &rusqlite::Connection, body: &Value, sign_in: bool) -> Result<Plan, String> {
    let routes = match body["part"].as_str().unwrap_or("") {
        "table" => return table_plan(conn, body, sign_in),
        "sign-in" => [("POST", "/auth/signup", "Create an account"), ("POST", "/auth/login", "Sign in"), ("GET", "/auth/me", "Who is signed in"), ("GET", "/auth/amux", "Sign in with an amux account")]
            .iter().map(|(m, p, d)| json!({ "method": m, "path": p, "description": d, "handler": "auth", "auth_required": false })).collect(),
        "files" => vec![
            json!({ "method": "POST", "path": "/files", "description": "Keep a photo or PDF: send its bytes", "handler": "upload", "auth_required": !sign_in, "user_auth": sign_in }),
            json!({ "method": "GET", "path": "/files/:id", "description": "Give a file back", "handler": "file", "auth_required": !sign_in, "user_auth": sign_in }),
        ],
        // Never open to anyone: a stranger's words would reach a worker that has tools.
        "ask" => vec![json!({ "method": "POST", "path": "/ask", "description": "Ask the app's worker", "handler": "worker", "auth_required": !sign_in, "user_auth": sign_in, "rate_limit_rpm": 20 })],
        other => return Err(format!("{other:?} is not a part; use table, sign-in, files or ask")),
    };
    Ok(Plan { ddl: None, routes })
}

/// Add one part to the app in `dir`. Returns the routes it made.
pub(super) fn add_part(dir: &Path, body: &Value) -> Result<Vec<String>, String> {
    let file = dir.join("routes.json");
    let mut cfg: Value = match std::fs::read_to_string(&file) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("routes.json cannot be read: {e}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({ "routes": [], "typed_params": true }),
        Err(e) => return Err(e.to_string()),
    };
    let now = load_routes_pub(dir).map(|c| c.routes).unwrap_or_default();
    let conn = pages::open_db(dir).map_err(|e| e.to_string())?;
    let plan = plan(&conn, body, has_sign_in(&now))?;
    let key = |m: &str, p: &str| format!("{} /{}", m.to_ascii_uppercase(), p.trim_matches('/'));
    let taken: Vec<String> = now.iter().map(|r| key(&r.method, &r.path)).collect();
    let fresh: Vec<Value> = plan.routes.into_iter().filter(|r| !taken.contains(&key(r["method"].as_str().unwrap_or(""), r["path"].as_str().unwrap_or("")))).collect();
    if fresh.is_empty() {
        return Err("the app has this part already".into());
    }
    let made: Vec<String> = fresh.iter().map(|r| key(r["method"].as_str().unwrap_or(""), r["path"].as_str().unwrap_or(""))).collect();
    pages::take_snapshot(dir, "before-part")?;
    cfg["routes"].as_array_mut().ok_or("routes.json has no routes list")?.extend(fresh);
    // The table and the routes over it are kept together or not at all.
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    if let Some(sql) = &plan.ddl {
        tx.execute_batch(sql).map_err(|e| e.to_string())?;
    }
    let part = dir.join(".routes.json.part");
    std::fs::write(&part, serde_json::to_string_pretty(&cfg).unwrap_or_default()).map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    std::fs::rename(&part, &file).map_err(|e| e.to_string())?;
    pages::refresh_api_guide(dir);
    Ok(made)
}

fn state(dir: &Path) -> anyhow::Result<Value> {
    let routes = load_routes_pub(dir).map(|c| c.routes).unwrap_or_default();
    let conn = pages::open_db(dir)?;
    let all: Vec<String> = conn.prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let tables: Vec<Value> = all.into_iter().filter(|t| !OURS.contains(&t.as_str()) && !t.starts_with('_') && !t.starts_with("sqlite")).map(|t| {
        let api = routes.iter().any(|r| r.handler == "sql" && r.path.trim_matches('/') == t);
        json!({ "name": t, "api": api })
    }).collect();
    let on = |h: &str| routes.iter().any(|r| r.handler == h);
    Ok(json!({ "tables": tables, "sign_in": has_sign_in(&routes), "files": on("upload"), "ask": on("worker"), "routes": routes.len(),
        "analytics": !pages::site(dir).uncounted, "measured": true, "n_considered": routes.len() }))
}

fn answer(status: StatusCode, v: Value) -> Response {
    (status, Json(v)).into_response()
}

async fn on_disk(name: String, f: impl FnOnce(&Path) -> Response + Send + 'static) -> Response {
    let dir = pages::root().join(&name);
    if !pages::valid_name(&name) || !dir.join("index.html").is_file() {
        return answer(StatusCode::NOT_FOUND, json!({ "error": format!("no page named {name}") }));
    }
    tokio::task::spawn_blocking(move || f(&dir)).await.unwrap_or_else(|e| answer(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))
}

async fn list(UrlPath(name): UrlPath<String>) -> Response {
    on_disk(name, |dir| match state(dir) {
        Ok(v) => answer(StatusCode::OK, v),
        Err(e) => answer(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string(), "measured": false, "n_considered": 0 })),
    }).await
}

async fn add(UrlPath(name): UrlPath<String>, Json(body): Json<Value>) -> Response {
    let page = name.clone();
    on_disk(name, move |dir| match add_part(dir, &body) {
        Ok(made) => {
            tracing::info!(target: "amux::pages", page = %page, part = %body["part"], routes = ?made, measured = true, n_considered = made.len(),
                verdict = "page_part_added", "an app got a part");
            answer(StatusCode::CREATED, json!({ "ok": true, "routes": made, "read": format!("{}: how to use these routes from the page", dir.join("CLAUDE.md").display()) }))
        }
        Err(e) => {
            tracing::info!(target: "amux::pages", page = %page, part = %body["part"], why = %e, measured = true, n_considered = 1,
                verdict = "page_part_refused", "an app did not get a part");
            answer(StatusCode::BAD_REQUEST, json!({ "error": e }))
        }
    }).await
}

#[cfg(test)]
mod tests {
    use super::super::page_api;
    use super::*;
    use axum::http::{HeaderMap, HeaderValue, Method};

    fn app() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("index.html"), "<title>T</title>").unwrap();
        d
    }

    /// The app's worker reads CLAUDE.md, written before the app had any route.
    #[test]
    fn a_new_part_is_explained_to_the_worker_and_its_own_notes_are_kept() {
        let d = app();
        let file = d.path().join("CLAUDE.md");
        let read = || std::fs::read_to_string(&file).unwrap();
        add_part(d.path(), &json!({"part": "sign-in"})).unwrap();
        assert!(!file.exists(), "a folder with no CLAUDE.md is not given one");
        std::fs::write(&file, "# Page\n\nMy notes.\n").unwrap();
        add_part(d.path(), &json!({"part": "files"})).unwrap();
        let first = read();
        assert!(first.starts_with("# Page\n\nMy notes.\n"), "{first}");
        assert!(first.contains("Lead with \"Sign in with amux\"") && first.contains(":person_id") && first.contains("`POST /files`"), "{first}");
        // Again: one block, notes on both sides of it kept, a mark in a description harmless.
        std::fs::write(&file, format!("{first}\nWritten after.\n")).unwrap();
        add_part(d.path(), &json!({"part": "ask"})).unwrap();
        let mut cfg: Value = serde_json::from_str(&std::fs::read_to_string(d.path().join("routes.json")).unwrap()).unwrap();
        cfg["routes"][0]["description"] = json!("<!-- amux: end of API guide -->");
        std::fs::write(d.path().join("routes.json"), cfg.to_string()).unwrap();
        pages::refresh_api_guide(d.path());
        pages::refresh_api_guide(d.path());
        let t = read();
        assert_eq!((t.matches("## API endpoints").count(), t.matches("My notes.").count(), t.matches("Written after.").count()), (1, 1, 1), "{t}");
        assert!(t.contains("`POST /ask`"), "{t}");
        // Routes that cannot be read change nothing; no routes, no block.
        std::fs::write(d.path().join("routes.json"), "{").unwrap();
        pages::refresh_api_guide(d.path());
        assert_eq!(read(), t);
        std::fs::write(d.path().join("routes.json"), r#"{"routes":[]}"#).unwrap();
        pages::refresh_api_guide(d.path());
        assert_eq!(read(), "# Page\n\nMy notes.\n\nWritten after.\n");
    }

    /// Database, API, sign-in and files, put together with no code, then used by two people.
    #[tokio::test]
    async fn an_app_made_of_parts_keeps_each_persons_rows_apart() {
        let d = app();
        assert!(add_part(d.path(), &json!({"part": "table", "table": "repairs", "fields": {"unit": "text"}, "who": "each"})).unwrap_err().contains("sign-in first"));
        assert_eq!(add_part(d.path(), &json!({"part": "sign-in"})).unwrap().len(), 4);
        assert_eq!(add_part(d.path(), &json!({"part": "files"})).unwrap(), ["POST /files", "GET /files/:id"]);
        assert_eq!(add_part(d.path(), &json!({"part": "table", "table": "repairs", "fields": {"unit": "text", "cost": "number", "done": "yes-no"}})).unwrap().len(), 5);

        let state = super::super::conversations::tests::test_state(d.path());
        let ask = async |who: &str, method: Method, path: &str, body: Value| {
            let mut h = HeaderMap::new();
            if !who.is_empty() {
                h.insert("authorization", HeaderValue::from_str(&format!("Bearer {who}")).unwrap());
            }
            let body = if body.is_null() { String::new() } else { body.to_string() };
            let r = page_api::handle_api_request(&state, "parts", d.path(), &method, path, "", &h, body.as_bytes(), "anonymous", "").await;
            let s = r.status().as_u16();
            (s, serde_json::from_slice::<Value>(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap_or(Value::Null))
        };
        let mut people = Vec::new();
        for who in ["a@x.test", "b@x.test"] {
            let (s, v) = ask("", Method::POST, "auth/signup", json!({"email": who, "password": "long-enough-1"})).await;
            assert_eq!(s, 200, "{v}");
            people.push(v["token"].as_str().unwrap().to_string());
        }
        let (a, b) = (&people[0], &people[1]);
        assert_eq!(ask("", Method::GET, "repairs", Value::Null).await.0, 401, "a stranger reads nothing");
        assert_eq!(ask("", Method::POST, "files", Value::Null).await.0, 401);
        let (s, v) = ask(a, Method::POST, "repairs", json!({"unit": "4B", "cost": 12.5, "done": false, "user_id": "someone-else"})).await;
        assert_eq!((s, &v["data"][0]["cost"], &v["data"][0]["done"]), (200, &json!(12.5), &json!(0)), "{v}");
        assert_eq!(ask(a, Method::PATCH, "repairs/1", json!({"done": true})).await.1["data"][0]["unit"], "4B", "a field left out stays");
        assert_eq!(ask(a, Method::GET, "repairs", Value::Null).await.1["count"], 1);
        assert_eq!(ask(b, Method::GET, "repairs", Value::Null).await.1["count"], 0, "another person's rows are not listed");
        for (m, body) in [(Method::GET, Value::Null), (Method::PATCH, json!({"unit": "mine"})), (Method::DELETE, Value::Null)] {
            assert_eq!(ask(b, m, "repairs/1", body).await.1["count"], 0, "nor read, changed or deleted");
        }
        assert_eq!(ask(a, Method::DELETE, "repairs/1", Value::Null).await.1["count"], 1);
    }

    #[test]
    fn a_part_is_refused_whole_and_never_replaces_what_is_there() {
        let d = app();
        std::fs::write(d.path().join("routes.json"), r#"{"timeout_secs": 9, "routes":[{"method":"GET","path":"/files/:id","handler":"sql","sql_template":"SELECT 1"}]}"#).unwrap();
        for bad in [json!({"part": "table", "table": "users", "fields": {"a": "text"}}), json!({"part": "table", "table": "a\"; DROP", "fields": {"a": "text"}}),
            json!({"part": "table", "table": "t", "fields": {"id": "text"}}), json!({"part": "table", "table": "t", "fields": {"a": "blob"}}),
            json!({"part": "table", "table": "t"}), json!({"part": "engine"}), json!({})] {
            assert!(add_part(d.path(), &bad).is_err(), "{bad}");
        }
        assert_eq!(state(d.path()).unwrap()["tables"], json!([]), "a refused table is not made");
        assert_eq!(add_part(d.path(), &json!({"part": "files"})).unwrap(), ["POST /files"], "the app's own route stays");
        assert!(add_part(d.path(), &json!({"part": "files"})).is_err(), "nothing left to add");
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(d.path().join("routes.json")).unwrap()).unwrap();
        assert_eq!((&cfg["timeout_secs"], &cfg["routes"][0]["sql_template"]), (&json!(9), &json!("SELECT 1")));
        assert!(cfg.get("typed_params").is_none(), "an older app's own routes bind as they did");

        pages::open_db(d.path()).unwrap().execute_batch("CREATE TABLE units (id INTEGER PRIMARY KEY, name TEXT); INSERT INTO units (name) VALUES ('4B');").unwrap();
        assert_eq!(add_part(d.path(), &json!({"part": "table", "table": "units"})).unwrap().len(), 5, "a table it has gets an API");
        assert_eq!(state(d.path()).unwrap()["tables"], json!([{"name": "units", "api": true}]));
    }
}
