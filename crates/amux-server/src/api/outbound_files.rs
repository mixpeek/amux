//! The files that go out with a held outbound message (api/outbound.rs).
//!
//! WHY (owner, 2026-12-21, on a held Slack reply: "I dont see any
//! attachments - figure it out and fix"). `POST /api/outbound` had no field for files and
//! dropped the key it was sent, so a worker could only write the paths into
//! its notes, and the owner was asked to approve a message whose files they
//! could not see.
//!
//! THE APPROVAL COVERS THE EXACT BYTES. Filing records each file's name, size
//! and sha256. Approving reads them again, and so does the browser gate
//! before the worker types or attaches anything. A file that changed or went
//! missing refuses the approve, or closes an open approval and puts the
//! message back to held, until the worker that filed it attaches the file
//! again (`POST /api/outbound/<id>/edit {"attachments": [...]}`).
//!
//! `done` records which of them went ([`sent_record`]).
//!
//! Verdicts: outbound_files_changed, outbound_file_served, outbound_sent_files_differ.

use super::AppState;
use axum::extract::{Path as AxPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::path::Path;

const MAX_FILES: usize = 10;
/// All files of one message. Bounded because every check reads all of them.
const MAX_TOTAL: u64 = 50 * 1024 * 1024;

fn sha_of(bytes: &[u8]) -> String {
    hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes))
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// The record kept for each file a worker names: a path, or `{"path": ...}`.
/// Refused now, while the worker can fix it, if any cannot be read.
pub fn read_list(list: &Value) -> Result<Vec<Value>, String> {
    let list = match list {
        Value::Null => return Ok(vec![]),
        Value::Array(a) => a,
        _ => return Err("attachments must be a list of file paths".into()),
    };
    if list.len() > MAX_FILES {
        return Err(format!("{} files is over the limit of {MAX_FILES} for one message", list.len()));
    }
    let (mut out, mut total) = (Vec::<Value>::new(), 0u64);
    for (i, a) in list.iter().enumerate() {
        let raw = a.as_str().or_else(|| a.get("path").and_then(Value::as_str)).map(str::trim).unwrap_or("");
        if raw.is_empty() {
            return Err(format!("attachment {i} needs a file path"));
        }
        if !raw.starts_with('/') {
            return Err(format!("attachment {i} must be an absolute path: {raw}"));
        }
        // Both spellings are checked: a link must not lead to a refused path.
        let real = std::fs::canonicalize(raw).map_err(|e| format!("attachment {i} cannot be read: {raw}: {e}"))?;
        if !super::fs::is_path_allowed(Path::new(raw)) || !super::fs::is_path_allowed(&real) {
            return Err(format!("attachment {i} is a protected path: {raw}"));
        }
        let meta = std::fs::metadata(&real).map_err(|e| format!("attachment {i} cannot be read: {raw}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("attachment {i} is not a file: {raw}"));
        }
        total += meta.len();
        if total > MAX_TOTAL {
            return Err(format!("the files are over {} MB together", MAX_TOTAL / 1024 / 1024));
        }
        let real = real.to_string_lossy().into_owned();
        if out.iter().any(|o| s(o, "path") == real) {
            return Err(format!("attachment {i} is listed twice: {raw}"));
        }
        let bytes = std::fs::read(&real).map_err(|e| format!("attachment {i} cannot be read: {raw}: {e}"))?;
        let name = Path::new(raw).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "attachment".into());
        out.push(json!({"index": i, "filename": name, "path": real, "size": bytes.len(), "sha256": sha_of(&bytes)}));
    }
    Ok(out)
}

/// The files recorded on a request's context.
pub fn of(ctx: &Value) -> Vec<Value> {
    ctx.get("attachments").and_then(Value::as_array).cloned().unwrap_or_default()
}

pub fn shas(files: &[Value]) -> Vec<String> {
    files.iter().map(|f| s(f, "sha256").to_string()).collect()
}

/// Whether the file on disk is still the one recorded: `Some(why)` if not.
/// Size is compared first, so a changed file is rarely read whole.
fn drift(f: &Value) -> Option<&'static str> {
    let path = s(f, "path");
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() && Some(m.len()) == f["size"].as_u64() => {}
        Ok(_) => return Some("changed"),
        Err(_) => return Some("missing"),
    }
    match std::fs::read(path) {
        Ok(b) if sha_of(&b) == s(f, "sha256") => None,
        Ok(_) => Some("changed"),
        Err(_) => Some("missing"),
    }
}

/// The recorded files that are not the same bytes now, each with `why`.
pub fn changed(files: &[Value]) -> Vec<Value> {
    files
        .iter()
        .filter_map(|f| drift(f).map(|why| json!({"filename": f["filename"], "path": f["path"], "why": why})))
        .collect()
}

pub fn changed_text(ch: &[Value]) -> String {
    ch.iter()
        .map(|c| format!("{} {}", s(c, "filename"), if s(c, "why") == "missing" { "is gone" } else { "changed" }))
        .collect::<Vec<_>>()
        .join(", ")
}

/// How the filing worker attaches the files again.
pub fn how_to_refile(id: &str) -> String {
    format!("POST /api/outbound/{id}/edit {{\"attachments\": [\"<absolute path>\", ...]}} with your X-Amux-Session, naming every file that should go with it; the owner then decides again")
}

/// What the approval tells the worker to attach. Empty with no files.
pub fn attach_text(files: &[Value]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let rows = files
        .iter()
        .map(|f| format!("- {}: {} (sha256 {})", s(f, "filename"), s(f, "path"), s(f, "sha256")))
        .collect::<Vec<_>>()
        .join("\n");
    format!("\nAttach exactly {}:\n{rows}", if files.len() == 1 { "this file".into() } else { format!("these {} files", files.len()) })
}

/// What `done` keeps about the files: which approved ones the worker says it
/// attached, which it left out, and any it names that were never approved.
/// `None` when the message had no files and none are named.
pub fn sent_record(files: &[Value], named: Option<&Value>, failed: bool) -> Option<Value> {
    let named: Option<Vec<String>> = named.and_then(Value::as_array).map(|a| {
        a.iter().filter_map(|v| v.as_str().or_else(|| v.get("path").and_then(Value::as_str))).map(|p| p.trim().to_string()).collect()
    });
    if failed || (files.is_empty() && named.as_ref().is_none_or(Vec::is_empty)) {
        return None;
    }
    let brief = |f: &Value| json!({"filename": f["filename"], "sha256": f["sha256"]});
    let Some(named) = named else {
        return Some(json!({"reported": false, "approved": files.iter().map(brief).collect::<Vec<_>>()}));
    };
    let is = |f: &Value, n: &String| s(f, "path") == n || s(f, "filename") == n;
    let (sent, missing): (Vec<&Value>, Vec<&Value>) = files.iter().partition(|f| named.iter().any(|n| is(f, n)));
    Some(json!({
        "reported": true,
        "sent": sent.into_iter().map(brief).collect::<Vec<_>>(),
        "missing": missing.into_iter().map(brief).collect::<Vec<_>>(),
        "not_approved": named.iter().filter(|n| !files.iter().any(|f| is(f, n))).take(MAX_FILES).collect::<Vec<_>>(),
    }))
}

/// Files as the owner's list shows them. Only the size is compared here, since
/// the feed is read often; approving and opening read the bytes.
pub fn for_feed(files: &[Value]) -> Vec<Value> {
    files
        .iter()
        .map(|f| {
            let ok = std::fs::metadata(s(f, "path")).is_ok_and(|m| m.is_file() && Some(m.len()) == f["size"].as_u64());
            json!({"index": f["index"], "filename": f["filename"], "path": f["path"], "size": f["size"], "sha256": f["sha256"], "ok": ok})
        })
        .collect()
}

fn refuse(code: StatusCode, err: &str, msg: String) -> Response {
    (code, Json(json!({"ok": false, "code": err, "error": msg}))).into_response()
}

/// GET /api/outbound/{id}/attachments/{index}: one held file, for the person
/// deciding. Serves only the bytes that were filed, so what opens is what the
/// approval covers. Sandboxed and not sniffed, as a held email's file is
/// (api/email.rs approval_attachment). A worker is refused: it has the file,
/// and the server must not read one for it.
pub async fn open(State(state): State<AppState>, headers: HeaderMap, AxPath((id, index)): AxPath<(String, usize)>) -> Response {
    if let Some(w) = super::capabilities::acting_worker(&crate::config::amux_home(), &headers) {
        return refuse(StatusCode::FORBIDDEN, "worker_cannot_open", format!("{w} is a worker; a held file is opened by the person deciding {id}"));
    }
    let row = super::outbound::parse_id(&id)
        .and_then(|n| state.store.read().ok().and_then(|c| super::outbound::get_in(&c, n).ok().flatten()));
    let Some(row) = row else { return refuse(StatusCode::NOT_FOUND, "not_found", format!("no {id}")) };
    let Some(f) = of(&row["context"]).get(index).cloned() else {
        return refuse(StatusCode::NOT_FOUND, "no_such_file", format!("{id} has no file {index}"));
    };
    let name = s(&f, "filename").to_string();
    let (path, want) = (s(&f, "path").to_string(), s(&f, "sha256").to_string());
    let read = tokio::task::spawn_blocking(move || std::fs::read(path).ok().filter(|b| sha_of(b) == want)).await.ok().flatten();
    let Some(bytes) = read else {
        tracing::warn!(id = %id, index, measured = true, n_considered = 1, verdict = "outbound_files_changed", at = "open",
            "outbound: a held file is not the one that was filed, so it was not shown");
        return refuse(StatusCode::CONFLICT, "files_changed", format!("{name} changed or is gone since it was filed; its worker has to attach it again"));
    };
    tracing::info!(id = %id, index, bytes = bytes.len(), measured = true, n_considered = 1, verdict = "outbound_file_served",
        "outbound: a held file was opened for review");
    let plain: String = name.chars().map(|c| if c.is_ascii() && !c.is_ascii_control() && c != '"' && c != '\\' { c } else { '_' }).collect();
    (
        [
            (header::CONTENT_TYPE, super::email::guess_content_type(&name).to_string()),
            (header::CONTENT_DISPOSITION, format!("inline; filename=\"{plain}\"")),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (header::CONTENT_SECURITY_POLICY, "sandbox".to_string()),
            (header::CACHE_CONTROL, "private, no-store".to_string()),
        ],
        bytes,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_cannot_go_out_is_refused_when_it_is_filed() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("order.docx");
        std::fs::write(&f, b"v1").unwrap();
        let p = f.to_str().unwrap();
        let ok = read_list(&json!([p])).unwrap();
        assert_eq!((ok[0]["filename"].as_str(), ok[0]["size"].as_u64(), ok[0]["sha256"].as_str()), (Some("order.docx"), Some(2), Some(sha_of(b"v1").as_str())));
        assert_eq!(read_list(&json!([{"path": p}])).unwrap(), ok, "both spellings");
        for (bad, why) in [
            (json!([d.path().join("nope.pdf").to_str().unwrap()]), "cannot be read"),
            (json!(["order.docx"]), "absolute"),
            (json!([d.path().to_str().unwrap()]), "not a file"),
            (json!([p, p]), "twice"),
            (json!("order.docx"), "a list"),
            (json!([{"name": "x"}]), "needs a file path"),
            (json!(["/etc/sudoers"]), ""),
        ] {
            let e = read_list(&bad).expect_err(&bad.to_string());
            assert!(e.contains(why), "{bad}: {e}");
        }
    }

    #[test]
    fn a_changed_file_is_caught_even_at_the_same_size() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.txt");
        std::fs::write(&f, b"one").unwrap();
        let files = read_list(&json!([f.to_str().unwrap()])).unwrap();
        assert!(changed(&files).is_empty());
        std::fs::write(&f, b"two").unwrap();
        assert_eq!(changed(&files)[0]["why"], "changed");
        std::fs::remove_file(&f).unwrap();
        assert_eq!(changed(&files)[0]["why"], "missing");
    }

    #[test]
    fn the_sent_record_says_which_files_went() {
        let files = vec![json!({"filename": "a.pdf", "path": "/x/a.pdf", "sha256": "1"}), json!({"filename": "b.pdf", "path": "/x/b.pdf", "sha256": "2"})];
        let r = sent_record(&files, Some(&json!(["a.pdf", "/x/c.pdf"])), false).unwrap();
        assert_eq!((r["sent"][0]["filename"].as_str(), r["missing"][0]["filename"].as_str(), r["not_approved"][0].as_str()),
            (Some("a.pdf"), Some("b.pdf"), Some("/x/c.pdf")));
        assert_eq!(sent_record(&files, None, false).unwrap()["reported"], false);
        assert!(sent_record(&[], None, false).is_none() && sent_record(&files, None, true).is_none());
    }
}
