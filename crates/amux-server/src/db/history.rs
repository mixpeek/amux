//! The history file: `amux-history.db`, beside `amux.db`.
//!
//! On 2026-12-25 the owner split three append-only tables out of a 25 GB store
//! (scripts/split-history-db.py), which made it 13.7 GB. A server that does not
//! open the second file answers "no such table: _amux_state_events" to every
//! mutation, schedule and sync: for the minutes between the split and this file
//! being on main, that is what the live one did.
//!
//! Every connection attaches it, so a bare table name still finds its table:
//! SQLite looks in `main` first, then in attached files. That order is also the
//! trap. A table of the same name in `main` HIDES the history, and
//! `ensure_fleet_tables` recreated an empty `session_events` there within a
//! minute of the split, in front of 1.4 million rows. So the writer's first
//! connection folds such a table back into the history and drops it, and the
//! code that creates it asks `holds` first.
//!
//! A store with no history file (a new install, a test) is unchanged.
use rusqlite::Connection;
use std::path::{Path, PathBuf};

pub const TABLES: [&str; 3] = ["token_ledger", "session_events", "_amux_state_events"];

/// Folding runs before the server answers. More rows than this in `main` means
/// the split itself did not finish, which is its own script's to resume.
const FOLD_MAX_ROWS: i64 = 500_000;

pub fn path_for(main_db: &Path) -> PathBuf {
    main_db.with_file_name("amux-history.db")
}

/// Attach the history file if the store has one. Safe to call twice.
pub fn attach(conn: &Connection) -> rusqlite::Result<bool> {
    let Some(main) = conn.path().filter(|p| !p.is_empty()).map(PathBuf::from) else { return Ok(false) };
    // Only the store itself: `amux.db` names its own history, and no other file does.
    if main.file_name().and_then(|n| n.to_str()) != Some("amux.db") {
        return Ok(false);
    }
    let file = path_for(&main);
    if !file.is_file() {
        return Ok(false);
    }
    if attached(conn)? {
        return Ok(true);
    }
    conn.execute("ATTACH DATABASE ?1 AS history", [file.to_string_lossy().as_ref()])?;
    conn.pragma_update(Some("history"), "synchronous", "NORMAL")?;
    Ok(true)
}

fn attached(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_database_list WHERE name = 'history')", [], |r| r.get(0))
}

fn has_table(conn: &Connection, schema: &str, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {schema}.sqlite_master WHERE type = 'table' AND name = ?1)"), [table], |r| r.get(0))
}

/// Whether `table` lives in the attached history file, so nobody creates it in `main`.
pub fn holds(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    Ok(attached(conn)? && has_table(conn, "history", table)?)
}

/// Move the rows of any table that is in both files into the history and drop
/// the one in `main`. Rows get new ids, after every id the history has given
/// out; a row whose `idem` the history already holds is the same event.
pub fn fold(conn: &mut Connection) -> rusqlite::Result<()> {
    for table in TABLES {
        if !holds(conn, table)? || !has_table(conn, "main", table)? {
            continue;
        }
        let rows: i64 = conn.query_row(&format!("SELECT count(*) FROM main.{table}"), [], |r| r.get(0))?;
        if rows > FOLD_MAX_ROWS {
            tracing::error!(table, rows, measured = true, n_considered = rows, verdict = "history_hidden",
                "this table is in amux.db and in amux-history.db, and the first hides the second; finish scripts/split-history-db.py");
            continue;
        }
        let columns: Vec<String> = conn
            .prepare("SELECT m.name FROM pragma_table_info(?1, 'main') m JOIN pragma_table_info(?1, 'history') h ON h.name = m.name WHERE m.name <> 'id' ORDER BY m.cid")?
            .query_map([table], |r| r.get::<_, String>(0))?
            .collect::<Result<_, _>>()?;
        let columns = columns.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(", ");
        let tx = conn.transaction()?;
        let moved = tx.execute(&format!("INSERT OR IGNORE INTO history.{table} ({columns}) SELECT {columns} FROM main.{table} ORDER BY id"), [])?;
        tx.execute_batch(&format!("DROP TABLE main.{table}"))?;
        tx.commit()?;
        tracing::warn!(table, moved, measured = true, n_considered = rows, verdict = "history_folded",
            "rows written to amux.db after the split are in amux-history.db with the rest");
    }
    Ok(())
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;
