//! Files an app keeps, and keys good for one record.
//!
//! - A route with `handler: "upload"` takes the raw bytes of one photo or PDF,
//!   stores them in the app's `files/` folder and records them in `_files`. Its
//!   `sql_template`, when it has one, runs with `:file_id`, `:file_type` and
//!   `:file_bytes` bound, so the file and the row naming it arrive together.
//! - A route with `handler: "file"` and an `:id` in its path gives one back.
//! - A key can carry `params` (`{"violation": "V-1"}`): the values its holder is
//!   held to. A link with such a key opens one record with no sign-in.
//!
//! The type comes from the bytes and never from the caller, and only pictures
//! and PDFs are kept: an uploaded HTML or SVG would run as the app.
//!
//! Log signal: `page_file_stored`, `page_file_refused`, `page_key_wrong_record`.

use rusqlite::OptionalExtension;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS _files (
    id TEXT PRIMARY KEY,
    type TEXT NOT NULL,
    ext TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    pinned TEXT NOT NULL DEFAULT '{}',
    by TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
";

/// The largest file a route may ask to accept.
pub(super) const MAX_FILE: usize = 40 * 1024 * 1024;

pub(super) type Pins = Map<String, Value>;

/// What the bytes are: (content type, extension).
fn sniff(b: &[u8]) -> Option<(&'static str, &'static str)> {
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(("image/jpeg", "jpg"));
    }
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(("image/png", "png"));
    }
    if b.starts_with(b"%PDF-") {
        return Some(("application/pdf", "pdf"));
    }
    if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return Some(("image/webp", "webp"));
    }
    if b.len() >= 12 && &b[4..8] == b"ftyp" && [&b"heic"[..], b"heix", b"mif1", b"msf1", b"heim", b"heis"].contains(&&b[8..12]) {
        return Some(("image/heic", "heic"));
    }
    None
}

fn path_of(dir: &Path, id: &str, ext: &str) -> PathBuf {
    dir.join("files").join(format!("{id}.{ext}"))
}

pub(super) struct Stored {
    pub id: String,
    pub kind: &'static str,
    pub bytes: usize,
    path: PathBuf,
}

/// Keep one file. `Ok(None)`: not a type an app may keep.
pub(super) fn store(conn: &rusqlite::Connection, dir: &Path, body: &[u8], pins: &Pins, by: &str) -> anyhow::Result<Option<Stored>> {
    use sha2::{Digest, Sha256};
    let Some((kind, ext)) = sniff(body) else {
        tracing::info!(target: "amux::page_api", bytes = body.len(), measured = true, n_considered = 1,
            verdict = "page_file_refused", "an upload was not a photo or a PDF");
        return Ok(None);
    };
    conn.execute_batch(SCHEMA)?;
    let id = ulid::Ulid::new().to_string().to_lowercase();
    let path = path_of(dir, &id, ext);
    std::fs::create_dir_all(dir.join("files"))?;
    let part = path.with_extension("part");
    std::fs::write(&part, body)?;
    std::fs::rename(&part, &path)?;
    let stored = Stored { id, kind, bytes: body.len(), path };
    let row = conn.execute(
        "INSERT INTO _files (id, type, ext, bytes, sha256, pinned, by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![stored.id, kind, ext, body.len() as i64, hex::encode(Sha256::digest(body)), json!(pins).to_string(), by],
    );
    if let Err(e) = row {
        discard(conn, &stored);
        return Err(e.into());
    }
    tracing::info!(target: "amux::page_api", file = %stored.id, kind, bytes = body.len(), measured = true, n_considered = 1,
        verdict = "page_file_stored", "an app kept an uploaded file");
    Ok(Some(stored))
}

/// Take a stored file back, when the row that was to name it was refused.
pub(super) fn discard(conn: &rusqlite::Connection, f: &Stored) {
    if let Err(e) = conn.execute("DELETE FROM _files WHERE id = ?1", [&f.id]) {
        tracing::warn!(target: "amux::page_api", file = %f.id, error = %e, "a refused upload's row stayed");
    }
    if let Err(e) = std::fs::remove_file(&f.path) {
        tracing::warn!(target: "amux::page_api", file = %f.id, error = %e, "a refused upload's bytes stayed");
    }
}

/// One file's type and bytes, if this caller may have it: a key held to a
/// record sees only the files that were uploaded with the same values.
pub(super) fn load(conn: &rusqlite::Connection, dir: &Path, id: &str, pins: &Pins) -> anyhow::Result<Option<(String, Vec<u8>)>> {
    conn.execute_batch(SCHEMA)?;
    let row: Option<(String, String, String)> = conn
        .query_row("SELECT type, ext, pinned FROM _files WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some((kind, ext, pinned)) = row else { return Ok(None) };
    let has: Pins = serde_json::from_str(&pinned).unwrap_or_default();
    if pins.iter().any(|(k, v)| has.get(k).map(text) != Some(text(v))) {
        return Ok(None);
    }
    // The id was found in the table, so it is one of ours and not a path.
    Ok(Some((kind, std::fs::read(path_of(dir, id, &ext))?)))
}

/// A value as a URL would carry it, so `7` and `"7"` are the same record.
pub(super) fn text(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), String::from)
}

/// `params` of a new key: a few named plain values.
pub(super) fn pins_asked(body: &Value) -> Result<Pins, String> {
    let Some(v) = body.get("params").filter(|v| !v.is_null()) else { return Ok(Pins::new()) };
    let m = v.as_object().ok_or("params is an object, such as {\"violation\": \"V-1\"}")?;
    if m.is_empty() || m.len() > 8 {
        return Err("params holds one to eight values".into());
    }
    for (k, v) in m {
        if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!("{k:?} is not a parameter name"));
        }
        if super::page_api::IDENTITY_PARAMS.contains(&k.as_str()) {
            return Err(format!("{k} comes only from the signed-in user"));
        }
        if !(v.is_string() || v.is_number()) {
            return Err(format!("{k}: give text or a number"));
        }
    }
    Ok(m.clone())
}

/// Whether `sql` binds `:name`.
fn binds(sql: &str, name: &str) -> bool {
    let want = format!(":{name}");
    sql.match_indices(&want).any(|(i, _)| !sql[i + want.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
}

/// Why this route would not hold a key to `pins`. A pin its SQL never reads
/// limits nothing, so such a key is refused and never quietly too strong.
pub(super) fn cannot_hold(handler: &str, sql: Option<&str>, pins: &Pins) -> Option<String> {
    match handler {
        _ if pins.is_empty() => None,
        "file" => None,
        "sql" | "upload" => pins.keys().find(|k| !binds(sql.unwrap_or(""), k)).map(|k| format!("its SQL never uses :{k}, so the key would not be limited by it")),
        other => Some(format!("a {other} route cannot be held to one record")),
    }
}

/// The first pin the request contradicts, by path, query or body.
pub(super) fn contradicted<'a>(pins: &'a Pins, given: &[(String, String)]) -> Option<&'a str> {
    pins.iter().find(|(k, v)| given.iter().any(|(g, x)| g == *k && *x != text(v))).map(|(k, _)| k.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pins(v: Value) -> Pins {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn only_photos_and_pdfs_are_kept_whatever_they_are_called() {
        assert_eq!(sniff(b"\xFF\xD8\xFF\xE0JFIF").unwrap().0, "image/jpeg");
        assert_eq!(sniff(b"\0\0\0\x18ftypheic\0\0").unwrap().0, "image/heic");
        for bad in [&b"<html><script>"[..], b"<svg onload=x>", b"", b"RIFF", b"\0\0\0\x18ftypqt  "] {
            assert!(sniff(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn a_pin_the_sql_never_reads_is_refused() {
        let p = pins(json!({"v": "V-1"}));
        assert!(cannot_hold("sql", Some("SELECT * FROM t WHERE v = :v"), &p).is_none());
        assert!(cannot_hold("sql", Some("SELECT * FROM t WHERE v = :vv"), &p).is_some());
        assert!(cannot_hold("worker", None, &p).is_some());
        assert!(cannot_hold("worker", None, &Pins::new()).is_none());
    }

    #[test]
    fn seven_as_text_and_as_a_number_are_one_record() {
        let p = pins(json!({"v": 7}));
        assert_eq!(contradicted(&p, &[("v".into(), "7".into())]), None);
        assert_eq!(contradicted(&p, &[("v".into(), "7".into()), ("v".into(), "8".into())]), Some("v"));
    }
}
