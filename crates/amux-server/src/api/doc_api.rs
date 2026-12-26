//! `/api/doc`: edit a text file as a participant, not by overwriting it
//! (docs/design/document-edits.md).
//!
//! A worker used to change a shared document by writing the file: the room saw
//! the new bytes, attributed them to "file on disk" and could not tell what
//! the worker had read. Here a caller reads the text with a `version`, then
//! sends the edits it made against that version. They are merged into the
//! room's Yjs doc when the file is open and by the same code when it is not,
//! relayed to every open page under the caller's proven identity, and saved.
//!
//! - `GET /api/doc?path=`: the text and its `version`.
//! - `GET /api/doc/edits?path=|actor=`: who changed what (`doc_edits.rs`).
//! - `POST /api/doc/edit`: `{path, version?, edits: [...]}`, each edit
//!   `{find, replace, all?}` or `{start, end, text}` (UTF-16 offsets into that
//!   version). All of them apply or none does. An edit whose target text is
//!   gone answers 409 `target_gone` with the current text and version.

use super::doc_merge::{Edit, Refused};
use super::fs::{expanduser, j, parse_body, parse_qs, pystr};
use super::rt::{Access, Ident};
use super::AppState;
use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};

/// Most edits in one call.
const MAX_EDITS: usize = 500;
const MAX_BODY: usize = 16 << 20;

/// Who made a change, and how the server knows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Who {
    /// Proven (`ledger::principal`): `owner`, `member:<email>`,
    /// `worker:<name>`, `app:<id>`, `policy:<name>`, or `anonymous`.
    pub actor: String,
    /// What proved it: `owner_credential`, `worker_token`, ...
    pub proven_by: String,
    /// A name the request gave and did not prove.
    pub claimed: Option<String>,
    pub on_behalf_of: Option<String>,
    pub trace_id: Option<String>,
    pub request_id: Option<String>,
    /// The name file versions are kept under (`versions::actor`).
    pub name: String,
    /// How the change came: `room`, `doc_edit`, `save`, `restore`, `upload`
    /// or `disk`.
    pub via: &'static str,
}

impl Who {
    pub(crate) fn from_headers(headers: &HeaderMap, via: &'static str) -> Self {
        let home = crate::config::amux_home();
        let p = super::ledger::principal(&home, headers);
        let on_behalf_of = p.on_behalf_of.or_else(|| working_for(&home, p.actor.strip_prefix("worker:")?));
        Who {
            actor: p.actor,
            proven_by: p.authority,
            claimed: p.claimed,
            on_behalf_of,
            trace_id: super::trace::current().map(|t| t.trace_id),
            request_id: crate::db::interactions::current_id(),
            name: super::versions::actor(headers),
            via,
        }
    }

    /// A change found in the file, by nobody amux saw make it.
    pub(crate) fn unknown_on_disk() -> Self {
        Who {
            actor: super::doc_edits::UNATTRIBUTED.into(), proven_by: "none".into(), claimed: None, on_behalf_of: None,
            trace_id: None, request_id: None, name: String::new(), via: "disk",
        }
    }

    /// `worker` wrote a file directly, as its own hook reported.
    pub(crate) fn from_hook(worker: &str, source: &str) -> Self {
        Who {
            actor: format!("worker:{worker}"), proven_by: format!("worker_hook:{source}"),
            on_behalf_of: working_for(&crate::config::amux_home(), worker), name: worker.to_string(), ..Self::unknown_on_disk()
        }
    }

    /// What a page shows. An unproven name says it is unproven.
    pub(crate) fn label(&self) -> String {
        let short = |a: &str| super::typing::label(a.split_once(':').map(|x| x.1).unwrap_or(a));
        match (&self.claimed, self.actor.as_str()) {
            (Some(c), "anonymous") => format!("{} (unverified)", short(c)),
            (_, a) => short(a),
        }
    }
}

/// The person whose message a worker is working on, as its commits already say
/// (agent_commit.rs).
pub(crate) fn working_for(home: &Path, lane: &str) -> Option<String> {
    let who = std::fs::read_to_string(super::agent_commit::on_behalf_file(home, lane)?).ok()?;
    let who = who.trim();
    (who == "owner" || who.starts_with("member:")).then(|| who.to_string())
}

// ── Versions a caller may edit against ──────────────────────────────────────

pub(crate) fn version_of(text: &str) -> String {
    super::ledger::sha256_hex(text.as_bytes())
}

/// Texts handed out by a read, newest last. A text amux also kept as a file
/// version is found there after this forgets it.
struct Seen {
    path: PathBuf,
    version: String,
    text: Arc<str>,
}
const SEEN_MAX: usize = 256;
const SEEN_MAX_BYTES: usize = 32 * 1024 * 1024;

fn seen() -> &'static Mutex<VecDeque<Seen>> {
    static S: OnceLock<Mutex<VecDeque<Seen>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

pub(crate) fn remember(path: &Path, version: &str, text: &str) {
    let mut s = seen().lock().unwrap_or_else(|p| p.into_inner());
    s.retain(|x| x.path != path || x.version != version);
    s.push_back(Seen { path: path.to_path_buf(), version: version.to_string(), text: text.into() });
    let mut bytes: usize = s.iter().map(|x| x.text.len()).sum();
    while s.len() > SEEN_MAX || (bytes > SEEN_MAX_BYTES && s.len() > 1) {
        bytes -= s.pop_front().map(|x| x.text.len()).unwrap_or(0);
    }
}

pub(crate) fn text_of_version(path: &Path, version: &str) -> Option<Arc<str>> {
    let held = {
        let s = seen().lock().unwrap_or_else(|p| p.into_inner());
        s.iter().find(|x| x.path == path && x.version == version).map(|x| x.text.clone())
    };
    held.or_else(|| super::versions::text_by_sha(path, version).map(Into::into))
}

// ── Routes ──────────────────────────────────────────────────────────────────

type Refusal = Box<Response>;

fn no(code: u16, v: Value) -> Refusal {
    Box::new(j(code, v))
}

/// The file a request names, if this caller may do `want` to it. The rules are
/// the file routes' own (`rt::room_access`).
pub(crate) fn target(headers: &HeaderMap, raw: &str, want: Access) -> Result<PathBuf, Refusal> {
    if raw.is_empty() {
        return Err(no(400, json!({"error": "missing path"})));
    }
    let p = expanduser(raw);
    if !p.is_absolute() {
        return Err(no(400, json!({"error": "absolute path required"})));
    }
    let p = super::fs::resolve_nonstrict(&p);
    let access = super::rt::room_access(&Ident::from_headers(headers), &super::rt::file_room(&p))
        .map_err(|why| no(403, json!({"error": why})))?;
    if want == Access::Write && access == Access::Read {
        return Err(no(403, json!({"error": "refused: you may read this file but not change it"})));
    }
    let Some(meta) = std::fs::metadata(&p).ok().filter(|m| m.is_file()) else {
        return Err(no(404, json!({"error": "file not found", "path": pystr(&p)})));
    };
    if meta.len() > super::rt_y::MAX_MD_BYTES {
        return Err(no(413, json!({"error": "too large to edit as a document", "max_bytes": super::rt_y::MAX_MD_BYTES})));
    }
    // The whole file must be text: one read as nothing would be saved as nothing.
    if !super::file_viewer::editable_as_text(&p) || std::fs::read_to_string(&p).is_err() {
        return Err(no(415, json!({"error": "not a text file", "path": pystr(&p)})));
    }
    Ok(p)
}

/// Run file and room work off the async threads, and flatten its refusal.
pub(crate) async fn blocking(f: impl FnOnce() -> Result<Response, Refusal> + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(r)) => r,
        Ok(Err(r)) => *r,
        Err(e) => j(500, json!({"error": e.to_string()})),
    }
}

pub(crate) async fn json_body(req: Request) -> Result<(HeaderMap, Value), Refusal> {
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_BODY).await.map_err(|e| no(400, json!({"error": e.to_string()})))?;
    let v = parse_body(&bytes).map_err(|e| no(400, json!({"error": e})))?;
    Ok((parts.headers, v))
}

async fn read(req: Request) -> Response {
    let qs = parse_qs(req.uri().query().unwrap_or(""));
    let raw = qs.into_iter().find(|(k, _)| k == "path").map(|(_, v)| v).unwrap_or_default();
    let headers = req.headers().clone();
    let who = Who::from_headers(&headers, "doc_edit");
    blocking(move || {
        let p = target(&headers, &raw, Access::Read)?;
        let (text, open) = super::rt::doc_text(&p).map_err(|e| no(500, json!({"error": e})))?;
        let version = version_of(&text);
        remember(&p, &version, &text);
        if open {
            super::rt::doc_presence(&p, &who, json!({"doing": "reading"}));
        }
        Ok(j(200, json!({"path": pystr(&p), "version": version, "length": super::doc_merge::units(&text), "content": text, "open": open})))
    })
    .await
}

pub(crate) fn parse_edits(body: &Value) -> Result<Vec<Edit>, String> {
    let list = body.get("edits").and_then(Value::as_array).ok_or("edits must be a list")?;
    if list.is_empty() || list.len() > MAX_EDITS {
        return Err(format!("send 1 to {MAX_EDITS} edits"));
    }
    let str_of = |e: &Value, k: &str| e.get(k).and_then(Value::as_str).map(str::to_string);
    let off = |e: &Value, k: &str| e.get(k).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
    list.iter()
        .map(|e| match (str_of(e, "find"), str_of(e, "replace")) {
            (Some(find), Some(replace)) => Ok(Edit::Replace { find, replace, all: e.get("all").and_then(Value::as_bool).unwrap_or(false) }),
            _ => match (off(e, "start"), off(e, "end"), str_of(e, "text")) {
                (Some(start), Some(end), Some(text)) => Ok(Edit::Range { start, end, text }),
                _ => Err("each edit is {find, replace, all?} or {start, end, text}".to_string()),
            },
        })
        .collect()
}

/// An edit that was not made: what is wrong with it, and the text as it is
/// now, so the caller can look again without another read.
fn refused(p: &Path, r: &Refused, current: &str) -> Response {
    let version = version_of(current);
    remember(p, &version, current);
    let (status, code, edit, error) = match r {
        Refused::Gone { edit } => (409, "target_gone", edit, "the text this edit changes is not there any more".to_string()),
        Refused::NotUnique { edit, count } => (409, "target_not_unique", edit, format!("that text is there {count} times; include more of it, or send all:true")),
        Refused::VersionUnknown { edit } => (409, "version_unknown", edit, "amux does not have that version of the file; use the current text below".to_string()),
        Refused::Invalid { edit, why } => (400, "edit_invalid", edit, why.to_string()),
    };
    j(status, json!({"error": error, "code": code, "edit": edit, "applied": 0, "path": pystr(p), "version": version, "content": current}))
}

async fn edit(req: Request) -> Response {
    let (headers, body) = match json_body(req).await {
        Ok(x) => x,
        Err(r) => return *r,
    };
    let edits = match parse_edits(&body) {
        Ok(e) => e,
        Err(e) => return j(400, json!({"error": e})),
    };
    let who = Who::from_headers(&headers, "doc_edit");
    blocking(move || {
        let p = target(&headers, body.get("path").and_then(Value::as_str).unwrap_or(""), Access::Write)?;
        let version = body.get("version").and_then(Value::as_str).filter(|v| !v.is_empty());
        Ok(answer(&p, super::rt::edit_doc(&p, version, &edits, &who), &who))
    })
    .await
}

/// The answer to an edit, made or not.
fn answer(p: &Path, done: Result<super::rt::Edited, super::rt::NotEdited>, who: &Who) -> Response {
    match done {
        Ok(d) => {
            let version = version_of(&d.text);
            remember(p, &version, &d.text);
            tracing::info!(path = %pystr(p), actor = %who.actor, proven_by = %who.proven_by, open = d.open, merged = d.merged,
                verdict = "doc_edited", measured = true, n_considered = d.changes, "a document was edited through the edit call");
            j(200, json!({
                "ok": true, "path": pystr(p), "version": version, "changes": d.changes, "merged": d.merged, "open": d.open,
                "etag": super::file_viewer::current_etag(p), "actor": who.actor, "proven_by": who.proven_by,
                "claimed": who.claimed, "on_behalf_of": who.on_behalf_of,
            }))
        }
        Err(super::rt::NotEdited::Refused(r, current)) => {
            tracing::info!(path = %pystr(p), actor = %who.actor, reason = ?r, verdict = "doc_edit_refused", measured = true,
                n_considered = 1, "a document edit was not made; the caller got the current text");
            refused(p, &r, &current)
        }
        Err(super::rt::NotEdited::Failed(e)) => {
            tracing::warn!(path = %pystr(p), actor = %who.actor, error = %e, verdict = "doc_edit_failed", "a document edit could not be saved");
            j(500, json!({"error": e, "code": "not_saved"}))
        }
    }
}

/// `GET /api/doc/edits?path=` or `?actor=`: the record, newest first
/// (`doc_edits.rs`). `corrections=1` answers only a person changing or removing
/// text a worker wrote, oldest first, after `after=<edit id>`.
async fn edits(State(state): State<AppState>, req: Request) -> Response {
    let qs = parse_qs(req.uri().query().unwrap_or(""));
    let get = |k: &str| qs.iter().find(|(x, _)| x == k).map(|(_, v)| v.trim().to_string()).filter(|v| !v.is_empty());
    let num = |k: &str, d: i64| get(k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(d);
    let (path, actor) = (get("path"), get("actor"));
    if path.is_none() && actor.is_none() {
        return j(400, json!({"error": "name a file (path=) or an actor (actor=owner, member:<email> or worker:<name>)"}));
    }
    let path = match path.map(|p| expanduser(&p)) {
        Some(p) if !p.is_absolute() => return j(400, json!({"error": "absolute path required"})),
        p => p.map(|p| super::fs::resolve_nonstrict(&p)),
    };
    let ident = Ident::from_headers(req.headers());
    let may_read = move |p: &str| super::rt::room_access(&ident, &format!("file:{p}")).is_ok();
    let key = path.as_ref().map(|p| pystr(p));
    if let Some(k) = key.as_deref().filter(|k| !may_read(k)) {
        return j(403, json!({"error": "access denied", "path": k}));
    }
    // A worker asking about an actor and not a file learns about itself: its
    // folder boundary is checked on the path a request names.
    if let (None, Some(lane)) = (&key, super::capabilities::acting_worker(&crate::config::amux_home(), req.headers())) {
        if actor.as_deref() != Some(format!("worker:{lane}").as_str()) {
            return j(403, json!({"error": "a worker may ask about its own edits, or name a file with path=", "code": "doc_edits_own_only"}));
        }
    }
    let limit = num("limit", 100).clamp(1, 500);
    let (before, after) = (num("before", i64::MAX), num("after", 0));
    let only_corrections = matches!(get("corrections").as_deref(), Some("1" | "true"));
    let (k, a) = (key.clone(), actor.clone());
    let read = state
        .store
        .read_async(move |c| {
            if only_corrections {
                let rows = super::doc_edits::corrections(c, after, k.as_deref(), limit)?;
                let rows: Vec<Value> = rows.into_iter().filter(|r| a.as_ref().is_none_or(|a| *a == r.person || *a == r.worker)).map(|r| json!(r)).collect();
                let n = rows.len() as i64;
                return Ok((rows, n));
            }
            Ok(super::doc_edits::list(c, k.as_deref(), a.as_deref(), before, limit)?)
        })
        .await;
    let on = super::doc_edits::enabled();
    match read {
        Ok((rows, n)) => {
            let rows: Vec<Value> = rows.into_iter().filter(|r| key.is_some() || r["path"].as_str().is_some_and(&may_read)).collect();
            j(200, json!({
                "path": key, "actor": actor, "edits": rows, "measured": on, "n_considered": n,
                "why_unmeasured": (!on).then_some("AMUX_DOC_EDITS=off: edits made now are not recorded"),
                // Made, and recorded when the burst they are in ends.
                "pending": path.as_deref().map(super::rt::doc_edits_pending),
                "since_start": {"recorded": super::doc_edits::RECORDED.load(Ordering::Relaxed), "failed": super::doc_edits::FAILED.load(Ordering::Relaxed)},
            }))
        }
        Err(e) => j(500, json!({"error": e.to_string(), "measured": false, "n_considered": 0, "why_unmeasured": "the edit record could not be read"})),
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(read))
        .route("/edits", get(edits))
        .route("/edit", post(edit).layer(axum::extract::DefaultBodyLimit::max(MAX_BODY)))
}
