//! Streams: fast data that never ends, such as captures, metrics and logs (docs/design/platform-plan.md,
//! "Adding a feature").
//!
//! A stream is only added to. It lives in a file of its own, so nothing here touches amux.db, and a batch of
//! events is one row, so a thousand events cost one write. What makes "never ends" safe is set when the
//! stream is made and cannot be left out:
//!
//! - **A time limit.** An event past it is never shown, whether or not it has been deleted yet.
//! - **A size limit.** The oldest batches go first.
//! - **Its fields.** Anything else in an event is thrown away and counted, so what is not listed is not kept.
//! - **A pace.** A minute may bring a tenth of the size limit. More is refused and counted.
//!
//! A reader holds the number of the last event it saw. If that has since been deleted it is told how many it
//! missed, and a gap never looks like quiet.
//!
//! This is storage alone: `streams.rs` decides who may call it and which writers' events they may see.

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

pub(super) const MAX_EVENTS: usize = 5_000;
const MAX_TEXT: usize = 4_096;
/// The most events one read looks through. A filter that matches nothing would otherwise read a whole stream.
const MAX_LOOK: usize = 100_000;
const MB: i64 = 1024 * 1024;

#[derive(Debug, PartialEq)]
pub(super) enum Fault {
    Bad(&'static str),
    TooFast,
    Store(String),
}
impl From<rusqlite::Error> for Fault {
    fn from(e: rusqlite::Error) -> Self {
        Fault::Store(e.to_string())
    }
}
impl From<serde_json::Error> for Fault {
    fn from(e: serde_json::Error) -> Self {
        Fault::Store(e.to_string())
    }
}

/// Who wrote a batch, or whose events a reader may see: person, worker, app.
pub(super) type Marks = [Option<String>; 3];

/// What a new stream is told once.
pub(super) struct Shape<'a> {
    pub fields: &'a [(String, String)],
    pub keep_hours: i64,
    pub max_mb: i64,
}

pub(super) fn create(c: &Connection, s: &Shape) -> Result<(), Fault> {
    if s.fields.is_empty() || s.fields.len() > 60 {
        return Err(Fault::Bad("a stream has between 1 and 60 fields"));
    }
    let name = |n: &str| n.len() <= 40 && n.starts_with(|c: char| c.is_ascii_lowercase()) && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    for (i, (n, k)) in s.fields.iter().enumerate() {
        if !name(n) || matches!(n.as_str(), "n" | "at") || s.fields[..i].iter().any(|(m, _)| m == n) {
            return Err(Fault::Bad("a field's name is small letters, digits and _, used once, and not n or at"));
        }
        if !matches!(k.as_str(), "text" | "number" | "whole" | "yes-no") {
            return Err(Fault::Bad("a field is text, number, whole or yes-no"));
        }
    }
    if !(1..=24 * 90).contains(&s.keep_hours) || !(1..=1024).contains(&s.max_mb) {
        return Err(Fault::Bad("a stream keeps between 1 hour and 90 days, and between 1 and 1024 MB"));
    }
    c.execute_batch(
        "CREATE TABLE about (one INTEGER PRIMARY KEY CHECK (one = 1), fields TEXT NOT NULL, keep_ms INTEGER NOT NULL, max_bytes INTEGER NOT NULL,
             next INTEGER NOT NULL DEFAULT 1, bytes INTEGER NOT NULL DEFAULT 0, minute INTEGER NOT NULL DEFAULT 0, minute_bytes INTEGER NOT NULL DEFAULT 0,
             refused INTEGER NOT NULL DEFAULT 0, dropped INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE batch (first INTEGER PRIMARY KEY, count INTEGER NOT NULL, at_ms INTEGER NOT NULL, bytes INTEGER NOT NULL,
             person TEXT, worker TEXT, app TEXT, body BLOB NOT NULL);",
    )?;
    c.execute("INSERT INTO about (one, fields, keep_ms, max_bytes) VALUES (1, ?1, ?2, ?3)", params![serde_json::to_string(s.fields)?, s.keep_hours * 3_600_000, s.max_mb * MB])?;
    Ok(())
}

struct About {
    fields: Vec<(String, String)>,
    keep_ms: i64,
    max_bytes: i64,
    next: i64,
    bytes: i64,
    minute: i64,
    minute_bytes: i64,
}

fn about(c: &Connection) -> Result<About, Fault> {
    let (fields, a) = c.prepare_cached("SELECT fields, keep_ms, max_bytes, next, bytes, minute, minute_bytes FROM about")?.query_row([], |r| {
        Ok((r.get::<_, String>(0)?, About { fields: vec![], keep_ms: r.get(1)?, max_bytes: r.get(2)?, next: r.get(3)?, bytes: r.get(4)?, minute: r.get(5)?, minute_bytes: r.get(6)? }))
    })?;
    Ok(About { fields: serde_json::from_str(&fields)?, ..a })
}

/// The value if it is of this kind. Long text is cut, on a character.
fn fit(kind: &str, v: &Value) -> Option<Value> {
    match (kind, v) {
        ("text", Value::String(s)) if s.len() > MAX_TEXT => {
            let end = (0..=MAX_TEXT).rev().find(|i| s.is_char_boundary(*i))?;
            Some(json!(s[..end]))
        }
        ("text", Value::String(_)) | ("number", Value::Number(_)) | ("yes-no", Value::Bool(_)) => Some(v.clone()),
        ("whole", Value::Number(n)) if n.is_i64() => Some(v.clone()),
        _ => None,
    }
}

#[derive(Debug, PartialEq)]
pub(super) struct Added {
    pub first: i64,
    pub last: i64,
    /// Values thrown away: not a field of this stream, or not of its kind.
    pub dropped: i64,
}

/// Add events that arrived together. All are kept or none.
pub(super) fn append(c: &mut Connection, by: &Marks, events: &[Map<String, Value>], now_ms: i64) -> Result<Added, Fault> {
    if events.is_empty() || events.len() > MAX_EVENTS {
        return Err(Fault::Bad("a batch has between 1 and 5000 events"));
    }
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let a = about(&tx)?;
    let mut dropped = 0i64;
    let rows: Vec<Vec<Value>> = events.iter().map(|e| {
        let row: Vec<Value> = a.fields.iter().map(|(n, k)| e.get(n).and_then(|v| fit(k, v)).unwrap_or(Value::Null)).collect();
        let kept = row.iter().filter(|v| !v.is_null()).count();
        dropped += (e.values().filter(|v| !v.is_null()).count() - kept) as i64;
        row
    }).collect();
    // An event to a line, so a reader can pass over one without taking it apart. JSON has no bare line ends.
    let mut body = Vec::with_capacity(rows.len() * 64);
    for row in &rows {
        serde_json::to_writer(&mut body, row)?;
        body.push(b'\n');
    }
    let (size, count, minute) = (body.len() as i64, events.len() as i64, now_ms / 60_000);
    let so_far = if a.minute == minute { a.minute_bytes } else { 0 };
    // One batch may always go through a quiet minute, unless it could not be held at all.
    if size > a.max_bytes / 2 || (so_far > 0 && so_far + size > a.max_bytes / 10) {
        tx.execute("UPDATE about SET refused = refused + ?1", [count])?;
        tx.commit()?;
        return Err(Fault::TooFast);
    }
    tx.prepare_cached("INSERT INTO batch (first, count, at_ms, bytes, person, worker, app, body) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)")?
        .execute(params![a.next, count, now_ms, size, by[0], by[1], by[2], body])?;
    let freed = trim(&tx, now_ms - a.keep_ms, a.bytes + size - a.max_bytes)?;
    tx.prepare_cached("UPDATE about SET next = next + ?1, bytes = bytes + ?2, minute = ?3, minute_bytes = ?4, dropped = dropped + ?5")?
        .execute(params![count, size - freed, minute, so_far + size, dropped])?;
    tx.commit()?;
    Ok(Added { first: a.next, last: a.next + count - 1, dropped })
}

/// Delete from the oldest: all before `before_ms`, and then until `over` bytes are gone.
fn trim(c: &Connection, before_ms: i64, over: i64) -> Result<i64, Fault> {
    let (mut freed, mut upto) = (0i64, 0i64);
    let mut q = c.prepare_cached("SELECT first, at_ms, bytes FROM batch ORDER BY first")?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        if r.get::<_, i64>(1)? >= before_ms && freed >= over {
            break;
        }
        freed += r.get::<_, i64>(2)?;
        upto = r.get(0)?;
    }
    drop(rows);
    if upto > 0 {
        c.prepare_cached("DELETE FROM batch WHERE first <= ?1")?.execute([upto])?;
    }
    Ok(freed)
}

/// Delete what is past its time, for a stream nobody adds to any more.
pub(super) fn sweep(c: &mut Connection, now_ms: i64) -> Result<i64, Fault> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let a = about(&tx)?;
    let freed = trim(&tx, now_ms - a.keep_ms, 0)?;
    tx.execute("UPDATE about SET bytes = bytes - ?1", [freed])?;
    tx.commit()?;
    Ok(freed)
}

/// Which events a reader wants.
#[derive(Default)]
pub(super) struct Want<'a> {
    /// Those after this number. Without it, the newest `limit`.
    pub after: Option<i64>,
    pub limit: usize,
    /// Field and value, all of which must match.
    pub only: &'a [(String, Value)],
}

pub(super) struct Page {
    pub events: Vec<Value>,
    /// Ask for what is after this next time.
    pub next: i64,
    /// Events after `after` that are gone. None when the reader may see only some writers' events, since the
    /// number would tell of the others'.
    pub missed: Option<i64>,
    /// There is more to look through: after `next`, or for the newest, further back.
    pub more: bool,
}

/// Whether `what` is somewhere in `line`.
fn finds(line: &[u8], what: &[u8]) -> bool {
    let Some((first, rest)) = what.split_first() else { return true };
    let mut from = line;
    while let Some(i) = from.iter().position(|b| b == first) {
        from = &from[i + 1..];
        if from.starts_with(rest) {
            return true;
        }
    }
    false
}

/// Events a reader may see: those whose writer has every mark in `mine`.
pub(super) fn read(c: &Connection, mine: &Marks, want: &Want, now_ms: i64) -> Result<Page, Fault> {
    let a = about(c)?;
    let limit = want.limit.clamp(1, MAX_EVENTS);
    let place = |n: &str| a.fields.iter().position(|(f, _)| f == n);
    let mut only = Vec::new();
    for (n, v) in want.only {
        only.push((place(n).ok_or(Fault::Bad("that is not a field of this stream"))?, v));
    }
    let written = only.iter().map(|(_, v)| serde_json::to_vec(v)).collect::<Result<Vec<_>, _>>()?;
    let oldest_ms = now_ms - a.keep_ms;
    let whole = mine.iter().all(Option::is_none);
    let missed = match want.after {
        Some(after) => {
            let first: Option<i64> = c.prepare_cached("SELECT first FROM batch WHERE at_ms >= ?1 ORDER BY first LIMIT 1")?.query_row([oldest_ms], |r| r.get(0)).optional()?;
            (first.unwrap_or(a.next) - after - 1).max(0)
        }
        None => 0,
    };
    let newest = want.after.is_none();
    // A batch's last number is one less than the next batch's first, so the batch holding `after` is the
    // newest that starts at or before it.
    let from: i64 = match want.after {
        Some(n) => c.prepare_cached("SELECT COALESCE(MAX(first), 0) FROM batch WHERE first <= ?1")?.query_row([n.saturating_add(1)], |r| r.get(0))?,
        None => 0,
    };
    let sql = format!(
        "SELECT first, at_ms, body FROM batch WHERE first >= ?1 AND at_ms >= ?2 AND (?3 IS NULL OR person IS ?3) AND (?4 IS NULL OR worker IS ?4)
         AND (?5 IS NULL OR app IS ?5) ORDER BY first {}",
        if newest { "DESC" } else { "ASC" }
    );
    let mut q = c.prepare_cached(&sql)?;
    let mut rows = q.query(params![from, oldest_ms, mine[0], mine[1], mine[2]])?;
    let (mut events, mut next, mut more) = (Vec::new(), want.after.unwrap_or(0).min(a.next - 1), false);
    let mut looked = 0;
    while let Some(r) = rows.next()? {
        if looked >= MAX_LOOK || events.len() == limit {
            more = !newest || looked >= MAX_LOOK;
            break;
        }
        let (first, at): (i64, i64) = (r.get(0)?, r.get(1)?);
        let body = r.get_ref(2)?.as_blob().map_err(|e| Fault::Store(e.to_string()))?;
        let mut numbered: Vec<(i64, &[u8])> = body.split(|b| *b == b'\n').filter(|l| !l.is_empty()).enumerate().map(|(i, l)| (first + i as i64, l)).collect();
        looked += numbered.len();
        if newest {
            numbered.reverse();
        }
        for (n, line) in numbered {
            if want.after.is_some_and(|after| n <= after) {
                continue;
            }
            if events.len() == limit {
                more = !newest;
                break;
            }
            next = next.max(n);
            // What is not written in the line cannot be in the event. The field is compared after that.
            if !written.iter().all(|w| finds(line, w)) {
                continue;
            }
            let row: Vec<Value> = serde_json::from_slice(line)?;
            if only.iter().all(|(i, v)| row.get(*i) == Some(*v)) {
                let mut e: Map<String, Value> = a.fields.iter().zip(row).filter(|(_, v)| !v.is_null()).map(|((f, _), v)| (f.clone(), v)).collect();
                e.insert("n".into(), json!(n));
                e.insert("at".into(), json!(at));
                events.push(Value::Object(e));
            }
        }
    }
    if newest {
        events.reverse();
        next = next.max(0);
    }
    Ok(Page { events, next, missed: whole.then_some(missed), more })
}

/// How it stands. For those who may see all of it.
pub(super) fn describe(c: &Connection) -> Result<Value, Fault> {
    let a = about(c)?;
    let (refused, dropped): (i64, i64) = c.query_row("SELECT refused, dropped FROM about", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let (batches, kept): (i64, i64) = c.query_row("SELECT COUNT(*), COALESCE(SUM(count), 0) FROM batch", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(json!({
        "fields": a.fields.iter().map(|(n, k)| json!({ "name": n, "kind": k })).collect::<Vec<_>>(),
        "keep_hours": a.keep_ms / 3_600_000, "max_mb": a.max_bytes / MB, "measured": true,
        "events_ever": a.next - 1, "events_kept": kept, "batches": batches, "bytes": a.bytes, "events_refused": refused, "values_dropped": dropped,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;
    fn fields() -> Vec<(String, String)> {
        [("host", "text"), ("bytes", "whole"), ("ok", "yes-no")].map(|(a, b)| (a.to_string(), b.to_string())).to_vec()
    }
    fn stream(keep_hours: i64, max_mb: i64) -> Connection {
        let c = Connection::open_in_memory().unwrap();
        create(&c, &Shape { fields: &fields(), keep_hours, max_mb }).unwrap();
        c
    }
    fn some(n: usize, host: &str) -> Vec<Map<String, Value>> {
        (0..n).map(|i| json!({ "host": host, "bytes": i, "ok": true }).as_object().unwrap().clone()).collect()
    }
    fn by(worker: &str) -> Marks {
        [None, Some(worker.to_string()), None]
    }
    const ALL: Marks = [None, None, None];
    fn numbers(p: &Page) -> Vec<i64> {
        p.events.iter().map(|e| e["n"].as_i64().unwrap()).collect()
    }

    #[test]
    fn a_reader_who_keeps_up_gets_each_event_once_and_in_order() {
        let mut c = stream(1, 10);
        let (mut seen, mut after) = (vec![], 0);
        for i in 0..50 {
            append(&mut c, &by("a"), &some(7, "h"), NOW + i).unwrap();
            loop {
                let p = read(&c, &ALL, &Want { after: Some(after), limit: 3, ..Want::default() }, NOW + i).unwrap();
                assert_eq!(p.missed, Some(0));
                seen.extend(numbers(&p));
                after = p.next;
                if !p.more {
                    break;
                }
            }
        }
        assert_eq!(seen, (1..=350).collect::<Vec<i64>>());
        let last = read(&c, &ALL, &Want { limit: 4, ..Want::default() }, NOW + 60).unwrap();
        assert_eq!((numbers(&last), last.next), (vec![347, 348, 349, 350], 350), "the newest, oldest of them first");
    }

    #[test]
    fn it_stays_within_its_size_and_says_what_a_slow_reader_missed() {
        let mut c = stream(24, 1);
        let big = |i: i64| vec![json!({ "host": "x".repeat(4000), "bytes": i }).as_object().unwrap().clone(); 10];
        for i in 0..200 {
            append(&mut c, &by("a"), &big(i), NOW + i * 60_000).unwrap();
            let real: i64 = c.query_row("SELECT SUM(bytes) FROM batch", [], |r| r.get(0)).unwrap();
            let d = describe(&c).unwrap();
            assert_eq!(d["bytes"], json!(real), "the count it goes by is the real one");
            assert!(real <= MB, "{real}");
        }
        let p = read(&c, &ALL, &Want { after: Some(5), limit: 5000, ..Want::default() }, NOW + 200 * 60_000).unwrap();
        let first = numbers(&p)[0];
        assert!(first > 1000, "{first}");
        assert_eq!(p.missed, Some(first - 6));
        assert_eq!(p.next, 2000);
    }

    #[test]
    fn past_its_time_it_is_not_shown_even_before_it_is_deleted() {
        let mut c = stream(1, 10);
        append(&mut c, &by("a"), &some(3, "h"), NOW).unwrap();
        let later = NOW + 3_600_001;
        let p = read(&c, &ALL, &Want { after: Some(0), limit: 10, ..Want::default() }, later).unwrap();
        assert_eq!((numbers(&p), p.missed), (vec![], Some(3)));
        assert_eq!(describe(&c).unwrap()["events_kept"], json!(3), "nobody has written since");
        assert!(sweep(&mut c, later).unwrap() > 0);
        let d = describe(&c).unwrap();
        assert_eq!((&d["events_kept"], &d["bytes"], &d["events_ever"]), (&json!(0), &json!(0), &json!(3)));
        assert_eq!(append(&mut c, &by("a"), &some(1, "h"), later).unwrap().first, 4, "a number is never used again");
    }

    #[test]
    fn what_is_not_a_field_is_never_kept() {
        let mut c = stream(1, 10);
        let e = json!({ "host": "h", "password": "hunter2", "bytes": "12", "ok": null }).as_object().unwrap().clone();
        assert_eq!(append(&mut c, &by("a"), &[e], NOW).unwrap().dropped, 2);
        let body: Vec<u8> = c.query_row("SELECT body FROM batch", [], |r| r.get(0)).unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("hunter2"));
        let p = read(&c, &ALL, &Want { limit: 1, ..Want::default() }, NOW).unwrap();
        assert_eq!(p.events[0], json!({ "host": "h", "n": 1, "at": NOW }));
        let long = json!({ "host": "é".repeat(4000) }).as_object().unwrap().clone();
        append(&mut c, &by("a"), &[long], NOW).unwrap();
        let p = read(&c, &ALL, &Want { limit: 1, ..Want::default() }, NOW).unwrap();
        assert_eq!(p.events[0]["host"].as_str().unwrap().len(), MAX_TEXT);
    }

    #[test]
    fn a_flood_is_refused_and_counted_and_the_next_minute_is_open() {
        let mut c = stream(1, 1);
        let mut taken = 0;
        while append(&mut c, &by("a"), &some(500, "host"), NOW).is_ok() {
            taken += 500;
            assert!(taken < 100_000, "nothing refused it");
        }
        assert_eq!(append(&mut c, &by("a"), &some(500, "host"), NOW), Err(Fault::TooFast));
        let d = describe(&c).unwrap();
        assert_eq!((&d["events_refused"], &d["events_ever"]), (&json!(1000), &json!(taken)));
        assert!(append(&mut c, &by("a"), &some(500, "host"), NOW + 60_000).is_ok());
    }

    #[test]
    fn a_reader_limited_to_its_own_sees_no_others_and_is_not_told_of_them() {
        let mut c = stream(1, 10);
        append(&mut c, &by("mia"), &some(2, "hers"), NOW).unwrap();
        append(&mut c, &by("leo"), &some(3, "his"), NOW).unwrap();
        append(&mut c, &by("mia"), &some(1, "hers"), NOW).unwrap();
        for after in [None, Some(0), Some(2), Some(4)] {
            let p = read(&c, &by("mia"), &Want { after, limit: 100, ..Want::default() }, NOW).unwrap();
            assert!(!p.events.is_empty() && p.events.iter().all(|e| e["host"] == "hers"), "{after:?}");
            assert_eq!(p.missed, None);
        }
        assert!(read(&c, &by("zed"), &Want { after: Some(0), limit: 100, ..Want::default() }, NOW).unwrap().events.is_empty());
    }

    #[test]
    fn a_filter_finds_its_events_and_still_moves_on() {
        let mut c = stream(1, 10);
        append(&mut c, &by("a"), &some(100, "x"), NOW).unwrap();
        append(&mut c, &by("a"), &some(1, "y"), NOW).unwrap();
        let only = [("host".to_string(), json!("y"))];
        let p = read(&c, &ALL, &Want { after: Some(0), limit: 10, only: &only }, NOW).unwrap();
        assert_eq!((numbers(&p), p.next), (vec![101], 101));
        // A value is found in its own field and no other, whatever it is written with.
        for odd in ["a\nb", "q\"x", "é", "\\", ""] {
            let first = append(&mut c, &by("a"), &some(1, odd), NOW).unwrap().first;
            let only = [("host".to_string(), json!(odd))];
            assert_eq!(numbers(&read(&c, &ALL, &Want { after: Some(0), limit: 10, only: &only }, NOW).unwrap()), [first], "{odd:?}");
        }
        for (f, v, n) in [("bytes", json!(5), 1), ("ok", json!(true), 106), ("ok", json!(false), 0), ("host", json!("5"), 0), ("host", Value::Null, 0)] {
            let only = [(f.to_string(), v)];
            assert_eq!(read(&c, &ALL, &Want { after: Some(0), limit: 1000, only: &only }, NOW).unwrap().events.len(), n, "{f}");
        }
        let none = [("nope".to_string(), json!(1))];
        assert!(matches!(read(&c, &ALL, &Want { after: None, limit: 1, only: &none }, NOW), Err(Fault::Bad(_))));
    }

    #[test]
    fn a_filter_that_finds_nothing_stops_and_can_go_on() {
        let mut c = stream(1, 1000);
        for i in 0..25 {
            append(&mut c, &by("a"), &some(5_000, "x"), NOW + i).unwrap();
        }
        append(&mut c, &by("a"), &some(1, "y"), NOW + 30).unwrap();
        let only = [("host".to_string(), json!("y"))];
        let ask = |after| read(&c, &ALL, &Want { after: Some(after), limit: 10, only: &only }, NOW + 30).unwrap();
        let p = ask(0);
        assert_eq!((p.events.len(), p.next, p.more), (0, 100_000, true));
        let p = ask(p.next);
        assert_eq!((numbers(&p), p.more), (vec![125_001], false));
        let none = [("host".to_string(), json!("z"))];
        assert!(read(&c, &ALL, &Want { after: None, limit: 10, only: &none }, NOW + 30).unwrap().more, "it says that it did not look at all of it");
    }

    #[test]
    fn a_stream_without_limits_cannot_be_made() {
        for (f, h, m) in [(fields(), 0, 1), (fields(), 1, 0), (fields(), 24 * 91, 1), (fields(), 1, 2000), (vec![], 1, 1), ([fields(), fields()].concat(), 1, 1), (vec![("a b".into(), "text".into())], 1, 1), (vec![("a".into(), "blob".into())], 1, 1)] {
            let c = Connection::open_in_memory().unwrap();
            assert!(matches!(create(&c, &Shape { fields: &f, keep_hours: h, max_mb: m }), Err(Fault::Bad(_))), "{f:?} {h} {m}");
        }
    }
}
