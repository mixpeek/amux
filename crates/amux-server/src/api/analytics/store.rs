//! Analytics keeps its events in its own file, `~/.amux/analytics.db`. A busy website
//! writes there and never waits on, or slows, the database amux itself runs from.

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SCHEMA: &str = r#"
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
CREATE TABLE IF NOT EXISTS projects(id TEXT PRIMARY KEY, key TEXT NOT NULL UNIQUE, body TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS events(id INTEGER PRIMARY KEY, project TEXT NOT NULL, uuid TEXT NOT NULL, ts INTEGER NOT NULL, event TEXT NOT NULL, person TEXT NOT NULL, session TEXT NOT NULL, props TEXT NOT NULL);
CREATE UNIQUE INDEX IF NOT EXISTS ev_uuid ON events(project, uuid);
CREATE INDEX IF NOT EXISTS ev_time ON events(project, ts);
CREATE INDEX IF NOT EXISTS ev_name ON events(project, event, ts);
CREATE INDEX IF NOT EXISTS ev_person ON events(project, person, ts);
CREATE TABLE IF NOT EXISTS aliases(project TEXT NOT NULL, anon TEXT NOT NULL, person TEXT NOT NULL, PRIMARY KEY(project, anon));
CREATE TABLE IF NOT EXISTS people(project TEXT NOT NULL, id TEXT NOT NULL, first INTEGER NOT NULL, last INTEGER NOT NULL, props TEXT NOT NULL, PRIMARY KEY(project, id));
CREATE INDEX IF NOT EXISTS al_person ON aliases(project, person);
CREATE INDEX IF NOT EXISTS ev_contact ON events(ts) WHERE json_extract(props,'$."$contact"') IS NOT NULL;
CREATE INDEX IF NOT EXISTS ev_session ON events(project, session, ts);
CREATE INDEX IF NOT EXISTS pp_last ON people(project, last);
CREATE TABLE IF NOT EXISTS saved(id TEXT PRIMARY KEY, project TEXT NOT NULL, kind TEXT NOT NULL, updated INTEGER NOT NULL, body TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS sv ON saved(project, kind, updated);
"#;

/// One event, as it will be stored.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub uuid: String,
    pub ts: i64,
    pub event: String,
    pub person: String,
    pub props: Value,
}

#[derive(Clone)]
pub struct Db {
    path: PathBuf,
    writer: Arc<Mutex<Option<Connection>>>,
}

impl Db {
    pub fn new(home: &Path) -> Db {
        Db { path: home.join("analytics.db"), writer: Arc::default() }
    }

    pub fn write<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        let mut g = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let c = match g.take() {
            Some(c) => g.insert(c),
            None => {
                let c = Connection::open(&self.path)?;
                c.busy_timeout(Duration::from_secs(10))?;
                c.execute_batch(SCHEMA)?;
                c.execute_batch(super::replay::SCHEMA)?;
                g.insert(c)
            }
        };
        let tx = c.unchecked_transaction()?;
        let r = f(&tx)?;
        tx.commit()?;
        Ok(r)
    }

    /// A connection SQLite itself will not let write, and that can open no other file.
    pub fn read(&self) -> rusqlite::Result<Connection> {
        if !self.path.exists() {
            self.write(|_| Ok(()))?;
        }
        let c = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        c.busy_timeout(Duration::from_secs(5))?;
        c.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_ATTACHED, 0)?;
        Ok(c)
    }

    /// The same, where each table's plain name holds one project's rows, for a person's
    /// own SQL: a question asked of one site must not count another. `main.events` is
    /// every project, for whoever means that.
    pub fn read_one(&self, project: &str) -> rusqlite::Result<Connection> {
        let c = self.read()?;
        let id = project.replace('\'', "''");   // a view takes no parameters
        for (table, key) in [("events", "project"), ("people", "project"), ("aliases", "project"), ("saved", "project"), ("replays", "project"), ("replay_parts", "project"), ("projects", "id")] {
            c.execute_batch(&format!("CREATE TEMP VIEW {table} AS SELECT * FROM main.{table} WHERE {key}='{id}'"))?;
        }
        Ok(c)
    }
}

pub fn project_by_key(c: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    c.query_row("SELECT id FROM projects WHERE key=?1", [key], |r| r.get(0)).optional()
}

/// Store events. A repeated `uuid` is the same event sent twice and is kept once.
pub fn add(c: &Connection, project: &str, list: &[Event]) -> rusqlite::Result<usize> {
    let mut n = 0;
    for e in list {
        let session = e.props["$session_id"].as_str().unwrap_or("");
        let new = c.prepare_cached("INSERT OR IGNORE INTO events(project,uuid,ts,event,person,session,props) VALUES(?1,?2,?3,?4,?5,?6,?7)")?
            .execute(params![project, e.uuid, e.ts, e.event, e.person, session, e.props.to_string()])?;
        if new == 0 {
            continue;
        }
        n += 1;
        // Signing in joins what this browser did before to the person.
        // `$join` says the same about two ids of one browser, with nobody signing in.
        if e.event == "$identify" || e.event == "$join" {
            // An id that already stands for somebody is that somebody: names never chain.
            let person: String = c.query_row("SELECT person FROM aliases WHERE project=?1 AND anon=?2", params![project, e.person], |r| r.get(0)).optional()?.unwrap_or_else(|| e.person.clone());
            if let Some(a) = e.props["$anon_distinct_id"].as_str().filter(|a| !a.is_empty() && *a != person) {
                c.execute("INSERT OR IGNORE INTO aliases(project,anon,person) VALUES(?1,?2,?3)", params![project, a, person])?;
                c.execute("UPDATE aliases SET person=?3 WHERE project=?1 AND person=?2", params![project, a, person])?;
                // What the browser knew before signing in stays: when and how they first came.
                let was: Option<(i64, i64, String)> = c.query_row("SELECT first,last,props FROM people WHERE project=?1 AND id=?2", params![project, a], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
                if let Some((first, last, props)) = was {
                    c.execute("INSERT INTO people(project,id,first,last,props) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(project,id) DO UPDATE SET first=MIN(first,excluded.first), last=MAX(last,excluded.last), props=json_patch(excluded.props,props)", params![project, person, first, last, props])?;
                }
                c.execute("DELETE FROM people WHERE project=?1 AND id=?2", params![project, a])?;
            }
        }
        let id: String = c.prepare_cached("SELECT person FROM aliases WHERE project=?1 AND anon=?2")?.query_row(params![project, e.person], |r| r.get(0)).optional()?.unwrap_or_else(|| e.person.clone());
        let old: Option<(i64, i64, String)> = c.prepare_cached("SELECT first,last,props FROM people WHERE project=?1 AND id=?2")?.query_row(params![project, id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
        let (first, last, props) = old.unwrap_or((e.ts, e.ts, "{}".into()));
        let mut p: Value = serde_json::from_str(&props).unwrap_or_else(|_| json!({}));
        if let Some(o) = p.as_object_mut() {
            for (k, v) in e.props["$set_once"].as_object().into_iter().flatten() {
                o.entry(k.clone()).or_insert_with(|| v.clone());
            }
            // Who a link was sent to, not who opened it: links get forwarded.
            if let Some(v) = e.props.get("$contact").filter(|v| v.is_string()) {
                o.entry("$contact").or_insert_with(|| v.clone());
            }
            // Where they first came from, under the names PostHog gives them.
            if e.event == "$pageview" && e.props["$channel"].is_string() {
                for (k, from) in [("$initial_channel", "$channel"), ("$initial_utm_source", "$source"), ("$initial_utm_campaign", "$campaign"), ("$initial_referring_domain", "$referring_domain"), ("$initial_pathname", "$pathname")] {
                    if let Some(v) = e.props.get(from).filter(|v| !v.is_null()) {
                        o.entry(k).or_insert_with(|| v.clone());
                    }
                }
            }
            for (k, v) in e.props["$set"].as_object().into_iter().flatten() {
                o.insert(k.clone(), v.clone());
            }
        }
        c.prepare_cached("INSERT INTO people(project,id,first,last,props) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(project,id) DO UPDATE SET first=excluded.first,last=excluded.last,props=excluded.props")?
            .execute(params![project, id, first.min(e.ts), last.max(e.ts), p.to_string()])?;
    }
    Ok(n)
}
