use super::*;
use crate::db::Store;

/// A store as the server makes it, then split as scripts/split-history-db.py does.
fn split_store() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("amux.db");
    drop(Store::open(&db).unwrap());
    let c = Connection::open(&db).unwrap();
    c.execute("INSERT INTO session_events(ts, session, type, idem) VALUES (1.0, 'w', 'before', 'k1')", []).unwrap();
    c.execute("INSERT INTO _amux_state_events(rev, entity_type, entity_id, mutation, at) VALUES (1, 'issue', 'A-1', '{}', '2026-12-25T00:00:00Z')", []).unwrap();
    c.execute("ATTACH DATABASE ?1 AS h", [path_for(&db).to_string_lossy().as_ref()]).unwrap();
    for t in TABLES {
        let ddl: Vec<String> = c
            .prepare("SELECT sql FROM main.sqlite_master WHERE tbl_name = ?1 AND sql IS NOT NULL ORDER BY type = 'index'").unwrap()
            .query_map([t], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        for sql in ddl {
            let at = if sql.contains("CREATE TABLE") { "TABLE " } else { "INDEX " };
            let sql = sql.replace("IF NOT EXISTS ", "").replacen(at, &format!("{at}h."), 1);
            c.execute_batch(&sql).unwrap();
        }
        c.execute_batch(&format!("INSERT INTO h.{t} SELECT * FROM main.{t}; DROP TABLE main.{t};")).unwrap();
    }
    c.execute("UPDATE h.sqlite_sequence SET seq = 500 WHERE name = 'session_events'", []).unwrap();
    (dir, db)
}

fn one<T: rusqlite::types::FromSql>(c: &Connection, sql: &str) -> T {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn a_split_store_opens_and_every_reader_finds_the_history() {
    let (_d, db) = split_store();
    let store = Store::open(&db).unwrap();
    let c = store.read().unwrap();
    assert_eq!(one::<String>(&c, "SELECT type FROM session_events"), "before");
    assert_eq!(one::<i64>(&c, "SELECT count(*) FROM _amux_state_events"), 1);
    assert_eq!(one::<i64>(&c, "SELECT count(*) FROM token_ledger"), 0);
    let dedicated = store.dedicated_read().unwrap();
    assert_eq!(one::<i64>(&dedicated, "SELECT count(*) FROM session_events"), 1);
}

#[test]
fn without_the_history_attached_a_split_store_cannot_write() {
    // The control: what the live server did on 2026-12-25.
    let (_d, db) = split_store();
    let c = Connection::open(&db).unwrap();
    let e = c.execute("INSERT INTO _amux_state_events(rev, entity_type, entity_id, mutation, at) VALUES (2, 'issue', 'A-1', '{}', 'x')", []).unwrap_err();
    assert!(e.to_string().contains("no such table: _amux_state_events"), "{e}");
}

#[test]
fn rows_written_to_main_after_the_split_are_folded_in_and_stop_hiding_the_rest() {
    let (_d, db) = split_store();
    {
        let c = Connection::open(&db).unwrap();
        crate::api::session_verbs::ensure_fleet_tables(&c).unwrap();
        c.execute("INSERT INTO session_events(ts, session, type, idem) VALUES (2.0, 'w', 'after', 'k2')", []).unwrap();
        c.execute("INSERT INTO session_events(ts, session, type, idem) VALUES (1.0, 'w', 'before', 'k1')", []).unwrap();
        crate::db::configure_connection(&c).unwrap();
        assert_eq!(one::<i64>(&c, "SELECT count(*) FROM session_events"), 2, "main hides the history until it is folded");
    }
    let store = Store::open(&db).unwrap();
    let c = store.read().unwrap();
    let got: Vec<(i64, String)> = c.prepare("SELECT id, type FROM session_events ORDER BY id").unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
    assert_eq!(got, vec![(1, "before".to_string()), (501, "after".to_string())], "new ids follow the history's, and k1 is one event");
    assert!(!has_table(&c, "main", "session_events").unwrap());
}

#[test]
fn the_server_does_not_create_the_table_in_main_again() {
    let (_d, db) = split_store();
    let c = Connection::open(&db).unwrap();
    crate::db::configure_connection(&c).unwrap();
    crate::api::session_verbs::ensure_fleet_tables(&c).unwrap();
    assert!(!has_table(&c, "main", "session_events").unwrap());
    c.execute("INSERT INTO session_events(ts, session, type) VALUES (3.0, 'w', 'later')", []).unwrap();
    assert_eq!(one::<i64>(&c, "SELECT count(*) FROM history.session_events"), 2);
}

#[test]
fn a_checkpoint_covers_the_history_file_too() {
    let (_d, db) = split_store();
    let c = Connection::open(&db).unwrap();
    crate::db::configure_connection(&c).unwrap();
    c.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    for i in 0..200 {
        c.execute("INSERT INTO session_events(ts, session, type, data) VALUES (?1, 'w', 't', ?2)", rusqlite::params![i as f64, "x".repeat(4000)]).unwrap();
    }
    crate::db::checkpoint_passive(&c).unwrap();
    let left: (i64, i64) = c.query_row("PRAGMA history.wal_checkpoint(PASSIVE)", [], |r| Ok((r.get(1)?, r.get(2)?))).unwrap();
    assert_eq!(left.0, left.1, "every history frame is already copied");
}

#[test]
fn a_store_with_no_history_file_is_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("amux.db");
    let store = Store::open(&db).unwrap();
    let c = store.read().unwrap();
    assert!(!attached(&c).unwrap() && has_table(&c, "main", "session_events").unwrap());
    assert!(!path_for(&db).exists());
}
