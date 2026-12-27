//! What the network looked like, in its own file (`~/.amux/network.db`), the way analytics
//! keeps its events: watching a network never writes to the database amux runs from.

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SCHEMA: &str = "
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
CREATE TABLE IF NOT EXISTS nets(id TEXT PRIMARY KEY, gateway TEXT NOT NULL, maker TEXT NOT NULL DEFAULT '', first INTEGER NOT NULL, last INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS devices(id TEXT PRIMARY KEY, net TEXT NOT NULL, mac TEXT NOT NULL, ip TEXT NOT NULL, private INTEGER NOT NULL, host TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL DEFAULT '', services TEXT NOT NULL DEFAULT '[]', ports TEXT, name TEXT NOT NULL DEFAULT '', trust TEXT NOT NULL DEFAULT 'new', first INTEGER NOT NULL, last INTEGER NOT NULL, online INTEGER NOT NULL DEFAULT 1);
CREATE INDEX IF NOT EXISTS dv ON devices(net, last);
CREATE TABLE IF NOT EXISTS events(id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, kind TEXT NOT NULL, entity TEXT NOT NULL, said TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS ev ON events(ts);
CREATE TABLE IF NOT EXISTS samples(ts INTEGER PRIMARY KEY, gw_ms REAL, gw_loss REAL, net_ms REAL, net_loss REAL, dns_ms REAL, rx REAL, tx REAL);
CREATE TABLE IF NOT EXISTS talkers(ts INTEGER NOT NULL, process TEXT NOT NULL, worker TEXT NOT NULL, rx INTEGER NOT NULL, tx INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS tk ON talkers(ts);
CREATE TABLE IF NOT EXISTS findings(id TEXT PRIMARY KEY, key TEXT NOT NULL UNIQUE, area TEXT NOT NULL, source TEXT NOT NULL, body TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'new', worker TEXT NOT NULL DEFAULT '', first INTEGER NOT NULL, last INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS notes(id INTEGER PRIMARY KEY, finding TEXT NOT NULL, ts INTEGER NOT NULL, by TEXT NOT NULL, status TEXT NOT NULL, note TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS nt ON notes(finding, ts);
CREATE TABLE IF NOT EXISTS checks(id TEXT PRIMARY KEY, ts INTEGER NOT NULL, kind TEXT NOT NULL, target TEXT NOT NULL, by TEXT NOT NULL, result TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS ck ON checks(ts);
CREATE TABLE IF NOT EXISTS sources(name TEXT PRIMARY KEY, measured INTEGER NOT NULL, n INTEGER NOT NULL, said TEXT NOT NULL, tried INTEGER NOT NULL, ok INTEGER);
CREATE TABLE IF NOT EXISTS kv(k TEXT PRIMARY KEY, v TEXT NOT NULL);
-- The first version kept a failed name lookup as a name.
UPDATE devices SET host='' WHERE lower(host)='none';
";

/// How long each kind of row is kept. At one sample a minute and 25 programs a sample this
/// file stays near 100,000 rows however long it runs.
const KEEP: &[(&str, i64)] = &[("samples", 7 * 86_400), ("talkers", 3 * 86_400), ("events", 90 * 86_400), ("checks", 30 * 86_400)];

#[derive(Clone)]
pub struct Db {
    path: PathBuf,
    writer: Arc<Mutex<Option<Connection>>>,
}

impl Db {
    pub fn new(home: &Path) -> Db {
        Db { path: home.join("network.db"), writer: Arc::default() }
    }

    pub fn write<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        let mut g = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let c = match g.take() {
            Some(c) => g.insert(c),
            None => {
                let c = Connection::open(&self.path)?;
                c.busy_timeout(Duration::from_secs(10))?;
                c.execute_batch(SCHEMA)?;
                g.insert(c)
            }
        };
        let tx = c.unchecked_transaction()?;
        let r = f(&tx)?;
        tx.commit()?;
        Ok(r)
    }

    pub fn read(&self) -> rusqlite::Result<Connection> {
        if !self.path.exists() {
            self.write(|_| Ok(()))?;
        }
        let c = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        c.busy_timeout(Duration::from_secs(5))?;
        Ok(c)
    }
}

pub fn kv(c: &Connection, k: &str) -> rusqlite::Result<Option<Value>> {
    let s: Option<String> = c.query_row("SELECT v FROM kv WHERE k=?1", [k], |r| r.get(0)).optional()?;
    Ok(s.and_then(|s| serde_json::from_str(&s).ok()))
}

pub fn set_kv(c: &Connection, k: &str, v: &Value) -> rusqlite::Result<()> {
    c.execute("INSERT INTO kv(k,v) VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v", params![k, v.to_string()]).map(|_| ())
}

pub fn event(c: &Connection, ts: i64, kind: &str, entity: &str, said: &str) -> rusqlite::Result<()> {
    c.execute("INSERT INTO events(ts,kind,entity,said) VALUES(?1,?2,?3,?4)", params![ts, kind, entity, said]).map(|_| ())
}

/// One source's last look. A source that could not run keeps the time it last could.
pub fn source(c: &Connection, now: i64, name: &str, got: &Result<usize, String>) -> rusqlite::Result<()> {
    let (m, n, said) = match got {
        Ok(n) => (1, *n as i64, ""),
        Err(e) => (0, 0, e.as_str()),
    };
    c.execute(
        "INSERT INTO sources(name,measured,n,said,tried,ok) VALUES(?1,?2,?3,?4,?5,CASE WHEN ?2=1 THEN ?5 END) ON CONFLICT(name) DO UPDATE SET measured=excluded.measured, n=excluded.n, said=excluded.said, tried=excluded.tried, ok=COALESCE(excluded.ok, sources.ok)",
        params![name, m, n, said, now],
    ).map(|_| ())
}

pub fn prune(c: &Connection, now: i64) -> rusqlite::Result<()> {
    for (t, keep) in KEEP {
        c.execute(&format!("DELETE FROM {t} WHERE ts < ?1"), [now - keep])?;
    }
    Ok(())
}

/// Every row of a query as JSON objects named by its columns. `json` columns are parsed.
pub fn rows(c: &Connection, sql: &str, args: &[&dyn rusqlite::ToSql], json_cols: &[&str]) -> rusqlite::Result<Vec<Value>> {
    let mut st = c.prepare(sql)?;
    let names: Vec<String> = st.column_names().map(|s| s.to_string()).collect();
    let out = st.query_map(args, |r| {
        let mut o = serde_json::Map::new();
        for (i, n) in names.iter().enumerate() {
            use rusqlite::types::ValueRef::*;
            let v = match r.get_ref(i)? {
                Null | Blob(_) => Value::Null,
                Integer(x) => json!(x),
                Real(x) => json!(x),
                Text(t) => {
                    let s = String::from_utf8_lossy(t);
                    if json_cols.contains(&n.as_str()) { serde_json::from_str(&s).unwrap_or(Value::Null) } else { json!(s) }
                }
            };
            o.insert(n.clone(), v);
        }
        Ok(Value::Object(o))
    })?;
    out.collect()
}
