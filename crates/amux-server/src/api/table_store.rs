//! Shared tables: rows any app may open, by grant (docs/design/table-artifacts.md).
//!
//! Each table is a file of its own, `~/.amux/shared-tables/<permanent id>.db`, so
//! a rename moves nothing and no name reaches a path or a statement. Only this
//! module opens them, and every function takes an `Allowed`, which only the
//! decision can make. The rows a caller may touch are a condition this module
//! writes; no caller's text becomes SQL.
//!
//! - A row has a permanent key, never used again, and a version. A change names
//!   the version it read; if the row moved on, it is refused with the row as it
//!   is now.
//! - Every write is in `history` with the person, worker and app proven behind it,
//!   and apart from them whom a worker said it was for.
//! - Every write is announced (`FEED`) by key, version and who.
//!
//! Log signal: `table_write_refused`, `table_query_stopped`.

use super::access::{No, Res};
use amux_core::access::{Allowed, Kind, Role, Verb};
use axum::http::StatusCode;
use rusqlite::types::Value as Sql;
use rusqlite::{params_from_iter, Connection};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const DIR: &str = "shared-tables";
const MAX_ROWS: usize = 5_000;
const MAX_FIELDS: usize = 200;
const MAX_VALUE: usize = 1024 * 1024;
const QUERY_TIME: Duration = Duration::from_secs(10);

/// A committed write, for whoever has the table open.
#[derive(Debug, Clone)]
pub(super) struct Change {
    pub artifact: String,
    pub key: i64,
    pub version: i64,
    pub what: &'static str,
    /// The row's own marks, to tell who may hear of it.
    pub marks: [Option<String>; 3],
    pub by: [Option<String>; 3],
}

pub(super) fn feed() -> &'static tokio::sync::broadcast::Sender<Change> {
    static FEED: OnceLock<tokio::sync::broadcast::Sender<Change>> = OnceLock::new();
    FEED.get_or_init(|| tokio::sync::broadcast::channel(1024).0)
}

const ROLES: [Role; 3] = [Role::Person, Role::Worker, Role::App];
fn mark_column(r: Role) -> &'static str {
    match r {
        Role::Person => "_person",
        Role::Worker => "_worker",
        Role::App => "_app",
    }
}

/// Whether what is allowed covers a row with these marks.
pub(super) fn covers(a: &Allowed, marks: &[Option<String>; 3]) -> bool {
    a.conditions().iter().all(|(r, who)| marks[*r as usize].as_deref() == Some(*who))
}

/// A name for a column: small letters, digits and `_`, not starting with `_`.
pub(super) fn field_name(s: &str) -> bool {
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

fn internal(e: impl std::fmt::Display) -> No {
    tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "table_store_failed", "a shared table could not be read or written");
    No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the table could not be read or written")
}
fn sql_error(e: rusqlite::Error) -> No {
    if e.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) {
        tracing::warn!(measured = true, n_considered = 1, verdict = "table_query_stopped", "a query on a shared table took too long");
        return No::new(StatusCode::REQUEST_TIMEOUT, "too_slow", "that took more than ten seconds; narrow it");
    }
    internal(e)
}

fn file_of(id: &str) -> Res<PathBuf> {
    // An id is ours (`access::new_id`), and this keeps it so.
    if !id.starts_with("a_") || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(No::gone());
    }
    #[cfg(test)]
    let home = std::env::temp_dir().join("amux-shared-tables-test");
    #[cfg(not(test))]
    let home = crate::config::amux_home();
    Ok(home.join(DIR).join(format!("{id}.db")))
}

/// The one way into a table's file: with leave for this verb on this table.
fn open(a: &Allowed, verb: Verb) -> Res<Connection> {
    if a.verb() != verb || a.artifact().kind != Kind::Table {
        return Err(internal(format!("leave for {:?} was used for {verb:?}", a.verb())));
    }
    connect(&file_of(&a.artifact().id)?, false)
}

fn connect(file: &std::path::Path, make: bool) -> Res<Connection> {
    use rusqlite::OpenFlags;
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if make {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let mut c = Connection::open_with_flags(file, flags).map_err(sql_error)?;
    c.busy_timeout(Duration::from_secs(5)).map_err(sql_error)?;
    c.pragma_update(None, "journal_mode", "WAL").map_err(sql_error)?;
    c.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_ATTACHED, 0).map_err(sql_error)?;
    let start = Instant::now();
    c.progress_handler(20_000, Some(move || start.elapsed() > QUERY_TIME)).map_err(sql_error)?;
    Ok(c)
}

/// Make the file for a table just registered. Its maker has no grant to show yet,
/// so this is the one function without one; it can only make and never open.
///
/// The fields come in the order the table keeps them in, which a JSON object cannot say.
pub(super) fn create(id: &str, fields: &[(String, String)]) -> Res<()> {
    if fields.is_empty() || fields.len() > MAX_FIELDS {
        return Err(No::bad("a table has 1 to 200 fields, such as {\"unit\": \"text\", \"cost\": \"number\"}"));
    }
    let mut cols = String::new();
    let mut kinds = Vec::new();
    for (k, kind) in fields {
        let ty = sql_type(kind).ok_or_else(|| No::bad(format!("{k}: a field is text, number, whole, yes-no or date")))?;
        if !field_name(k) {
            return Err(No::bad(format!("{k:?} cannot be a field name; use small letters, digits and _")));
        }
        cols.push_str(&format!(", \"{k}\" {ty}"));
        kinds.push((k.clone(), kind.clone()));
    }
    let file = file_of(id)?;
    std::fs::create_dir_all(file.parent().unwrap_or(&file)).map_err(internal)?;
    if file.exists() {
        return Err(internal("a new table's file was already there"));
    }
    let c = connect(&file, true)?;
    let tx = c.unchecked_transaction().map_err(sql_error)?;
    // AUTOINCREMENT: a key is never given to a second row, even after a delete.
    tx.execute_batch(&format!(
        "CREATE TABLE rows (_key INTEGER PRIMARY KEY AUTOINCREMENT, _version INTEGER NOT NULL DEFAULT 1, _person TEXT, _worker TEXT, _app TEXT,
            _made TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')){cols});
         CREATE TABLE fields (name TEXT PRIMARY KEY, kind TEXT NOT NULL, position INTEGER NOT NULL);
         CREATE TABLE history (id INTEGER PRIMARY KEY AUTOINCREMENT, key INTEGER NOT NULL, version INTEGER NOT NULL, what TEXT NOT NULL, before TEXT, after TEXT,
            _person TEXT, _worker TEXT, _app TEXT, by_person TEXT, by_worker TEXT, by_app TEXT, said_for TEXT, trace TEXT, at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')));
         CREATE INDEX history_key ON history (key, id);"
    )).map_err(sql_error)?;
    for (i, (k, t)) in kinds.iter().enumerate() {
        tx.execute("INSERT INTO fields VALUES (?1,?2,?3)", rusqlite::params![k, t, i as i64]).map_err(sql_error)?;
    }
    tx.commit().map_err(sql_error)
}

/// The fields this caller may see, in order, with their kinds.
fn fields(c: &Connection, a: &Allowed) -> Res<Vec<(String, String)>> {
    let all: Vec<(String, String)> = c.prepare("SELECT name, kind FROM fields ORDER BY position").map_err(sql_error)?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(sql_error)?.collect::<rusqlite::Result<_>>().map_err(sql_error)?;
    Ok(all.into_iter().filter(|(n, _)| a.column(n)).collect())
}

/// The condition on every statement, and what it binds.
fn condition(a: &Allowed) -> (String, Vec<Sql>) {
    let c = a.conditions();
    let text = c.iter().map(|(r, _)| format!(" AND {} = ?", mark_column(*r))).collect();
    (text, c.into_iter().map(|(_, w)| Sql::Text(w.to_string())).collect())
}

/// A JSON value as its field keeps it. A wrong kind is said, never bent to fit.
fn store_value(name: &str, kind: &str, v: &Value) -> Res<Sql> {
    let no = |what: &str| No::bad(format!("{name} takes {what}"));
    Ok(match (kind, v) {
        (_, Value::Null) => Sql::Null,
        ("text" | "date", Value::String(s)) if s.len() <= MAX_VALUE => Sql::Text(s.clone()),
        ("text" | "date", _) => return Err(no("text, up to 1 MB")),
        ("number", v) => Sql::Real(v.as_f64().ok_or_else(|| no("a number"))?),
        ("yes-no", Value::Bool(b)) => Sql::Integer(*b as i64),
        ("yes-no", _) => return Err(no("true or false")),
        (_, v) => Sql::Integer(v.as_i64().ok_or_else(|| no("a whole number"))?),
    })
}

fn show_value(kind: &str, v: Sql) -> Value {
    match v {
        Sql::Null => Value::Null,
        Sql::Integer(i) if kind == "yes-no" => json!(i != 0),
        Sql::Integer(i) => json!(i),
        Sql::Real(f) => json!(f),
        Sql::Text(t) => json!(t),
        Sql::Blob(_) => Value::Null,
    }
}

struct Row {
    key: i64,
    version: i64,
    marks: [Option<String>; 3],
    made: String,
    values: Map<String, Value>,
}
impl Row {
    fn json(&self, a: &Allowed) -> Value {
        let mut v = json!({ "key": self.key, "version": self.version, "made_at": self.made, "values": self.values });
        // Somebody held to their own rows knows whose they are.
        if a.conditions().is_empty() {
            v["made_by"] = json!({ "person": self.marks[0], "worker": self.marks[1], "app": self.marks[2] });
        }
        v
    }
}

fn select(fields: &[(String, String)]) -> String {
    let cols: String = fields.iter().map(|(n, _)| format!(", \"{n}\"")).collect();
    format!("SELECT _key, _version, _person, _worker, _app, _made{cols} FROM rows")
}

fn rows(c: &Connection, sql: &str, bind: Vec<Sql>, fields: &[(String, String)]) -> Res<Vec<Row>> {
    let mut st = c.prepare(sql).map_err(sql_error)?;
    let out = st.query_map(params_from_iter(bind), |r| {
        let mut values = Map::new();
        for (i, (n, k)) in fields.iter().enumerate() {
            values.insert(n.clone(), show_value(k, r.get(6 + i)?));
        }
        Ok(Row { key: r.get(0)?, version: r.get(1)?, marks: [r.get(2)?, r.get(3)?, r.get(4)?], made: r.get(5)?, values })
    }).map_err(sql_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(sql_error)?;
    Ok(out)
}

fn one(c: &Connection, a: &Allowed, key: i64, fields: &[(String, String)]) -> Res<Option<Row>> {
    let (cond, mut bind) = condition(a);
    bind.insert(0, Sql::Integer(key));
    Ok(rows(c, &format!("{} WHERE _key = ?{cond}", select(fields)), bind, fields)?.pop())
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Ask {
    /// `[["cost", ">", 10], ["unit", "is", "4B"]]`, all of them.
    pub filter: Vec<(String, String, Value)>,
    /// A field, `key` or `made_at`; `-` before it for the other way.
    pub sort: Option<String>,
    pub limit: Option<usize>,
    pub offset: usize,
    /// Fields to add up over every row that matches, not only this page.
    pub sum: Vec<String>,
    pub key: Option<i64>,
}

pub(super) fn describe(a: &Allowed) -> Res<Value> {
    let c = open(a, Verb::Read)?;
    let (cond, bind) = condition(a);
    let n: i64 = c.query_row(&format!("SELECT count(*) FROM rows WHERE 1{cond}"), params_from_iter(bind), |r| r.get(0)).map_err(sql_error)?;
    let f: Vec<Value> = fields(&c, a)?.into_iter().map(|(n, k)| json!({ "name": n, "kind": k })).collect();
    Ok(json!({ "fields": f, "rows": n, "all_rows": a.conditions().is_empty() }))
}

pub(super) fn list(a: &Allowed, q: &Ask) -> Res<Value> {
    let c = open(a, Verb::Read)?;
    let f = fields(&c, a)?;
    // A field they may not see is a field that is not there: filtering or sorting
    // by it would tell them what is in it.
    let kind = |n: &str| f.iter().find(|(x, _)| x == n).map(|(_, k)| k.as_str()).ok_or_else(|| No::bad(format!("there is no field {n:?}")));
    let (mut cond, mut bind) = condition(a);
    if let Some(k) = q.key {
        cond.push_str(" AND _key = ?");
        bind.push(Sql::Integer(k));
    }
    if q.filter.len() > 20 {
        return Err(No::bad("use up to 20 filters"));
    }
    for (n, op, v) in &q.filter {
        let k = kind(n)?;
        let op = match (op.as_str(), v.is_null()) {
            ("is", true) => { cond.push_str(&format!(" AND \"{n}\" IS NULL")); continue }
            ("is not", true) => { cond.push_str(&format!(" AND \"{n}\" IS NOT NULL")); continue }
            ("contains", false) => {
                cond.push_str(&format!(" AND instr(lower(\"{n}\"), lower(?)) > 0"));
                bind.push(Sql::Text(v.as_str().ok_or_else(|| No::bad("contains takes text"))?.into()));
                continue;
            }
            ("is", _) => "=",
            ("is not", _) => "IS NOT",
            (o @ ("<" | "<=" | ">" | ">="), false) => o,
            _ => return Err(No::bad("a filter is [field, is | is not | < | <= | > | >= | contains, value]")),
        };
        cond.push_str(&format!(" AND \"{n}\" {op} ?"));
        bind.push(store_value(n, k, v)?);
    }
    let (sort, down) = match q.sort.as_deref() {
        None => ("_key".to_string(), true),
        Some(s) => {
            let (n, down) = s.strip_prefix('-').map_or((s, false), |n| (n, true));
            (match n { "key" => "_key".into(), "made_at" => "_made".into(), n => { kind(n)?; format!("\"{n}\"") } }, down)
        }
    };
    let mut totals = Map::new();
    let mut sums = String::new();
    for n in &q.sum {
        if !["number", "whole"].contains(&kind(n)?) {
            return Err(No::bad(format!("{n} is not a number")));
        }
        sums.push_str(&format!(", total(\"{n}\")"));
    }
    // One read of one moment: the page, the count and the sums agree.
    let tx = c.unchecked_transaction().map_err(sql_error)?;
    let n: i64 = tx.query_row(&format!("SELECT count(*){sums} FROM rows WHERE 1{cond}"), params_from_iter(bind.clone()), |r| {
        for (i, s) in q.sum.iter().enumerate() {
            totals.insert(s.clone(), json!(r.get::<_, f64>(i + 1)?));
        }
        r.get(0)
    }).map_err(sql_error)?;
    let limit = q.limit.unwrap_or(200).min(MAX_ROWS);
    let way = if down { "DESC" } else { "ASC" };
    let page = rows(&tx, &format!("{} WHERE 1{cond} ORDER BY {sort} {way}, _key {way} LIMIT {limit} OFFSET {}", select(&f), q.offset), bind, &f)?;
    Ok(json!({ "rows": page.iter().map(|r| r.json(a)).collect::<Vec<_>>(), "count": n, "sums": totals }))
}

fn by(a: &Allowed) -> [Option<String>; 3] {
    ROLES.map(|r| a.mark(r).map(String::from))
}

/// Keep a write in the history. Everything is kept; what is shown is cut to the reader.
#[allow(clippy::too_many_arguments)]
fn record(c: &Connection, a: &Allowed, what: &'static str, key: i64, version: i64, marks: &[Option<String>; 3], before: Option<&Map<String, Value>>, after: Option<&Map<String, Value>>) -> Res<()> {
    let text = |m: Option<&Map<String, Value>>| m.map(|m| json!(m).to_string());
    let who = by(a);
    c.execute("INSERT INTO history (key, version, what, before, after, _person, _worker, _app, by_person, by_worker, by_app, trace, said_for) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
        rusqlite::params![key, version, what, text(before), text(after), marks[0], marks[1], marks[2], who[0], who[1], who[2], super::trace::current().map(|t| t.trace_id), a.claimed()]).map_err(sql_error)?;
    Ok(())
}

fn announce(a: &Allowed, what: &'static str, key: i64, version: i64, marks: [Option<String>; 3]) {
    // An error is nobody listening.
    _ = feed().send(Change { artifact: a.artifact().id.clone(), key, version, what, marks, by: by(a) });
}

/// `BEGIN IMMEDIATE`, so what a change read is still so when it writes.
fn start(c: &mut Connection) -> Res<rusqlite::Transaction<'_>> {
    c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(sql_error)
}

fn given(values: &Map<String, Value>, f: &[(String, String)]) -> Res<Vec<(String, Sql)>> {
    values.iter().map(|(n, v)| {
        let (_, k) = f.iter().find(|(x, _)| x == n).ok_or_else(|| No::bad(format!("there is no field {n:?}")))?;
        Ok((n.clone(), store_value(n, k, v)?))
    }).collect()
}

/// A row as the caller who wrote it sees it, whatever their grant to read.
fn all_fields(c: &Connection) -> Res<Vec<(String, String)>> {
    c.prepare("SELECT name, kind FROM fields ORDER BY position").map_err(sql_error)?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(sql_error)?.collect::<rusqlite::Result<_>>().map_err(sql_error)
}
fn whole(c: &Connection, key: i64) -> Res<Option<Row>> {
    let f = all_fields(c)?;
    Ok(rows(c, &format!("{} WHERE _key = ?", select(&f)), vec![Sql::Integer(key)], &f)?.pop())
}

pub(super) fn add(a: &Allowed, values: &Map<String, Value>) -> Res<Value> {
    let mut c = open(a, Verb::Add)?;
    let f = fields(&c, a)?;
    let v = given(values, &f)?;
    let who = by(a);
    let tx = start(&mut c)?;
    let names: String = v.iter().map(|(n, _)| format!(", \"{n}\"")).collect();
    let marks = vec![",?"; v.len()].concat();
    let bind: Vec<Sql> = who.iter().map(|w| w.clone().map_or(Sql::Null, Sql::Text)).chain(v.into_iter().map(|(_, x)| x)).collect();
    tx.execute(&format!("INSERT INTO rows (_person, _worker, _app{names}) VALUES (?,?,?{marks})"), params_from_iter(bind)).map_err(sql_error)?;
    let key = tx.last_insert_rowid();
    let full = whole(&tx, key)?.ok_or_else(|| internal("a new row was not there"))?;
    record(&tx, a, "add", key, 1, &full.marks, None, Some(&full.values))?;
    tx.commit().map_err(sql_error)?;
    announce(a, "add", key, 1, full.marks);
    Ok(json!({ "key": key, "version": 1 }))
}

/// Many rows in one write: all of them or none. One history entry each, as if added one by one.
pub(super) fn add_many(a: &Allowed, list: &[Map<String, Value>]) -> Res<usize> {
    let mut c = open(a, Verb::Add)?;
    let f = fields(&c, a)?;
    let who = by(a);
    let tx = start(&mut c)?;
    let mut last = 0;
    for values in list {
        let v = given(values, &f)?;
        let names: String = v.iter().map(|(n, _)| format!(", \"{n}\"")).collect();
        let marks = vec![",?"; v.len()].concat();
        let bind: Vec<Sql> = who.iter().map(|w| w.clone().map_or(Sql::Null, Sql::Text)).chain(v.into_iter().map(|(_, x)| x)).collect();
        tx.prepare_cached(&format!("INSERT INTO rows (_person, _worker, _app{names}) VALUES (?,?,?{marks})")).map_err(sql_error)?
            .execute(params_from_iter(bind)).map_err(sql_error)?;
        last = tx.last_insert_rowid();
        record(&tx, a, "add", last, 1, &who, None, Some(values))?;
    }
    tx.commit().map_err(sql_error)?;
    // One notice for all of it: a listener reads the table again rather than hearing each row.
    if last > 0 {
        announce(a, "add", last, 1, who);
    }
    Ok(list.len())
}

/// Every row and field the caller may read, oldest first, up to `most`.
pub(super) fn every(a: &Allowed, most: usize) -> Res<(Vec<String>, Vec<Map<String, Value>>)> {
    let c = open(a, Verb::Read)?;
    let f = fields(&c, a)?;
    let (cond, bind) = condition(a);
    let list = rows(&c, &format!("{} WHERE 1{cond} ORDER BY _key LIMIT {}", select(&f), most + 1), bind, &f)?;
    if list.len() > most {
        return Err(No::bad(format!("this table has more than {most} rows; narrow it with a query")));
    }
    Ok((f.into_iter().map(|(n, _)| n).collect(), list.into_iter().map(|r| r.values).collect()))
}

/// The row as it stands, for a caller whose version is behind. `see` is their
/// leave to read, which is asked for apart from the leave to write.
fn moved_on(c: &Connection, see: Option<&Allowed>, key: i64) -> No {
    let now = see.and_then(|s| { let f = fields(c, s).ok()?; one(c, s, key, &f).ok()?.map(|r| r.json(s)) });
    tracing::info!(key, measured = true, n_considered = 1, verdict = "table_write_refused", "a row changed since it was read");
    No(StatusCode::CONFLICT, json!({ "code": "row_changed", "error": "the row changed since you read it", "current": now }))
}
fn no_row() -> No {
    No::new(StatusCode::NOT_FOUND, "no_row", "there is no such row, or it is not yours to change")
}

pub(super) fn change(a: &Allowed, see: Option<&Allowed>, key: i64, version: i64, values: &Map<String, Value>) -> Res<Value> {
    let mut c = open(a, Verb::Change)?;
    let f = fields(&c, a)?;
    let v = given(values, &f)?;
    if v.is_empty() {
        return Err(No::bad("values names at least one field"));
    }
    let tx = start(&mut c)?;
    let was = one(&tx, a, key, &[])?.ok_or_else(no_row)?;
    if was.version != version {
        return Err(moved_on(&tx, see, key));
    }
    let before = whole(&tx, key)?.ok_or_else(no_row)?;
    let set: String = v.iter().map(|(n, _)| format!(", \"{n}\" = ?")).collect();
    let bind: Vec<Sql> = v.into_iter().map(|(_, x)| x).chain([Sql::Integer(key)]).collect();
    tx.execute(&format!("UPDATE rows SET _version = _version + 1{set} WHERE _key = ?"), params_from_iter(bind)).map_err(sql_error)?;
    let after = whole(&tx, key)?.ok_or_else(no_row)?;
    record(&tx, a, "change", key, after.version, &after.marks, Some(&before.values), Some(&after.values))?;
    tx.commit().map_err(sql_error)?;
    announce(a, "change", key, after.version, after.marks);
    Ok(json!({ "key": key, "version": after.version }))
}

pub(super) fn delete(a: &Allowed, see: Option<&Allowed>, key: i64, version: i64) -> Res<Value> {
    let mut c = open(a, Verb::Delete)?;
    let tx = start(&mut c)?;
    let was = one(&tx, a, key, &[])?.ok_or_else(no_row)?;
    if was.version != version {
        return Err(moved_on(&tx, see, key));
    }
    let before = whole(&tx, key)?.ok_or_else(no_row)?;
    tx.execute("DELETE FROM rows WHERE _key = ?1", [key]).map_err(sql_error)?;
    record(&tx, a, "delete", key, version + 1, &before.marks, Some(&before.values), None)?;
    tx.commit().map_err(sql_error)?;
    announce(a, "delete", key, version + 1, before.marks);
    Ok(json!({ "key": key, "version": version + 1 }))
}

/// Add a field. Removing or renaming one would break apps that use it, so there is no call for that.
pub(super) fn add_field(a: &Allowed, name: &str, kind: &str) -> Res<Value> {
    let mut c = open(a, Verb::Shape)?;
    let ty = sql_type(kind).ok_or_else(|| No::bad("a field is text, number, whole, yes-no or date"))?;
    if !field_name(name) {
        return Err(No::bad("a field name is small letters, digits and _"));
    }
    let tx = start(&mut c)?;
    let have = all_fields(&tx)?;
    if have.iter().any(|(n, _)| n == name) {
        return Err(No::new(StatusCode::CONFLICT, "field_exists", "the table has that field"));
    }
    if have.len() >= MAX_FIELDS {
        return Err(No::bad("a table has up to 200 fields"));
    }
    tx.execute_batch(&format!("ALTER TABLE rows ADD COLUMN \"{name}\" {ty}")).map_err(sql_error)?;
    tx.execute("INSERT INTO fields VALUES (?1,?2,?3)", rusqlite::params![name, kind, have.len() as i64]).map_err(sql_error)?;
    tx.commit().map_err(sql_error)?;
    Ok(json!({ "ok": true, "field": name, "kind": kind }))
}

/// What happened, newest first: only to rows, and in fields, this reader may see.
pub(super) fn history(a: &Allowed, key: Option<i64>, before: Option<i64>) -> Res<Value> {
    let c = open(a, Verb::Read)?;
    let (mut cond, mut bind) = condition(a);
    for (col, v) in [("key =", key), ("id <", before)] {
        if let Some(v) = v {
            cond.push_str(&format!(" AND {col} ?"));
            bind.push(Sql::Integer(v));
        }
    }
    let cut = |t: Option<String>| t.and_then(|t| serde_json::from_str::<Map<String, Value>>(&t).ok()).map(|m| m.into_iter().filter(|(k, _)| a.column(k)).collect::<Map<_, _>>());
    let list: Vec<Value> = c.prepare(&format!("SELECT id, key, version, what, before, after, by_person, by_worker, by_app, trace, at, said_for FROM history WHERE 1{cond} ORDER BY id DESC LIMIT 200")).map_err(sql_error)?
        .query_map(params_from_iter(bind), |r| Ok(json!({ "id": r.get::<_, i64>(0)?, "key": r.get::<_, i64>(1)?, "version": r.get::<_, i64>(2)?, "what": r.get::<_, String>(3)?,
            "before": cut(r.get(4)?), "after": cut(r.get(5)?), "by": { "person": r.get::<_, Option<String>>(6)?, "worker": r.get::<_, Option<String>>(7)?, "app": r.get::<_, Option<String>>(8)? },
            // What the worker said, which proves nothing.
            "said_for": r.get::<_, Option<String>>(11)?,
            "trace": r.get::<_, Option<String>>(9)?, "at": r.get::<_, String>(10)? })))
        .map_err(sql_error)?.collect::<rusqlite::Result<_>>().map_err(sql_error)?;
    Ok(json!({ "history": list }))
}

/// What the row would hold had `who` never written to it.
#[derive(Debug, PartialEq)]
enum Without {
    /// Nobody else touched a row they made: it goes.
    Gone,
    /// The row with everyone else's edits and none of theirs.
    Row(Map<String, Value>),
    /// Somebody else deleted it since, or built on a row they made: left as it is.
    Leave,
}

/// One entry of a row's history: theirs or not, and the row before and after.
type Step = (bool, Option<Map<String, Value>>, Option<Map<String, Value>>);

/// Replay a row's history and leave their entries out, field by field.
fn without(steps: &[Step]) -> Without {
    let Some(first) = steps.iter().position(|s| s.0) else { return Without::Leave };
    let theirs_from_the_start = steps[first].1.is_none();
    let mut row = steps[first].1.clone().unwrap_or_default();
    let mut others = false;
    for (theirs, before, after) in &steps[first..] {
        if *theirs { continue }
        let Some(after) = after else { return Without::Leave };
        others = true;
        for (k, v) in after {
            if before.as_ref().and_then(|b| b.get(k)) != Some(v) {
                row.insert(k.clone(), v.clone());
            }
        }
    }
    match (theirs_from_the_start, others) {
        (true, false) => Without::Gone,
        (true, true) => Without::Leave,
        _ => Without::Row(row),
    }
}

/// Take back everything one app, worker or person wrote, from `since` on, and leave everyone else's
/// edits as they are. One write: all of it or none. The caller needs leave to add, change and delete,
/// and only rows all three cover are touched. Each step is in the history like any other change, so an
/// undo can itself be undone.
pub(super) fn undo(add: &Allowed, change: &Allowed, delete: &Allowed, who: &str, since: Option<&str>) -> Res<Value> {
    let col = match who.split_once(':').map(|x| x.0) {
        Some("app") => "by_app",
        Some("worker") => "by_worker",
        Some("person") => "by_person",
        None if who == amux_core::access::OWNER => "by_person",
        _ => return Err(No::bad("by is app:<name>, worker:<name>, person:<email> or owner")),
    };
    let mut c = open(change, Verb::Change)?;
    for (a, v) in [(add, Verb::Add), (delete, Verb::Delete)] {
        if a.verb() != v || a.artifact() != change.artifact() {
            return Err(internal("an undo was given leave for something else"));
        }
    }
    let all = all_fields(&c)?;
    // An undo writes whole rows, so somebody held to some of the fields cannot make one.
    if all.iter().any(|(n, _)| ![add, change, delete].iter().all(|a| a.column(n))) {
        return Err(No::new(StatusCode::FORBIDDEN, "some_fields", "undo needs leave to every field of the table"));
    }
    let (mut cond, mut bind) = (String::new(), vec![Sql::Text(who.into()), Sql::Text(since.unwrap_or("").into())]);
    for a in [add, change, delete] {
        let (t, b) = condition(a);
        cond += &t;
        bind.extend(b);
    }
    let tx = start(&mut c)?;
    let keys: Vec<i64> = tx.prepare(&format!("SELECT DISTINCT key FROM history WHERE {col} = ? AND at >= ?{cond} ORDER BY key LIMIT {}", MAX_ROWS + 1)).map_err(sql_error)?
        .query_map(params_from_iter(bind), |r| r.get(0)).map_err(sql_error)?.collect::<rusqlite::Result<_>>().map_err(sql_error)?;
    if keys.len() > MAX_ROWS {
        return Err(No::bad("that is more than 5,000 rows; give a later since and undo in parts"));
    }
    let read = |t: Option<String>| t.and_then(|t| serde_json::from_str::<Map<String, Value>>(&t).ok());
    let (mut removed, mut put_back, mut left, mut told) = (0, 0, Vec::new(), Vec::new());
    for key in keys {
        type Entry = (Step, i64, [Option<String>; 3]);
        let steps: Vec<Entry> = tx.prepare(&format!("SELECT {col} IS ?2 AND at >= ?3, before, after, version, _person, _worker, _app FROM history WHERE key = ?1 ORDER BY id")).map_err(sql_error)?
            .query_map(rusqlite::params![key, who, since.unwrap_or("")], |r| Ok(((r.get(0)?, read(r.get(1)?), read(r.get(2)?)), r.get(3)?, [r.get(4)?, r.get(5)?, r.get(6)?])))
            .map_err(sql_error)?.collect::<rusqlite::Result<_>>().map_err(sql_error)?;
        let Some((version, marks)) = steps.last().map(|s| (s.1 + 1, s.2.clone())) else { continue };
        let row = whole(&tx, key)?;
        // The rows were chosen by their history. What is there now, or would come back, is asked about
        // again: all three leaves must cover it, or it is left as it is.
        let holds = row.as_ref().map_or(&marks, |r| &r.marks);
        if ![add, change, delete].iter().all(|a| covers(a, holds)) {
            left.push(key);
            continue;
        }
        let now = row.map(|r| r.values);
        let plain: Vec<Step> = steps.into_iter().map(|s| s.0).collect();
        let after = match (without(&plain), &now) {
            // Already gone: there is nothing of theirs left to name.
            (Without::Leave, None) => continue,
            (Without::Leave, Some(_)) => { left.push(key); continue }
            (Without::Gone, None) => continue,
            (Without::Gone, Some(_)) => {
                tx.execute("DELETE FROM rows WHERE _key = ?1", [key]).map_err(sql_error)?;
                removed += 1;
                None
            }
            (Without::Row(r), now) => {
                if now.as_ref() == Some(&r) { continue }
                let v = given(&r, &all)?;
                if now.is_some() {
                    let set: String = v.iter().map(|(n, _)| format!(", \"{n}\" = ?")).collect();
                    let bind: Vec<Sql> = [Sql::Integer(version)].into_iter().chain(v.into_iter().map(|(_, x)| x)).chain([Sql::Integer(key)]).collect();
                    tx.execute(&format!("UPDATE rows SET _version = ?{set} WHERE _key = ?"), params_from_iter(bind)).map_err(sql_error)?;
                } else {
                    // They deleted it. The same row comes back under its own key, and is still its maker's.
                    let names: String = v.iter().map(|(n, _)| format!(", \"{n}\"")).collect();
                    let q = vec![",?"; v.len()].concat();
                    let bind: Vec<Sql> = [Sql::Integer(key), Sql::Integer(version)].into_iter()
                        .chain(marks.iter().map(|m| m.clone().map_or(Sql::Null, Sql::Text))).chain(v.into_iter().map(|(_, x)| x)).collect();
                    tx.execute(&format!("INSERT INTO rows (_key, _version, _person, _worker, _app{names}) VALUES (?,?,?,?,?{q})"), params_from_iter(bind)).map_err(sql_error)?;
                }
                put_back += 1;
                Some(r)
            }
        };
        record(&tx, change, "undo", key, version, &marks, now.as_ref(), after.as_ref())?;
        told.push((key, version, marks));
    }
    tx.commit().map_err(sql_error)?;
    for (key, version, marks) in told {
        announce(change, "undo", key, version, marks);
    }
    tracing::info!(artifact = %change.artifact().id, undone = %who, removed, put_back, left = left.len(), measured = true, n_considered = removed + put_back + left.len(), verdict = "table_undone", "one writer's changes were taken back");
    Ok(json!({ "removed": removed, "put_back": put_back, "left": left }))
}

/// Take back a file made for a table whose registration was not kept.
pub(super) fn discard(id: &str) {
    let Ok(f) = file_of(id) else { return };
    for end in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{end}", f.display()));
        if let Err(e) = std::fs::remove_file(&p) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(file = %p.display(), error = %e, "a table that was not kept left a file behind");
            }
        }
    }
}

#[cfg(test)]
mod undo_tests {
    use super::*;

    fn m(v: Value) -> Option<Map<String, Value>> {
        v.as_object().cloned()
    }

    #[test]
    fn a_row_without_one_writer_keeps_everyone_elses_edits() {
        // Dana makes it, the app changes both fields, Sam then changes one of them.
        let made = (false, None, m(json!({"unit": "4B", "cost": 1})));
        let app = (true, m(json!({"unit": "4B", "cost": 1})), m(json!({"unit": "XX", "cost": 9})));
        let sam = (false, m(json!({"unit": "XX", "cost": 9})), m(json!({"unit": "XX", "cost": 50})));
        assert_eq!(without(&[made.clone(), app.clone(), sam]), Without::Row(m(json!({"unit": "4B", "cost": 50})).unwrap()));
        assert_eq!(without(&[made.clone(), app.clone()]), Without::Row(m(json!({"unit": "4B", "cost": 1})).unwrap()));
        // The app deleted it: it comes back as it was.
        assert_eq!(without(&[made.clone(), (true, m(json!({"unit": "4B", "cost": 1})), None)]), Without::Row(m(json!({"unit": "4B", "cost": 1})).unwrap()));
        // Somebody else deleted it since: their delete stands.
        assert_eq!(without(&[made.clone(), app, (false, m(json!({"unit": "XX", "cost": 9})), None)]), Without::Leave);
        assert_eq!(without(&[made]), Without::Leave);
    }

    #[test]
    fn a_row_the_writer_made_goes_unless_somebody_built_on_it() {
        let made = (true, None, m(json!({"unit": "4B"})));
        assert_eq!(without(&[made.clone(), (true, m(json!({"unit": "4B"})), m(json!({"unit": "5C"})))]), Without::Gone);
        assert_eq!(without(&[made, (false, m(json!({"unit": "4B"})), m(json!({"unit": "5C"})))]), Without::Leave);
    }
}
