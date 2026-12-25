//! A migrated database, made once per build and copied into every new one.
//!
//! Debug builds only. Every test that opens a store used to replay the whole
//! migration chain into an empty database. The chain is the same for every
//! test of a build, so the first test to run it saves the result and the
//! others copy it. Release and deploy builds do not compile this module:
//! `apply_all_with_home` there is `run_migrations` and nothing else.
//!
//! - **When.** Only for a database with nothing in it, on a connection with no
//!   open transaction and no other database attached. Anything else takes the
//!   real migrations.
//!   `AMUX_DB_TEMPLATE=0` turns the template off.
//! - **Which.** The file name is a hash of every migration's version, name and
//!   SQL, of the source that applies them ([`SOURCES`]) and of the SQLite
//!   version, so a changed migration never meets an older template.
//! - **Where.** `<target>/<profile>/db-template/`, beside the test binaries. A
//!   binary that is not in a cargo build folder has no template.
//! - **Safe to share.** The file is written under its own temporary name,
//!   synced and renamed, and ends in a sha256 of its contents. A missing, torn
//!   or altered one is not used: the real migrations run and it is replaced.
//! - **Bounded.** The newest [`KEEP`] templates stay (a few MB each).
//! - **Times.** A fresh database holds a few rows stamped with the moment the
//!   migrations ran ([`RESTAMP`]). A copy gets its own, so a template left on a
//!   warm build folder for days does not hand out old times.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, MAIN_DB};
use sha2::Digest;

use super::migrate;

/// The Rust that a migration runs besides its SQL. `every_source_is_in_the_key`
/// fails when migrate.rs starts calling a module that is not here.
const SOURCES: &[(&str, &str)] = &[
    ("migrate.rs", include_str!("migrate.rs")),
    ("audit_archive.rs", include_str!("audit_archive.rs")),
    ("db_template.rs", include_str!("db_template.rs")),
];

/// Templates kept in one build folder, newest first.
const KEEP: usize = 8;

/// A temporary file older than this belongs to a process that died.
const STALE_TMP: Duration = Duration::from_secs(3600);

const DIGEST_LEN: usize = 32;

/// Every column a fresh migration fills from the clock, as (table, column).
/// `the_named_time_columns_are_all_of_them` compares this with two real runs.
/// `_amux_migrations.duration_ms` stays as the template's run measured it: it
/// says how long the SQL took, and a copy ran none.
#[cfg(test)]
const TIME_COLUMNS: &[(&str, &str)] = &[
    ("_amux_migrations", "applied_at"),
    ("_amux_migrations", "duration_ms"),
    ("conversation_reads", "last_id"),
    ("org_teams", "created_at"),
    ("owner_sessions", "created_at"),
    ("owner_sessions", "expires_at"),
    ("owner_sessions", "last_seen"),
    ("telegram_poll_state", "updated_at"),
];

/// Writes the time of the copy into those columns, as the migrations do.
const RESTAMP: &[&str] = &[
    "UPDATE _amux_migrations SET applied_at = strftime('%Y-%m-%dT%H:%M:%f', 'now') || '000000+00:00'",
    // 0211: "everything before today is read".
    "UPDATE conversation_reads SET last_id = CAST(strftime('%s', 'now') AS INTEGER) * 1000 WHERE reader = '*' AND conv = 'a:baseline'",
    // 0060
    "UPDATE org_teams SET created_at = CAST(strftime('%s', 'now') AS INTEGER) WHERE id = 'team_global'",
    // 0204
    "UPDATE owner_sessions SET created_at = unixepoch(), last_seen = unixepoch(), expires_at = unixepoch() + 2592000 WHERE id = 'shared'",
    // 0050, by the column's default.
    "UPDATE telegram_poll_state SET updated_at = datetime('now') WHERE id = 1",
];

/// How a database got its schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    Migrations,
    Template,
}

/// Bring `conn` to the current schema: from the template when it is empty and
/// one is ready, otherwise by the migrations.
pub(super) fn apply(conn: &mut Connection, home: Option<&Path>) -> anyhow::Result<()> {
    static LOADED: OnceLock<&'static [u8]> = OnceLock::new();
    let on = enabled(std::env::var("AMUX_DB_TEMPLATE").ok().as_deref());
    let dir = if on && is_empty(conn) { template_dir() } else { None };
    let Some(dir) = dir else { return migrate::run_migrations(conn, home) };
    let path = template_path(&dir);
    let loaded = LOADED.get().copied().or_else(|| load(&path).ok().map(|b| *LOADED.get_or_init(|| b)));
    apply_with(conn, home, &path, loaded).map(|_| ())
}

/// Copy `loaded` into `conn`, or migrate it and leave a template at `path`.
fn apply_with(conn: &mut Connection, home: Option<&Path>, path: &Path, loaded: Option<&'static [u8]>) -> anyhow::Result<Applied> {
    if let Some(bytes) = loaded {
        match install(conn, bytes) {
            Ok(()) => return Ok(Applied::Template),
            Err(e) => tracing::warn!(path = %path.display(), error = %e, verdict = "db_template_unusable",
                "the database template could not be copied; running the migrations"),
        }
    }
    migrate::run_migrations(conn, home)?;
    if let Err(e) = save(conn, path) {
        tracing::warn!(path = %path.display(), error = %e, verdict = "db_template_unsaved",
            "no database template was saved; the next database runs the migrations again");
    }
    Ok(Applied::Migrations)
}

fn enabled(setting: Option<&str>) -> bool {
    !matches!(setting.map(|v| v.trim().to_ascii_lowercase()).as_deref(), Some("0" | "false" | "off" | "no"))
}

/// Nothing in the database, nothing in flight on the connection and no other
/// database attached. `Store::open` attaches the history database before the
/// migrations, and with one there they find its tables: such a database must
/// neither take a template nor become one.
fn is_empty(conn: &Connection) -> bool {
    let n = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(1);
    conn.is_autocommit()
        && n("SELECT (SELECT COUNT(*) FROM sqlite_schema) + (SELECT COUNT(*) FROM sqlite_temp_schema)") == 0
        && n("SELECT COUNT(*) FROM pragma_database_list WHERE name NOT IN ('main', 'temp')") == 0
        && n("PRAGMA user_version") == 0
        && n("PRAGMA application_id") == 0
}

/// `<target>/<profile>/db-template` for a binary cargo built there: a test in
/// `<profile>/deps`, or a program beside that folder.
fn template_dir() -> Option<PathBuf> {
    template_dir_for(&std::env::current_exe().ok()?)
}

fn template_dir_for(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let profile = if dir.file_name()? == "deps" {
        dir.parent()?
    } else if dir.join("deps").is_dir() {
        dir
    } else {
        return None;
    };
    Some(profile.join("db-template"))
}

fn template_path(dir: &Path) -> PathBuf {
    static KEY: OnceLock<String> = OnceLock::new();
    dir.join(format!("{}.db", KEY.get_or_init(|| key(migrate::registered(), SOURCES))))
}

fn key<'a>(migrations: impl Iterator<Item = (i64, &'a str, &'a str)>, sources: &[(&str, &str)]) -> String {
    let mut h = sha2::Sha256::new();
    // Lengths go in too, so no two lists run together into the same bytes.
    let mut part = |b: &[u8]| {
        h.update((b.len() as u64).to_le_bytes());
        h.update(b);
    };
    part(rusqlite::version().as_bytes());
    for (version, name, sql) in migrations {
        part(&version.to_le_bytes());
        part(name.as_bytes());
        part(sql.as_bytes());
    }
    for (name, text) in sources {
        part(name.as_bytes());
        part(text.as_bytes());
    }
    h.finalize().iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// The database in a template file, if the file is whole. The bytes live as
/// long as the process, which loads one template once.
fn load(path: &Path) -> anyhow::Result<&'static [u8]> {
    let mut bytes = std::fs::read(path)?;
    anyhow::ensure!(bytes.len() > DIGEST_LEN, "{} bytes is no template", bytes.len());
    let digest = bytes.split_off(bytes.len() - DIGEST_LEN);
    anyhow::ensure!(sha2::Sha256::digest(&bytes)[..] == digest[..], "the template's contents do not match its sha256");
    Ok(Box::leak(bytes.into_boxed_slice()))
}

/// Copy the template over the empty database behind `conn`, page for page, with
/// SQLite's backup API: it works on a file and in memory, keeps the
/// connection's journal mode, and leaves the database empty if it fails.
fn install(conn: &mut Connection, bytes: &'static [u8]) -> anyhow::Result<()> {
    let mut from = Connection::open_in_memory()?;
    from.deserialize_bytes(MAIN_DB, bytes)?;
    {
        let copy = Backup::new(&from, conn)?;
        let step = copy.step(-1)?;
        anyhow::ensure!(step == StepResult::Done, "the copy stopped early: {step:?}");
    }
    let tx = conn.transaction()?;
    for sql in RESTAMP {
        tx.execute(sql, [])?;
    }
    tx.commit()?;
    Ok(())
}

/// Save a database the migrations just made as the template.
fn save(conn: &mut Connection, path: &Path) -> anyhow::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // A migration that drops one of these tables must update RESTAMP. Until it
    // does there is no template, rather than one that cannot be stamped.
    for sql in RESTAMP {
        conn.prepare(sql)?;
    }
    let mut bytes = conn.serialize(MAIN_DB)?.to_vec();
    anyhow::ensure!(bytes.len() > 100, "the database serialized to {} bytes", bytes.len());
    // Header bytes 18 and 19 say WAL (2) or not (1). A database opened from
    // memory cannot be WAL; the copy takes the mode of its own connection.
    bytes[18] = 1;
    bytes[19] = 1;
    let digest = sha2::Sha256::digest(&bytes);
    bytes.extend_from_slice(&digest);

    let dir = path.parent().ok_or_else(|| anyhow::anyhow!("the template has no folder"))?;
    std::fs::create_dir_all(dir)?;
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("{}-{n}.tmp", std::process::id()));
    let written = (|| {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written?;
    prune(dir);
    Ok(())
}

/// Keep the newest [`KEEP`] templates and no abandoned temporary file.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut templates: Vec<(SystemTime, PathBuf)> = Vec::new();
    for e in entries.flatten() {
        let path = e.path();
        let Ok(modified) = e.metadata().and_then(|m| m.modified()) else { continue };
        match path.extension().and_then(|x| x.to_str()) {
            Some("db") => templates.push((modified, path)),
            Some("tmp") if modified.elapsed().is_ok_and(|age| age > STALE_TMP) => {
                let _ = std::fs::remove_file(&path);
            }
            _ => {}
        }
    }
    templates.sort();
    templates.reverse();
    for (_, old) in templates.iter().skip(KEEP) {
        let _ = std::fs::remove_file(old);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn migrated() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate::run_migrations(&mut conn, None).unwrap();
        conn
    }

    /// A WAL file database, as `Store::open` configures one.
    fn file_db(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        super::super::configure_connection(&conn).unwrap();
        conn
    }

    /// Every table's rows as (column, value) lists, in rowid or key order.
    type Rows = BTreeMap<String, Vec<Vec<(String, String)>>>;

    fn rows(conn: &Connection) -> Rows {
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND sql NOT LIKE 'CREATE VIRTUAL%' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(tables.len() > 100, "only {} tables: the comparison would say little", tables.len());
        tables
            .into_iter()
            .map(|t| {
                let mut stmt = conn.prepare(&format!("SELECT * FROM \"{t}\"")).unwrap();
                let cols: Vec<String> = stmt.column_names().map(|c| c.to_string()).collect();
                let all = stmt
                    .query_map([], |r| {
                        Ok(cols.iter().enumerate().map(|(i, c)| (c.clone(), format!("{:?}", r.get_ref(i).unwrap()))).collect::<Vec<_>>())
                    })
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                (t, all)
            })
            .collect()
    }

    /// Tables, indexes, triggers and views, and every pragma the file itself
    /// keeps. Page numbers are left out: `applied_at` and `duration_ms` vary in
    /// length, so two real runs can place the same tables on different pages.
    fn schema(conn: &Connection) -> Vec<String> {
        let mut out: Vec<String> = conn
            .prepare("SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name")
            .unwrap()
            .query_map([], |r| {
                Ok(format!("{} {} {} {:?}", r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for p in ["user_version", "application_id", "page_size", "encoding", "auto_vacuum", "journal_mode", "foreign_keys"] {
            let v = conn.query_row(&format!("PRAGMA {p}"), [], |r| Ok(format!("{:?}", r.get_ref(0)?))).unwrap();
            out.push(format!("pragma {p} = {v}"));
        }
        out
    }

    /// The columns whose values differ between two databases with the same rows.
    fn differing(a: &Rows, b: &Rows) -> BTreeSet<(String, String)> {
        assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
        let mut out = BTreeSet::new();
        for (table, left) in a {
            let right = &b[table];
            assert_eq!(left.len(), right.len(), "{table} holds a different number of rows");
            for (l, r) in left.iter().zip(right) {
                for ((col, x), (_, y)) in l.iter().zip(r) {
                    if x != y {
                        out.insert((table.clone(), col.clone()));
                    }
                }
            }
        }
        out
    }

    fn named() -> BTreeSet<(String, String)> {
        TIME_COLUMNS.iter().map(|(t, c)| (t.to_string(), c.to_string())).collect()
    }

    fn template_in(dir: &Path) -> (PathBuf, &'static [u8]) {
        let path = template_path(dir);
        let mut conn = Connection::open_in_memory().unwrap();
        assert_eq!(apply_with(&mut conn, None, &path, None).unwrap(), Applied::Migrations);
        let bytes = load(&path).unwrap();
        (path, bytes)
    }

    /// The whole claim: a copy is the database the migrations make, apart from
    /// the named time columns, and those hold the time of the copy.
    #[test]
    fn a_copied_database_is_the_migrated_one_apart_from_the_named_times() {
        let dir = tempfile::tempdir().unwrap();
        let (_, bytes) = template_in(dir.path());
        let real = migrated();
        // Later than both real runs, so a column left with the template's time shows below.
        std::thread::sleep(Duration::from_millis(1100));
        let before = chrono::Utc::now();

        let mut memory = Connection::open_in_memory().unwrap();
        install(&mut memory, bytes).unwrap();
        assert_eq!(schema(&memory), schema(&real));
        let differ = differing(&rows(&memory), &rows(&real));
        assert!(differ.is_subset(&named()), "a copy differs from a migrated database outside the named time columns: {differ:?}");

        let times: (String, i64, i64, i64, i64, i64, i64) = memory
            .query_row(
                "SELECT (SELECT MIN(applied_at) FROM _amux_migrations), \
                        (SELECT last_id / 1000 FROM conversation_reads WHERE conv = 'a:baseline'), \
                        (SELECT created_at FROM org_teams WHERE id = 'team_global'), \
                        CAST(created_at AS INTEGER), CAST(last_seen AS INTEGER), CAST(expires_at AS INTEGER) - 2592000, \
                        (SELECT unixepoch(updated_at) FROM telegram_poll_state) FROM owner_sessions WHERE id = 'shared'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .unwrap();
        let applied = chrono::DateTime::parse_from_rfc3339(&times.0).expect("applied_at stays RFC 3339");
        assert!(applied.timestamp_millis() >= before.timestamp_millis(), "applied_at is the template's: {}", times.0);
        for (what, at) in [
            ("conversation_reads.last_id", times.1),
            ("org_teams.created_at", times.2),
            ("owner_sessions.created_at", times.3),
            ("owner_sessions.last_seen", times.4),
            ("owner_sessions.expires_at", times.5),
            ("telegram_poll_state.updated_at", times.6),
        ] {
            assert!(at >= before.timestamp(), "{what} kept the template's time: {at} < {}", before.timestamp());
        }

        // The same through a WAL file, the way Store::open has it.
        let mut a = file_db(&dir.path().join("copied.db"));
        install(&mut a, bytes).unwrap();
        let mut b = file_db(&dir.path().join("migrated.db"));
        migrate::run_migrations(&mut b, Some(dir.path())).unwrap();
        assert_eq!(schema(&a), schema(&b));
        let mode: String = a.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, "wal");
        let differ = differing(&rows(&a), &rows(&b));
        assert!(differ.is_subset(&named()), "{differ:?}");
        let check: String = a.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
        assert_eq!(check, "ok");
    }

    /// Two real runs a second apart show which columns come from the clock or
    /// from chance. A migration that seeds a new one fails here, and its column
    /// belongs in `TIME_COLUMNS` with a statement in `RESTAMP`.
    #[test]
    fn the_named_time_columns_are_all_of_them() {
        let first = rows(&migrated());
        std::thread::sleep(Duration::from_millis(1100));
        let mut found = differing(&first, &rows(&migrated()));
        // Two runs can take the same number of milliseconds.
        found.insert(("_amux_migrations".into(), "duration_ms".into()));
        assert_eq!(found, named());
    }

    #[test]
    fn any_changed_migration_or_source_gets_its_own_template() {
        let migs = [(1, "one", "CREATE TABLE a(x);"), (2, "two", "CREATE TABLE b(x);")];
        let src = [("migrate.rs", "fn a() {}")];
        let base = key(migs.into_iter(), &src);
        assert_eq!(base, key(migs.into_iter(), &src));
        let changed = [
            key([(1, "one", "CREATE TABLE a(y);"), migs[1]].into_iter(), &src),
            key([(1, "uno", migs[0].2), migs[1]].into_iter(), &src),
            key([(3, "one", migs[0].2), migs[1]].into_iter(), &src),
            key([migs[1], migs[0]].into_iter(), &src),
            key(migs.into_iter().take(1), &src),
            key(migs.into_iter(), &[("migrate.rs", "fn b() {}")]),
        ];
        let distinct: BTreeSet<&String> = changed.iter().chain([&base]).collect();
        assert_eq!(distinct.len(), changed.len() + 1, "{changed:?}");
        assert!(migrate::registered().count() > 200, "the real key covers every registered migration");
    }

    /// The key hashes the Rust a migration runs, so the list of files must be
    /// every module that code reaches.
    #[test]
    fn every_source_is_in_the_key() {
        let listed: BTreeSet<&str> = SOURCES.iter().map(|(n, _)| n.trim_end_matches(".rs")).collect();
        let module = regex::Regex::new(r"\b(?:super|crate::db)::\{?([a-z_]+)").unwrap();
        for (file, text) in SOURCES.iter().filter(|(n, _)| *n != "db_template.rs") {
            let shipped = text.split("\n#[cfg(test)]\nmod ").next().unwrap();
            let code: String = shipped.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
            for m in module.captures_iter(&code) {
                assert!(listed.contains(&m[1]), "{file} uses {}, which is not in SOURCES", &m[1]);
            }
            let outside = code.replace("crate::db::", "");
            assert!(!outside.contains("crate::"), "{file} calls code outside db/, which the template's key does not cover");
        }
    }

    /// A template cut short, emptied or altered is never copied; the database
    /// is migrated for real and the file is whole again afterwards.
    #[test]
    fn a_damaged_template_falls_back_to_the_migrations_and_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = template_in(dir.path());
        let whole = std::fs::read(&path).unwrap();
        let mut flipped = whole.clone();
        flipped[whole.len() / 2] ^= 1;
        for (what, bytes) in [
            ("empty", &whole[..0]),
            ("torn", &whole[..whole.len() / 2]),
            ("no digest", &whole[..whole.len() - DIGEST_LEN]),
            ("altered", &flipped[..]),
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert!(load(&path).is_err(), "{what} template was accepted");
        }
        let mut conn = Connection::open_in_memory().unwrap();
        assert_eq!(apply_with(&mut conn, None, &path, load(&path).ok()).unwrap(), Applied::Migrations);
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM _amux_migrations", [], |r| r.get(0)).unwrap();
        assert_eq!(n as usize, migrate::registered().count());
        let mut next = Connection::open_in_memory().unwrap();
        assert_eq!(apply_with(&mut next, None, &path, load(&path).ok()).unwrap(), Applied::Template);
    }

    /// Whole by its sha256 and still no database: the copy fails, the database
    /// is left empty, and the migrations run on it.
    #[test]
    fn a_template_sqlite_cannot_read_leaves_the_database_to_the_migrations() {
        let dir = tempfile::tempdir().unwrap();
        let junk: &'static [u8] = Box::leak(vec![7u8; 8192].into_boxed_slice());
        let mut conn = file_db(&dir.path().join("a.db"));
        assert!(install(&mut conn, junk).is_err());
        assert!(is_empty(&conn));
        assert_eq!(apply_with(&mut conn, None, &template_path(dir.path()), Some(junk)).unwrap(), Applied::Migrations);
    }

    #[test]
    fn only_an_empty_database_takes_the_template() {
        let mut conn = Connection::open_in_memory().unwrap();
        assert!(is_empty(&conn));
        conn.execute_batch("BEGIN").unwrap();
        assert!(!is_empty(&conn), "a transaction is open");
        conn.execute_batch("COMMIT; ATTACH DATABASE ':memory:' AS history").unwrap();
        assert!(!is_empty(&conn), "the migrations would see the attached history");
        conn.execute_batch("DETACH DATABASE history; PRAGMA user_version = 3").unwrap();
        assert!(!is_empty(&conn), "somebody versioned it");
        conn.execute_batch("PRAGMA user_version = 0; CREATE TABLE kept(x); INSERT INTO kept VALUES (7)").unwrap();
        assert!(!is_empty(&conn));
        apply(&mut conn, None).unwrap();
        let kept: i64 = conn.query_row("SELECT x FROM kept", [], |r| r.get(0)).unwrap();
        assert_eq!(kept, 7, "a database with something in it is migrated in place");
        assert!(!is_empty(&migrated()));
    }

    #[test]
    fn the_switch_and_the_folder() {
        for off in ["0", "false", "OFF", " no "] {
            assert!(!enabled(Some(off)), "{off:?}");
        }
        assert!(enabled(None) && enabled(Some("1")) && enabled(Some("")));

        let target = tempfile::tempdir().unwrap();
        let debug = target.path().join("debug");
        std::fs::create_dir_all(debug.join("deps")).unwrap();
        let want = Some(debug.join("db-template"));
        assert_eq!(template_dir_for(&debug.join("deps/amux_server-1a2b")), want);
        assert_eq!(template_dir_for(&debug.join("amux-server")), want, "a server a test starts shares it");
        assert_eq!(template_dir_for(&target.path().join("bin/amux-server-rs")), None, "an installed program has none");
        assert!(template_dir().is_some(), "this test binary must find a folder, or no test uses the template");
    }

    /// nextest starts one process per test, so many meet an empty folder at
    /// once. Each gets a whole database and one template is left.
    #[test]
    fn many_at_once_each_get_a_whole_database_and_leave_one_template() {
        let dir = tempfile::tempdir().unwrap();
        let path = template_path(dir.path());
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..2 {
                        let mut conn = Connection::open_in_memory().unwrap();
                        apply_with(&mut conn, None, &path, load(&path).ok()).unwrap();
                        let n: i64 = conn.query_row("SELECT COUNT(*) FROM _amux_migrations", [], |r| r.get(0)).unwrap();
                        assert_eq!(n as usize, migrate::registered().count());
                    }
                });
            }
        });
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(left, vec![path.clone()]);
        load(&path).unwrap();
    }

    #[test]
    fn old_templates_and_abandoned_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str, age: u64| {
            let p = dir.path().join(name);
            std::fs::write(&p, "x").unwrap();
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(SystemTime::now() - Duration::from_secs(age)).unwrap();
        };
        for i in 0..KEEP as u64 + 3 {
            at(&format!("t{i:02}.db"), 10 + i);
        }
        at("dead.1-0.tmp", 7200);
        at("live.2-0.tmp", 5);
        prune(dir.path());
        let left: BTreeSet<String> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
        let want: BTreeSet<String> = (0..KEEP).map(|i| format!("t{i:02}.db")).chain(["live.2-0.tmp".to_string()]).collect();
        assert_eq!(left, want);
    }
}
