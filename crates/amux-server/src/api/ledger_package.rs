//! A file an auditor can check without amux (docs/design/ledger-tab.md).
//!
//! `GET /api/ledger/package?ref=<outcome>` or `?since_h=<hours>[&who=]`: a zip
//! holding a page to read, the exact ledger rows behind it, the evidence each
//! step kept, the newest signed checkpoint, a manifest signed with this host's
//! key, and `verify.py`, which checks all of it with only Python.
//!
//! What it proves and what it does not is written in its README. The rows of
//! one outcome are not next to each other in the chain, so the package shows
//! that each row still hashes to its sealed hash and that this host signed
//! that set; that nothing was removed between them is shown by the whole
//! chain (`/api/ledger/verify`), which a package this size cannot carry.

use super::ledger_view::{self as view, Viewer};
use super::ledger_words::{self as words};
use super::{governance, human_proof, ledger, ledger_checkpoint, org, AppState};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;

/// Most ledger rows one package carries. Past it, the package says so.
const MAX_ROWS: i64 = 20_000;
const MAX_IMAGES: usize = 40;
const VERIFY_PY: &str = include_str!("ledger_verify.py");

#[derive(Deserialize, Default)]
pub struct PackageQ {
    #[serde(rename = "ref")]
    reference: Option<String>,
    since_h: Option<f64>,
    who: Option<String>,
}

/// Everything leaves in one file, so this keeps the export's own rule: the
/// owner, an admin or an auditor, never a narrower grant or a worker.
fn may(h: &HeaderMap) -> bool {
    if super::email::hdr_worker(h).is_some() && !org::is_verified_local_member(h) {
        return false;
    }
    governance::can_read(h) || (org::local_member_scope(h).is_none() && !human_proof::owner_credential_configured())
}

type Files = BTreeMap<String, Vec<u8>>;

fn when(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string()).unwrap_or_default()
}

fn html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

const STYLE: &str = "body{font:15px/1.5 system-ui,sans-serif;max-width:860px;margin:32px auto;padding:0 16px;color:#1b1f24}\
h1{font-size:22px}h2{font-size:16px;margin-top:28px}table{border-collapse:collapse;width:100%}td,th{text-align:left;vertical-align:top;\
padding:6px 10px 6px 0;border-bottom:1px solid #d9dde3}.d{color:#59636e}pre{white-space:pre-wrap;background:#f4f6f8;padding:10px}img{max-width:100%}";

fn page(title: &str, body: &str) -> Vec<u8> {
    format!("<!doctype html><meta charset=\"utf-8\"><title>{0}</title><style>{STYLE}</style><h1>{0}</h1>{body}", html(title)).into_bytes()
}

fn block(b: &Value) -> String {
    let s = |k: &str| html(b[k].as_str().unwrap_or(""));
    match b["kind"].as_str() {
        Some("diff") => format!("<h3>{}</h3><p class=d>Before</p><pre>{}</pre><p class=d>After</p><pre>{}</pre>", s("title"), s("before"), s("after")),
        Some("image") => format!("<h3>{}</h3><p class=d>{}</p><img src=\"evidence/{}\">", s("title"), s("text"), s("file")),
        _ => format!("<h3>{}</h3><pre>{}</pre>", s("title"), s("text")),
    }
}

fn rows_table(rows: &[Value]) -> String {
    let mut t = String::from("<table><tr><th>When</th><th>Who</th><th>What</th><th>Allowed by</th></tr>");
    for r in rows {
        let s = |k: &str| html(r[k].as_str().unwrap_or(""));
        let note = s("note");
        t += &format!(
            "<tr><td>{}</td><td>{}{}</td><td>{}{}</td><td>{}</td></tr>",
            when(r["at"].as_i64().unwrap_or(0)),
            s("who_label"),
            if r["trust"] == "proven" { "" } else { "<br><span class=d>identity not proven</span>" },
            s("what"),
            if note.is_empty() { String::new() } else { format!("<br><span class=d>{note}</span>") },
            s("authority"),
        );
    }
    t + "</table>"
}

/// One outcome: its story, its rows, its evidence.
fn one(c: &Connection, home: &Path, story: &Value, files: &mut Files) -> rusqlite::Result<(String, Vec<i64>)> {
    let v = Viewer::all();
    let title = story["outcome"]["title"].as_str().unwrap_or("Outcome").to_string();
    let mut seqs = vec![];
    let mut evidence = String::new();
    let mut images = 0;
    let steps = story["steps"].as_array().cloned().unwrap_or_default();
    for s in &steps {
        let mut blocks: Vec<Value> = s["kept"].as_array().cloned().unwrap_or_default();
        if let Some(id) = s["event"].as_str() {
            if let Some(r) = words::rows(c, "event_id = ?1", &[&id])?.first() {
                seqs.push(r.seq);
                blocks.extend(view::evidence(c, r, true)?);
            }
        }
        for b in blocks.iter_mut().filter(|b| b["kind"] == "image") {
            let id = b["id"].as_i64().unwrap_or(-1);
            let bytes = view::image_path(c, home, id, &v)?.filter(|_| images < MAX_IMAGES).and_then(|p| std::fs::read(p).ok());
            match bytes {
                Some(bytes) => {
                    images += 1;
                    let name = format!("page-{id}.{}", if bytes.starts_with(b"\x89PNG") { "png" } else { "jpg" });
                    files.insert(format!("evidence/{name}"), bytes);
                    b["file"] = json!(name);
                }
                None => *b = json!({"title": "The page at that moment", "kind": "gone", "text": "The screenshot is no longer kept."}),
            }
        }
        if !blocks.is_empty() {
            evidence += &format!("<h2>{}: {} {}</h2>", when(s["at"].as_i64().unwrap_or(0)), html(s["who_label"].as_str().unwrap_or("")), html(s["what"].as_str().unwrap_or("")));
            evidence.extend(blocks.iter().map(block));
        }
    }
    let list = |v: &Value| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(|g| format!("<li>{}</li>", html(g))).collect::<String>()).unwrap_or_default();
    let gaps = list(&story["gaps"]);
    let content: String = story["content"].as_array().map(|a| a.iter().map(block).collect()).unwrap_or_default();
    let body = format!(
        "<p>{} &middot; {}</p>{}<h2>What happened</h2>{}{}{}",
        html(story["outcome"]["kind_label"].as_str().unwrap_or("")),
        html(story["outcome"]["state_label"].as_str().unwrap_or("")),
        if gaps.is_empty() { String::new() } else { format!("<h2>What the record does not show</h2><ul>{gaps}</ul>") },
        rows_table(&steps),
        if content.is_empty() { String::new() } else { format!("<h2>The content</h2>{content}") },
        if evidence.is_empty() { String::new() } else { format!("<h2>Evidence for each step</h2>{evidence}") },
    );
    files.insert("story.html".into(), page(&title, &body));
    files.insert("story.json".into(), serde_json::to_vec_pretty(story).unwrap_or_default());
    Ok((title, seqs))
}

/// A time range: every row in it, oldest first, amux's own checks included.
fn range(c: &Connection, home: &Path, since_h: f64, who: &str, files: &mut Files) -> rusqlite::Result<(String, Vec<i64>, bool)> {
    let until = chrono::Utc::now().timestamp_millis();
    let since = until - (since_h * 3_600_000.0) as i64;
    let actor = if who.is_empty() { String::new() } else { words::norm(who) };
    let bare = actor.trim_start_matches("worker:").to_string();
    let mut rows = if actor.is_empty() {
        words::rows(c, "ts BETWEEN ?1 AND ?2 ORDER BY ts LIMIT ?3", &[&since, &until, &(MAX_ROWS + 1)])?
    } else {
        let mut v = vec![];
        for pred in ["actor = ?4", "actor = ?5 AND ?4 <> ?5", "claimed = ?4"] {
            v.extend(words::rows(c, &format!("{pred} AND ts BETWEEN ?1 AND ?2 AND ?4 = ?4 AND ?5 = ?5 ORDER BY ts LIMIT ?3"), &[&since, &until, &(MAX_ROWS + 1), &actor, &bare])?);
        }
        v.sort_by_key(|r| r.seq);
        v.dedup_by_key(|r| r.seq);
        v
    };
    let cut = rows.len() as i64 > MAX_ROWS;
    rows.truncate(MAX_ROWS as usize);
    let label = |a: &str| super::attribution::label(a);
    let shown: Vec<Value> = rows.iter().filter(|r| words::category(r) != "check").map(|r| words::brief(r, &label)).collect();
    let (all, _) = super::ledger_outcomes::list(c, home, since, until, "");
    let outs: Vec<Value> = all.iter().filter(|o| actor.is_empty() || o.who == actor).map(|o| o.json(super::ledger_outcomes::signoff(c, o))).collect();
    let title = format!("{} from {} to {}", if actor.is_empty() { "The amux record".into() } else { format!("{}'s record", label(&actor)) }, when(since), when(until));
    let mut t = String::from("<table><tr><th>When</th><th>Outcome</th><th>By</th><th>State</th><th>Signed off by</th></tr>");
    for o in &outs {
        let s = |v: &Value| html(v.as_str().unwrap_or(""));
        t += &format!("<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>", when(o["at"].as_i64().unwrap_or(0)), s(&o["title"]), s(&o["who_label"]), s(&o["state_label"]), s(&o["signoff"]["label"]));
    }
    let last = rows.last().map(|r| when(r.ts)).unwrap_or_default();
    let body = format!(
        "{}<h2>Outcomes ({})</h2>{t}</table><h2>Actions ({})</h2><p class=d>{} automatic checks are in records.json and not listed here.</p>{}",
        if cut { format!("<p><b>This package stops at {MAX_ROWS} ledger rows ({last}). Ask for a shorter range or one worker for the rest.</b></p>") } else { String::new() },
        outs.len(), shown.len(), rows.len() - shown.len(), rows_table(&shown),
    );
    files.insert("story.html".into(), page(&title, &body));
    files.insert("story.json".into(), serde_json::to_vec_pretty(&json!({"title": title, "outcomes": outs, "events": shown, "stops_early": cut})).unwrap_or_default());
    Ok((title, rows.iter().map(|r| r.seq).collect(), cut))
}

fn readme(title: &str, n: usize, cut: bool) -> String {
    format!(
        "{title}\n{}\n\nOpen story.html to read it. Run `python3 verify.py` to check it.\n\n\
         WHAT IS HERE\n  story.html       what happened, in plain words, with the evidence\n  story.json       the same, for a program\n  \
         records.json     the {n} ledger rows behind it, with every value each hash was made from\n  evidence/        pages the workers saw\n  \
         checkpoint.json  the newest signed checkpoint of the whole ledger\n  public-key.pem   the key that signed the checkpoint and this package\n  \
         manifest.json    the hash of every file, signed in manifest.sig\n\n\
         WHAT IT PROVES\n  Each ledger row is exactly as it was sealed, and this amux server made this package.\n\n\
         WHAT IT DOES NOT PROVE\n  That no row was left out. Each row's hash includes the one before it, so a removed row breaks the whole\n  \
         chain, and the organization can show you that check (GET /api/ledger/verify) next to copies of the signed\n  \
         checkpoints it published elsewhere.\n  Text was passed through a secret filter, so a password in a message is replaced.\n{}",
        "=".repeat(title.chars().count().min(100)),
        if cut { format!("\nTHIS PACKAGE STOPS AT {MAX_ROWS} ROWS. The range you asked for has more.\n") } else { String::new() },
    )
}

/// The package as zip bytes, and how many ledger rows it holds.
pub fn build(c: &Connection, home: &Path, story: Option<&Value>, since_h: f64, who: &str) -> anyhow::Result<(Vec<u8>, usize)> {
    let mut files = Files::new();
    let (title, seqs, cut) = match story {
        Some(s) => {
            let (t, v) = one(c, home, s, &mut files)?;
            (t, v, false)
        }
        None => range(c, home, since_h, who, &mut files)?,
    };
    let mut proofs = vec![];
    for seq in seqs.into_iter().collect::<BTreeSet<_>>() {
        proofs.extend(ledger::proof(c, seq)?);
    }
    files.insert("records.json".into(), serde_json::to_vec(&proofs)?);
    if let Some(cp) = ledger_checkpoint::latest(c)? {
        let mut j = cp.export();
        j["signed_message"] = json!(cp.message());
        files.insert("checkpoint.json".into(), serde_json::to_vec_pretty(&j)?);
    }
    files.insert("README.txt".into(), readme(&title, proofs.len(), cut).into_bytes());
    files.insert("verify.py".into(), VERIFY_PY.as_bytes().to_vec());
    let pk = ledger_checkpoint::public_key(home, true).map_err(anyhow::Error::msg)?.unwrap_or_default();
    files.insert("public-key.pem".into(), ledger_checkpoint::public_key_pem(&pk).unwrap_or_default().into_bytes());
    let manifest = serde_json::to_vec_pretty(&json!({
        "format": "amux-audit-package-v1", "title": title, "made_at": when(chrono::Utc::now().timestamp_millis()),
        "host": ledger_checkpoint::host_id(home), "row_format": "amux-ledger-row-v1", "ledger_rows": proofs.len(), "stops_early": cut,
        "files": files.iter().map(|(n, b)| (n.clone(), json!(ledger::sha256_hex(b)))).collect::<serde_json::Map<_, _>>(),
    }))?;
    let (_, sig) = ledger_checkpoint::sign_detached(home, &manifest).map_err(anyhow::Error::msg)?;
    files.insert("manifest.json".into(), manifest);
    files.insert("manifest.sig".into(), sig.into_bytes());
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, bytes) in &files {
        z.start_file(format!("amux-audit/{name}"), zip::write::SimpleFileOptions::default())?;
        z.write_all(bytes)?;
    }
    Ok((z.finish()?.into_inner(), proofs.len()))
}

pub async fn route(State(state): State<AppState>, h: HeaderMap, Query(q): Query<PackageQ>) -> Response {
    if !may(&h) {
        return view::refuse(StatusCode::FORBIDDEN, "ledger_package_refused", "The owner, an admin or an auditor can download an audit package.");
    }
    let reference = q.reference.filter(|r| !r.is_empty());
    let since_h = q.since_h.filter(|x| x.is_finite() && *x > 0.0);
    if reference.is_none() && since_h.is_none() {
        return view::refuse(StatusCode::BAD_REQUEST, "ledger_package_scope", "Name an outcome (ref) or a time range (since_h).");
    }
    let story = match &reference {
        Some(r) => match view::named_story(&state, r.clone(), Viewer::all()).await {
            Ok(Some(s)) => Some(s),
            Ok(None) => return view::refuse(StatusCode::NOT_FOUND, "ledger_not_found", "Nothing in the ledger has that name."),
            Err(r) => return r,
        },
        None => None,
    };
    let (home, who) = (crate::config::amux_home(), q.who.unwrap_or_default());
    let built = state.store.read_async(move |c| build(c, &home, story.as_ref(), since_h.unwrap_or(24.0), &who)).await;
    match built {
        Ok((bytes, n)) => {
            let what = reference.unwrap_or_else(|| "a time range".into());
            view::looked(&state, &h, "ledger.package", &what).await;
            tracing::info!(what, rows = n, bytes = bytes.len(), measured = true, n_considered = n, verdict = "ledger_package_made", "an audit package was downloaded");
            let safe: String = what.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).take(60).collect();
            (
                [(header::CONTENT_TYPE, "application/zip".to_string()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"amux-audit-{safe}.zip\""))],
                bytes,
            )
                .into_response()
        }
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "ledger_package_failed", "an audit package could not be made");
            view::refuse(StatusCode::INTERNAL_SERVER_ERROR, "ledger_package_failed", "The package could not be made. The server log says why.")
        }
    }
}

#[cfg(test)]
#[path = "ledger_package_tests.rs"]
mod tests;
