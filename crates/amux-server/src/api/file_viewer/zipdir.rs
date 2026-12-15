//! `GET /api/file/zip?path=<dir>`: a folder downloaded as one zip.
//!
//! The Files tab's row menu offers "Download as zip" on a folder (owner,
//! 2026-12-14). The zip is STREAMED: a blocking thread walks the folder and
//! writes a zip into a channel the response body reads, so nothing is
//! buffered whole on the server or staged on disk, and closing the tab stops
//! the walk (the next write fails and the thread returns).
//!
//! `?check=1` answers JSON instead of bytes, `{ok, name, files, dirs, bytes,
//! skipped, truncated}`, from the same walk without reading contents, so the
//! client can refuse a bad path with a message rather than save an error body
//! as `x.zip`, and can say how big the download is before it starts.
//!
//! What goes in: every regular file and folder under the root. What does
//! not, each counted: symlinks (never followed, so a link cannot pull a file
//! from outside the folder in), paths `is_path_allowed` refuses (a zip of
//! `$HOME` must not carry `~/.ssh`), and files that fail to open. When any
//! were left out, the zip ends with `_amux_zip_skipped.txt` naming each one
//! and why, so a short archive says so inside itself (ethos rule 4), and the
//! server logs one line with the counts (`verdict = "file_zip_done"`).

use super::{j, parse_qs, qpath};
use crate::api::fs::is_path_allowed;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use serde_json::json;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;
use zip::CompressionMethod;

/// How many entries `?check=1` counts before it stops and says `truncated`.
const CHECK_ENTRY_CAP: usize = 200_000;
/// Bytes buffered before a chunk is handed to the response.
const CHUNK: usize = 256 * 1024;
const SKIPPED_NAME: &str = "_amux_zip_skipped.txt";

/// (name inside the zip, why it was left out)
type Skipped = Vec<(String, &'static str)>;

/// Extensions already compressed: stored as-is, since deflating them costs
/// CPU and saves nothing.
const STORED_EXTS: &[&str] = &[
    "zip", "gz", "tgz", "bz2", "xz", "zst", "7z", "rar", "jar", "apk", "ipa", "whl", "jpg", "jpeg",
    "png", "gif", "webp", "heic", "avif", "mp4", "mov", "m4v", "mkv", "webm", "mp3", "m4a", "aac",
    "ogg", "opus", "flac", "pdf", "docx", "xlsx", "pptx", "woff", "woff2",
];

#[derive(Default)]
struct Walk {
    /// (absolute path, name inside the zip, is_dir)
    entries: Vec<(PathBuf, String, bool)>,
    files: u64,
    dirs: u64,
    bytes: u64,
    skipped: Skipped,
    truncated: bool,
}

/// Depth-first, sorted by name so two downloads of one folder list alike.
/// `cap` stops the walk (check mode); the zip walk passes `usize::MAX`.
fn walk(root: &Path, top: &str, cap: usize) -> Walk {
    let mut w = Walk::default();
    let mut stack = vec![(root.to_path_buf(), top.to_string())];
    while let Some((dir, prefix)) = stack.pop() {
        let mut kids: Vec<_> = match std::fs::read_dir(&dir) {
            Ok(rd) => rd.filter_map(|e| e.ok()).collect(),
            Err(_) => {
                w.skipped.push((prefix.clone(), "folder could not be read"));
                continue;
            }
        };
        kids.sort_by_key(|e| e.file_name());
        let mut subdirs = Vec::new();
        for e in kids {
            if w.entries.len() >= cap {
                w.truncated = true;
                return w;
            }
            let path = e.path();
            let name = format!("{prefix}/{}", e.file_name().to_string_lossy());
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                w.skipped.push((name, "could not be read"));
                continue;
            };
            if meta.file_type().is_symlink() {
                w.skipped.push((name, "symlink (not followed)"));
                continue;
            }
            if !is_path_allowed(&path) {
                w.skipped.push((name, "on the sensitive-path list"));
                continue;
            }
            if meta.is_dir() {
                w.dirs += 1;
                w.entries.push((path.clone(), name.clone(), true));
                subdirs.push((path, name));
            } else if meta.is_file() {
                w.files += 1;
                w.bytes += meta.len();
                w.entries.push((path, name, false));
            } else {
                w.skipped.push((name, "not a regular file"));
            }
        }
        // Reverse so the stack pops them in name order.
        stack.extend(subdirs.into_iter().rev());
    }
    w
}

/// The zip's own name and its top folder: the folder's name, or `files` for `/`.
fn top_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "files".into())
}

/// A writer that hands full chunks to the response body. A send fails when
/// the client went away, which surfaces as a write error and ends the walk.
struct ChanWriter {
    tx: tokio::sync::mpsc::Sender<Result<Bytes, io::Error>>,
    buf: Vec<u8>,
    sent: u64,
}

impl ChanWriter {
    fn ship(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = Bytes::from(std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK)));
        self.sent += chunk.len() as u64;
        self.tx
            .blocking_send(Ok(chunk))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "client went away"))
    }
}

impl Write for ChanWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= CHUNK {
            self.ship()?;
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.ship()
    }
}

fn zip_time(meta: &std::fs::Metadata) -> Option<zip::DateTime> {
    use chrono::{Datelike, Timelike};
    let t: chrono::DateTime<chrono::Local> = meta.modified().ok()?.into();
    zip::DateTime::from_date_and_time(
        u16::try_from(t.year()).ok()?,
        t.month() as u8,
        t.day() as u8,
        t.hour() as u8,
        t.minute() as u8,
        t.second() as u8,
    )
    .ok()
}

fn options_for(path: &Path, meta: &std::fs::Metadata) -> SimpleFileOptions {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let method = if STORED_EXTS.contains(&ext.as_str()) {
        CompressionMethod::Stored
    } else {
        CompressionMethod::Deflated
    };
    let mut o = SimpleFileOptions::default()
        .compression_method(method)
        .large_file(meta.len() >= u32::MAX as u64);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        o = o.unix_permissions(meta.permissions().mode() & 0o7777);
    }
    if let Some(t) = zip_time(meta) {
        o = o.last_modified_time(t);
    }
    o
}

/// Write the whole zip. Returns (files written, bytes sent, skipped list).
fn write_zip(root: &Path, top: &str, out: ChanWriter) -> io::Result<(u64, u64, Skipped)> {
    let mut w = walk(root, top, usize::MAX);
    let mut z = zip::ZipWriter::new_stream(out);
    let dir_opts = SimpleFileOptions::default();
    z.add_directory(format!("{top}/"), dir_opts).map_err(io::Error::other)?;
    let mut written = 0u64;
    for (path, name, is_dir) in &w.entries {
        if *is_dir {
            z.add_directory(format!("{name}/"), dir_opts).map_err(io::Error::other)?;
            continue;
        }
        // Open before starting the entry, so an unreadable file is skipped
        // rather than left as a truncated entry.
        let (mut f, meta) = match std::fs::File::open(path).and_then(|f| f.metadata().map(|m| (f, m))) {
            Ok(x) => x,
            Err(_) => {
                w.skipped.push((name.clone(), "could not be opened"));
                continue;
            }
        };
        z.start_file(name.as_str(), options_for(path, &meta)).map_err(io::Error::other)?;
        io::copy(&mut f, &mut z)?;
        written += 1;
    }
    if !w.skipped.is_empty() {
        let mut note = format!(
            "amux left {} item(s) out of this zip of {top}:\n\n",
            w.skipped.len()
        );
        for (n, why) in &w.skipped {
            note.push_str(&format!("{n}\t{why}\n"));
        }
        z.start_file(format!("{top}/{SKIPPED_NAME}"), SimpleFileOptions::default())
            .map_err(io::Error::other)?;
        z.write_all(note.as_bytes())?;
    }
    let mut out = z.finish().map_err(io::Error::other)?.into_inner();
    out.flush()?;
    Ok((written, out.sent, w.skipped))
}

/// RFC 6266 disposition: an ASCII fallback plus the exact UTF-8 name.
fn disposition(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' { c } else { '_' })
        .collect();
    let enc: String = name
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{enc}")
}

pub(crate) async fn zip(req: Request) -> Response {
    if req.method() != Method::GET {
        return super::not_found().await;
    }
    let qs = parse_qs(req.uri().query().unwrap_or(""));
    let p = match qpath(&qs) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    if !is_path_allowed(&p) {
        return j(403, json!({"error": "access denied"}));
    }
    match std::fs::metadata(&p) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return j(400, json!({"error": "not a folder"})),
        Err(_) => return j(404, json!({"error": "folder not found"})),
    }
    let top = top_name(&p);
    let check = matches!(
        qs.iter().find(|(k, _)| k == "check").map(|(_, v)| v.as_str()),
        Some("1" | "true" | "yes")
    );
    if check {
        let (root, t) = (p.clone(), top.clone());
        let w = match tokio::task::spawn_blocking(move || walk(&root, &t, CHECK_ENTRY_CAP)).await {
            Ok(w) => w,
            Err(_) => return j(500, json!({"error": "walk failed"})),
        };
        return j(
            200,
            json!({
                "ok": true, "name": format!("{top}.zip"), "files": w.files, "dirs": w.dirs,
                "bytes": w.bytes, "skipped": w.skipped.len(), "truncated": w.truncated,
                "measured": true,
            }),
        );
    }

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(4);
    let (root, t) = (p.clone(), top.clone());
    let started = std::time::Instant::now();
    tokio::task::spawn_blocking(move || {
        let err_tx = tx.clone();
        let out = ChanWriter { tx, buf: Vec::with_capacity(CHUNK), sent: 0 };
        match write_zip(&root, &t, out) {
            Ok((files, bytes, skipped)) => {
                tracing::info!(path = %root.display(), files, bytes, skipped = skipped.len(),
                    ms = started.elapsed().as_millis() as u64, measured = true, verdict = "file_zip_done",
                    "a folder was downloaded as a zip");
            }
            Err(e) => {
                let gone = e.kind() == io::ErrorKind::BrokenPipe;
                tracing::warn!(path = %root.display(), error = %e, measured = true,
                    verdict = if gone { "file_zip_client_gone" } else { "file_zip_failed" },
                    "a folder zip stopped before its end");
                // Fail the body, so the browser marks the download failed
                // instead of saving a truncated zip as if it were whole.
                if err_tx.blocking_send(Err(e)).is_err() {
                    tracing::debug!(measured = true, n_considered = 1, verdict = "file_zip_error_undelivered",
                        "the client was gone before the zip's failure could reach it");
                }
            }
        }
    });
    let stream = futures::stream::poll_fn(move |cx| rx.poll_recv(cx));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/zip")
        .header("content-disposition", disposition(&format!("{top}.zip")))
        .header("cache-control", "no-store")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| j(500, json!({"error": "response build failed"})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn collect(root: &Path) -> Vec<u8> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
        let top = top_name(root);
        let r = root.to_path_buf();
        let h = std::thread::spawn(move || write_zip(&r, &top, ChanWriter { tx, buf: Vec::new(), sent: 0 }));
        let mut out = Vec::new();
        while let Some(c) = rx.blocking_recv() {
            out.extend_from_slice(&c.expect("chunk"));
        }
        h.join().unwrap().expect("zip written");
        out
    }

    #[test]
    fn a_folder_round_trips_with_nested_and_empty_dirs() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("proj");
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::write(root.join("a.txt"), "hello").unwrap();
        std::fs::write(root.join("src/deep/b.md"), "x".repeat(10_000)).unwrap();
        std::fs::write(root.join("pic.png"), [1u8, 2, 3]).unwrap();
        let bytes = collect(&root);
        let mut ar = zip::ZipArchive::new(io::Cursor::new(bytes)).unwrap();
        let mut names: Vec<String> = (0..ar.len()).map(|i| ar.by_index(i).unwrap().name().unwrap().to_string()).collect();
        names.sort();
        assert_eq!(
            names,
            ["proj/", "proj/a.txt", "proj/empty/", "proj/pic.png", "proj/src/", "proj/src/deep/", "proj/src/deep/b.md"]
        );
        let mut s = String::new();
        ar.by_name("proj/src/deep/b.md").unwrap().read_to_string(&mut s).unwrap();
        assert_eq!(s.len(), 10_000);
        assert_eq!(ar.by_name("proj/pic.png").unwrap().compression(), CompressionMethod::Stored);
        assert!(ar.by_name(&format!("proj/{SKIPPED_NAME}")).is_err(), "nothing skipped, no note");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_not_followed_and_the_zip_says_so() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("box");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(d.path().join("outside.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(d.path().join("outside.txt"), root.join("link.txt")).unwrap();
        std::fs::write(root.join("in.txt"), "ok").unwrap();
        let mut ar = zip::ZipArchive::new(io::Cursor::new(collect(&root))).unwrap();
        assert!(ar.by_name("box/link.txt").is_err(), "symlink target must not be zipped");
        let mut note = String::new();
        ar.by_name(&format!("box/{SKIPPED_NAME}")).unwrap().read_to_string(&mut note).unwrap();
        assert!(note.contains("box/link.txt\tsymlink (not followed)"), "{note}");
        assert!(ar.by_name("box/in.txt").is_ok());
    }

    #[test]
    fn check_walk_counts_and_caps() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..5 {
            std::fs::write(d.path().join(format!("f{i}")), "abc").unwrap();
        }
        let w = walk(d.path(), "t", usize::MAX);
        assert_eq!((w.files, w.bytes, w.truncated), (5, 15, false));
        let w = walk(d.path(), "t", 3);
        assert!(w.truncated);
    }

    #[test]
    fn disposition_keeps_utf8_and_escapes_quotes() {
        let d = disposition("my \"proj\" é.zip");
        assert!(d.starts_with("attachment; filename=\"my _proj_ _.zip\""), "{d}");
        assert!(d.contains("filename*=UTF-8''my%20%22proj%22%20%C3%A9.zip"), "{d}");
    }
}
