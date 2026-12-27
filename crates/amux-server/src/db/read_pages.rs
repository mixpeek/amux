//! Which code makes SQLite read, counted by SQLite itself.
//!
//! On 2026-12-26 the server read 97 GB an hour with nothing special going on. Stack samples showed
//! about 30 readers and no main one, and they count time waited, not bytes. SQLite counts the pages
//! each connection fetched because its own cache did not have them. That count is taken when a
//! connection changes hands and added to the code that held it: `read()`'s caller, `read_async`'s
//! closure, or the write's own place. Every 5 minutes one line names the ten largest
//! (verdict=db_reads_by_caller).
//!
//! These are pages asked of the system. macOS serves some from memory, so the disk may do less.
//! Covers the main database with the history attached to it; the search index has its own.

use super::ReadSite;
use rusqlite::{ffi, Connection};
use std::collections::HashMap;
use std::sync::Mutex;

const PAGE: u64 = 4096;

/// Where, and whether it was the writer.
type Who = (ReadSite, bool);

#[derive(Default)]
struct Book {
    /// The code a pooled connection was last given to, by the connection's address.
    holds: HashMap<usize, Who>,
    /// Pages and uses since the last line.
    by: HashMap<Who, (u64, u64)>,
}

static BOOK: Mutex<Option<Book>> = Mutex::new(None);

/// Pages this connection fetched since it was last asked.
fn fetched(conn: &Connection) -> u64 {
    let (mut now, mut high) = (0, 0);
    // SAFETY: `conn` is open and borrowed, and the call only reads and resets a counter in it.
    let rc = unsafe { ffi::sqlite3_db_status(conn.handle(), ffi::SQLITE_DBSTATUS_CACHE_MISS, &mut now, &mut high, 1) };
    if rc == ffi::SQLITE_OK { u64::try_from(now).unwrap_or(0) } else { 0 }
}

fn address(conn: &Connection) -> usize {
    // SAFETY: the handle is only turned into a number.
    unsafe { conn.handle() as usize }
}

fn add(book: &mut Book, who: Who, pages: u64) {
    let e = book.by.entry(who).or_default();
    e.0 += pages;
    e.1 += 1;
}

/// The connection goes to `next`: what it fetched until now belongs to whoever had it before.
/// `None` when it is closed.
pub(super) fn handed(conn: &Connection, next: Option<ReadSite>) {
    let (pages, at) = (fetched(conn), address(conn));
    let Ok(mut book) = BOOK.lock() else { return };
    let book = book.get_or_insert_with(Book::default);
    if let Some(who) = book.holds.remove(&at) {
        add(book, who, pages);
    }
    if let Some(site) = next {
        book.holds.insert(at, (site, false));
    }
}

/// One finished piece of work on the writer's connection.
pub(super) fn wrote(conn: &Connection, site: ReadSite) {
    let pages = fetched(conn);
    if let Ok(mut book) = BOOK.lock() {
        add(book.get_or_insert_with(Book::default), (site, true), pages);
    }
}

/// The rows since the last call, most pages first.
fn take() -> Vec<(Who, u64, u64)> {
    let Ok(mut book) = BOOK.lock() else { return Vec::new() };
    let by = book.as_mut().map(|b| std::mem::take(&mut b.by)).unwrap_or_default();
    let mut rows: Vec<_> = by.into_iter().map(|(who, (pages, uses))| (who, pages, uses)).collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.1));
    rows
}

pub(super) fn log(window: std::time::Duration) {
    let rows = take();
    let (pages, uses) = rows.iter().fold((0, 0), |a, r| (a.0 + r.1, a.1 + r.2));
    let top: Vec<String> = rows
        .iter()
        .take(10)
        .map(|((site, writer), p, n)| format!("{site}{} {}MB x{n}", if *writer { " (write)" } else { "" }, (p * PAGE) >> 20))
        .collect();
    tracing::info!(target: "store", verdict = "db_reads_by_caller", window_s = window.as_secs(), read_mb = (pages * PAGE) >> 20,
        callers = rows.len(), top = %top.join("; "), measured = true, n_considered = uses,
        "pages SQLite fetched from outside its own cache, by the code that held the connection");
}

#[cfg(test)]
mod tests {
    use crate::db::Store;

    #[track_caller]
    fn line() -> u32 {
        std::panic::Location::caller().line()
    }

    /// (pages, uses) booked to each line of this file so far, writes apart. Other tests share the
    /// book, so this never clears it.
    fn booked(at: u32, writer: bool) -> (u64, u64) {
        let book = super::BOOK.lock().unwrap();
        book.as_ref()
            .and_then(|b| b.by.iter().find(|((s, w), _)| *w == writer && s.to_string().ends_with(&format!("read_pages.rs:{at}"))).map(|(_, v)| *v))
            .unwrap_or_default()
    }

    #[test]
    fn a_scan_is_booked_to_the_code_that_ran_it() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("t.db");
        let store = Store::open(&path).unwrap();
        let made = line() + 1;
        store.write(|c| {
            c.execute_batch("CREATE TABLE big(id INTEGER PRIMARY KEY, x TEXT);
                WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<8000)
                INSERT INTO big SELECT i, hex(zeroblob(1000)) FROM n;")?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        assert!(booked(made, true).1 >= 1, "the write is booked to its place");
        // One dedicated connection each, so nothing waits for the pool to hand it on.
        let scan = line() + 1;
        let c = store.dedicated_read().unwrap();
        let n: i64 = c.query_row("SELECT sum(length(x)) FROM big", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 16_000_000);
        assert_eq!(booked(scan, false).1, 0, "booked before it was given back");
        drop(c);
        let look = line() + 1;
        let c = store.dedicated_read().unwrap();
        c.query_row("SELECT id FROM big WHERE id=4000", [], |r| r.get::<_, i64>(0)).unwrap();
        drop(c);
        let (scanned, looked) = (booked(scan, false).0, booked(look, false).0);
        assert!(scanned > 3900, "16 MB is over 3900 pages: {scanned}");
        assert!(looked < 200, "one row by its key: {looked}");
        // A pooled one is booked when it is handed on.
        let first = line() + 1;
        let c = store.read().unwrap();
        c.query_row("SELECT sum(length(x)) FROM big", [], |r| r.get::<_, i64>(0)).unwrap();
        drop(c);
        for _ in 0..200 {
            if booked(first, false).1 > 0 {
                break;
            }
            let held: Vec<_> = (0..4).map(|_| store.read().unwrap()).collect();
            drop(held);
        }
        assert!(booked(first, false).0 > 3900, "{:?}", booked(first, false));
    }
}
