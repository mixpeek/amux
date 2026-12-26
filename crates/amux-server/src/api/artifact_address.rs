//! One way to name anything a person made, wherever it is kept
//! (docs/design/artifact-embeds.md):
//!
//! - a file: `file:/abs/path` (or the bare path, or `~/path`);
//! - a record of a built-in app: `signatures:<id>`, `scheduling:<id>`,
//!   `analytics:<id>`.
//!
//! [`describe`] answers what it is and where its bytes are. The kinds are the table
//! in the dashboard's `artifact.js`, read here from the same text, so the server
//! and every screen agree. Nothing is stored: a file stays a file, and a record
//! stays in its app's tables.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use super::AppState;

pub(crate) type No = (StatusCode, String);

/// The most an app's page is handed at once: the bytes pass through the browser's memory.
const PAGE_MAX: u64 = 40 * 1024 * 1024;

struct Kinds {
    /// Extension to (kind, listed in the Artifacts tab).
    by_ext: HashMap<String, (String, bool)>,
    view: HashMap<String, String>,
}

fn parse(script: &str) -> Option<Kinds> {
    let text = script.split_once("/*kinds*/")?.1.split_once("/*end*/")?.0;
    let table: serde_json::Map<String, Value> = serde_json::from_str(text).ok()?;
    let (mut by_ext, mut view) = (HashMap::new(), HashMap::new());
    for (kind, k) in &table {
        view.insert(kind.clone(), k["view"].as_str().unwrap_or("none").to_string());
        for (key, listed) in [("ext", true), ("quiet", false)] {
            for e in k[key].as_array().into_iter().flatten().filter_map(Value::as_str) {
                by_ext.insert(e.to_string(), (kind.clone(), listed));
            }
        }
    }
    Some(Kinds { by_ext, view })
}

static KINDS: LazyLock<Kinds> = LazyLock::new(|| {
    // Read as the page is, at run time: compiled in, an edit to the dashboard would
    // rebuild the server, and a server given another dashboard folder would disagree with it.
    let script = amux_dashboard::asset("artifact.js").unwrap_or_default();
    parse(&String::from_utf8_lossy(&script)).unwrap_or_else(|| {
        tracing::error!(verdict = "artifact_kinds_unreadable", measured = true, n_considered = 1,
            "artifact.js is missing or its kinds table does not parse; no file is an artifact");
        Kinds { by_ext: HashMap::new(), view: HashMap::new() }
    })
});

/// A path's extension, lower case. A name that is only an extension (`.pdf`) has none.
fn ext_of(path: &str) -> Option<String> {
    let (stem, ext) = path.rsplit('/').next().unwrap_or(path).rsplit_once('.')?;
    (!stem.is_empty()).then(|| ext.to_ascii_lowercase())
}

/// The kind of a file the Artifacts tab lists; `None` for one it does not.
pub(crate) fn listed_kind(path: &str) -> Option<&'static str> {
    KINDS.by_ext.get(&ext_of(path)?).filter(|(_, listed)| *listed).map(|(k, _)| k.as_str())
}

fn kind_of(path: &str) -> &'static str {
    ext_of(path).and_then(|e| KINDS.by_ext.get(&e)).map_or("file", |(k, _)| k.as_str())
}

/// The address of a file.
pub(crate) fn file_address(path: &str) -> String {
    format!("file:{path}")
}

#[derive(Debug, PartialEq)]
enum Target {
    File(PathBuf),
    Record(&'static str, String),
}

fn read_address(address: &str) -> Result<Target, No> {
    let a = address.trim();
    for app in ["signatures", "scheduling", "analytics"] {
        if let Some(id) = a.strip_prefix(app).and_then(|r| r.strip_prefix(':')) {
            let ok = !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            return if ok { Ok(Target::Record(app, id.into())) } else { Err((StatusCode::BAD_REQUEST, format!("{app}: needs the id of one record"))) };
        }
    }
    let p = a.strip_prefix("file:").unwrap_or(a);
    let p = match p.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", std::env::var("HOME").unwrap_or_default()),
        None => p.to_string(),
    };
    if !p.starts_with('/') || p.contains('\0') {
        return Err((StatusCode::BAD_REQUEST, "an address is file:/a/full/path, signatures:<id>, scheduling:<id> or analytics:<id>".into()));
    }
    Ok(Target::File(PathBuf::from(p)))
}

/// The real file behind a path, if it may be shown at all.
fn open_file(p: &Path) -> Result<(PathBuf, std::fs::Metadata), No> {
    let gone = || (StatusCode::NOT_FOUND, "this file was moved or deleted".to_string());
    let real = p.canonicalize().map_err(|_| gone())?;
    let name = real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if !super::fs::is_path_allowed(&real) || super::static_files::public_links::secret_like_name(&name) {
        return Err((StatusCode::FORBIDDEN, "amux does not show this file".into()));
    }
    let md = std::fs::metadata(&real).ok().filter(|m| m.is_file()).ok_or_else(gone)?;
    Ok((real, md))
}

fn enc(s: &str) -> String {
    use std::fmt::Write;
    s.bytes().fold(String::new(), |mut out, b| {
        if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) { out.push(b as char) } else { _ = write!(out, "%{b:02X}") }
        out
    })
}

fn describe_file(p: &Path) -> Result<Value, No> {
    let (real, md) = open_file(p)?;
    let path = real.to_string_lossy().into_owned();
    let (kind, url) = (kind_of(&path), enc(&path));
    Ok(json!({
        "address": file_address(&path), "kind": kind, "name": path.rsplit('/').next(), "ext": ext_of(&path).unwrap_or_default(),
        "path": path, "size": md.len(), "href": format!("/f{url}"),
        "modified": md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs()),
    }))
}

/// What an address names, in one shape for every source: `address`, `kind`,
/// `name`, `modified`, `href` (a link to it), and where they apply `path` (a
/// file), `src` (a record's bytes), `facts` (`[label, value]` pairs), `series` (a
/// chart) and `open` (the app and the place in it).
pub(crate) async fn describe(st: &AppState, address: &str) -> Result<Value, No> {
    match read_address(address)? {
        Target::File(p) => tokio::task::spawn_blocking(move || describe_file(&p)).await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
        Target::Record("signatures", id) => super::signatures::artifact(st, id).await.map_err(|e| (e.status, e.message)),
        Target::Record("scheduling", id) => super::bookings::artifact(st, id).await.map_err(|e| (e.0, e.2)),
        Target::Record(_, id) => super::analytics::artifact(id).await.map_err(|e| (e.0, e.2)),
    }
}

/// Every record the built-in apps hold, for the Artifacts tab, and the apps that
/// could not be read.
pub(crate) async fn records(st: &AppState) -> (Vec<Value>, Vec<&'static str>) {
    let (s, b, a) = tokio::join!(super::signatures::artifacts(st), super::bookings::artifacts(st), super::analytics::artifacts());
    let (mut rows, mut unread) = (Vec::new(), Vec::new());
    for (app, r) in [("signatures", s.map_err(|e| e.message)), ("scheduling", b.map_err(|e| e.2)), ("analytics", a.map_err(|e| e.2))] {
        match r {
            Ok(list) => rows.extend(list),
            Err(e) => {
                tracing::warn!(app, error = %e, measured = false, n_considered = 0, verdict = "artifact_records_unread", "an app's records are missing from the Artifacts tab");
                unread.push(app);
            }
        }
    }
    (rows, unread)
}

#[derive(Deserialize)]
pub struct AddressQuery {
    pub address: String,
}

fn refuse((status, why): No) -> Response {
    (status, Json(json!({ "error": why }))).into_response()
}

/// GET /api/artifacts/resolve?address=
pub async fn resolve(State(st): State<AppState>, Query(q): Query<AddressQuery>) -> Response {
    describe(&st, &q.address).await.map_or_else(refuse, |d| Json(d).into_response())
}

/// An app may show what its folder's `artifacts.json` names (a list of addresses)
/// and nothing else. The app's worker writes that file.
fn allowed(dir: &Path, address: &str) -> Result<Target, No> {
    let want = read_address(address)?;
    let text = std::fs::read_to_string(dir.join("artifacts.json")).unwrap_or_else(|_| "[]".into());
    let list: Vec<String> = serde_json::from_str(&text).map_err(|e| (StatusCode::CONFLICT, format!("this app's artifacts.json is not a list of addresses: {e}")))?;
    if list.iter().any(|a| read_address(a).is_ok_and(|t| t == want)) {
        return Ok(want);
    }
    Err((StatusCode::FORBIDDEN, format!("this app may not show {address}: add that address to artifacts.json in its folder")))
}

/// What an app's page gets: the description without amux's own URLs.
pub(crate) async fn page_describe(st: &AppState, dir: &Path, address: &str) -> Response {
    if let Err(e) = allowed(dir, address) {
        tracing::info!(address, measured = true, n_considered = 1, verdict = "page_artifact_refused", "an app asked for an artifact it may not show");
        return refuse(e);
    }
    match describe(st, address).await {
        Ok(mut d) => {
            let view = d["kind"].as_str().and_then(|k| KINDS.view.get(k)).map_or("none", String::as_str);
            // A drawn picture of a file is small whatever the file is.
            let large = view != "render" && d["size"].as_u64().unwrap_or(0) > PAGE_MAX;
            d["too_large"] = json!(large);
            d["has_bytes"] = json!(!large && !["none", "facts", "chart"].contains(&view));
            if let Some(o) = d.as_object_mut() {
                for k in ["path", "src", "open"] {
                    o.remove(k);
                }
            }
            Json(d).into_response()
        }
        Err(e) => refuse(e),
    }
}

pub(crate) async fn page_bytes(st: &AppState, dir: &Path, address: &str, headers: &HeaderMap) -> Response {
    let mut r = match allowed(dir, address) {
        Err(e) => return refuse(e),
        Ok(Target::File(p)) => {
            let (real, md) = match open_file(&p) {
                Ok(x) => x,
                Err(e) => return refuse(e),
            };
            if KINDS.view.get(kind_of(&real.to_string_lossy())).is_some_and(|v| v == "render") {
                super::file_viewer::serve_preview(&real).await
            } else if md.len() > PAGE_MAX {
                return refuse((StatusCode::PAYLOAD_TOO_LARGE, "this file is too large to show here".into()));
            } else {
                super::file_viewer::serve_file(&real, headers).await
            }
        }
        Ok(Target::Record("signatures", id)) => match super::signatures::artifact_pdf(st, id).await {
            Ok(bytes) => ([(header::CONTENT_TYPE, "application/pdf")], bytes).into_response(),
            Err(e) => return refuse((e.status, e.message)),
        },
        Ok(Target::Record(..)) => return refuse((StatusCode::NOT_FOUND, "this has no file".into())),
    };
    // Someone's web page must not run as amux if this address is opened directly.
    r.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox"));
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Craft format with no kind would be missing from the Artifacts tab and
    /// have no preview anywhere, which is how all 27 native formats were until
    /// 2026-12-25.
    #[test]
    fn every_format_a_craft_app_opens_has_a_kind() {
        let reg: Value = serde_json::from_str(include_str!("../../../../tools/registry.json")).unwrap();
        let mut n = 0;
        for (id, t) in reg["tools"].as_object().unwrap() {
            for key in ["native", "also"] {
                for e in t[key].as_array().unwrap().iter().filter_map(Value::as_str) {
                    n += 1;
                    assert_ne!(kind_of(&format!("/w/x{e}")), "file", "{id} opens {e}: give it a kind in artifact.js");
                    assert!(key == "also" || listed_kind(&format!("/w/x{e}")).is_some(), "{id} saves {e}, which the Artifacts tab leaves out");
                }
            }
        }
        assert!(n > 40, "read {n} formats");
    }

    #[test]
    fn an_address_names_a_file_or_one_record() {
        assert_eq!(read_address("file:/w/a b.pdf").unwrap(), Target::File("/w/a b.pdf".into()));
        assert_eq!(read_address("/w/a.pdf").unwrap(), Target::File("/w/a.pdf".into()));
        assert_eq!(read_address("signatures:01ab").unwrap(), Target::Record("signatures", "01ab".into()));
        for bad in ["", "a.pdf", "file:a.pdf", "signatures:", "analytics:../x", "scheduling:a b", "https://x.com/a.pdf"] {
            assert_eq!(read_address(bad).unwrap_err().0, StatusCode::BAD_REQUEST, "{bad}");
        }
    }

    #[test]
    fn a_file_is_described_and_a_missing_or_secret_one_is_not() {
        let t = tempfile::tempdir().unwrap();
        for f in ["one pager.pdf", "cut.filmcraft", "site.html", "server.pem", "odd.zzz"] {
            std::fs::write(t.path().join(f), "x").unwrap();
        }
        let d = |f: &str| describe_file(&t.path().join(f));
        let pdf = d("one pager.pdf").unwrap();
        assert_eq!((pdf["kind"].as_str(), pdf["name"].as_str(), pdf["size"].as_u64()), (Some("pdf"), Some("one pager.pdf"), Some(1)));
        assert!(pdf["href"].as_str().unwrap().ends_with("/one%20pager.pdf"), "{pdf}");
        assert_eq!(d("cut.filmcraft").unwrap()["kind"], "project");
        assert_eq!(d("site.html").unwrap()["kind"], "page");
        assert_eq!(d("odd.zzz").unwrap()["kind"], "file");
        assert_eq!(d("gone.pdf").unwrap_err().0, StatusCode::NOT_FOUND);
        assert_eq!(d("server.pem").unwrap_err().0, StatusCode::FORBIDDEN);
    }

    #[test]
    fn an_app_shows_only_what_its_list_names() {
        let t = tempfile::tempdir().unwrap();
        let ask = |a: &str| allowed(t.path(), a).map_err(|e| e.0);
        assert_eq!(ask("file:/w/a.pdf"), Err(StatusCode::FORBIDDEN), "no list means nothing");
        std::fs::write(t.path().join("artifacts.json"), r#"["/w/a.pdf", "analytics:abc"]"#).unwrap();
        assert!(ask("file:/w/a.pdf").is_ok() && ask("analytics:abc").is_ok());
        assert_eq!(ask("file:/w/../w/a.pdf"), Err(StatusCode::FORBIDDEN));
        assert_eq!(ask("file:/w/b.pdf"), Err(StatusCode::FORBIDDEN));
        assert_eq!(ask("scheduling:abc"), Err(StatusCode::FORBIDDEN));
        std::fs::write(t.path().join("artifacts.json"), "{oops").unwrap();
        assert_eq!(ask("file:/w/a.pdf"), Err(StatusCode::CONFLICT));
    }
}
