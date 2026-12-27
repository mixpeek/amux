//! Studio: a visual editor for an app's page (docs/research/wix-kong.md).
//!
//! The page is a document of sections in `studio.json`. Publishing renders it
//! to the app's own `index.html`, so everything an app already has (its address,
//! public link, domains, versions, worker) works on it unchanged. A person edits
//! it in Apps > Design and the app's worker edits it with the same two calls:
//! `GET` and `PUT /api/pages/{name}/studio`.
//!
//! A list section reads one of the app's tables and a form section adds rows to
//! one. Publishing makes the table and the API routes they need, under
//! `/studio/<section id>`, and puts a gateway rate limit on each form.
//!
//! A save never overwrites what it did not read: a stale `rev` is refused, and
//! so is publishing over HTML that was written by hand, until `replace` says so.
//!
//! Log signal: `page_studio_saved`, `page_studio_conflict`.

use super::page_api::{self, RouteSpec};
use super::{pages, AppState};
use axum::extract::Path as UrlPath;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

const CSS: &str = include_str!("page_studio.css");
const RUN_JS: &str = include_str!("page_studio_run.js");
const EDIT_JS: &str = include_str!("page_studio_edit.js");
const EDIT_CSS: &str = "[data-sid]{cursor:pointer}[data-sid]:hover{outline:1px dashed #1f7aff;outline-offset:-1px}.st-on{outline:2px solid #1f7aff!important;outline-offset:-2px}\
[data-f]{cursor:text;min-width:1ch}[data-f]:focus{outline:2px solid #1f7aff;outline-offset:3px}[data-f]:empty::before{content:attr(data-hint);opacity:.45}\
.st-bar{position:fixed;right:10px;z-index:99;display:flex;gap:2px;padding:3px;border-radius:8px;background:#16181d;box-shadow:0 2px 12px rgb(0 0 0/.35)}.st-bar[hidden],.st-bar [hidden]{display:none}\
.st-bar button{font:600 13px system-ui,sans-serif;color:#fff;background:none;border:0;border-radius:6px;padding:0 10px;min-height:34px;min-width:34px;cursor:pointer}.st-bar button:hover{background:#343943}\
@media(pointer:coarse){.st-bar button{min-height:44px;min-width:44px}}";

pub(crate) static KIT: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("page_studio_kit.json")).unwrap_or_else(|e| {
        tracing::error!(target: "amux::pages", error = %e, measured = true, n_considered = 1, verdict = "page_studio_kit_unreadable", "Studio has no section types");
        Value::Null
    })
});

/// Tables a page's sections may not name: amux keeps them in every app.
const RESERVED: &[&str] = &["users", "sessions", "api_keys", "api_calls", "response_chunks", "asks"];
const MAX_DOC: usize = 12 * 1024 * 1024;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/{name}/studio", get(open).put(save)).route("/{name}/studio/render", post(preview))
}
pub(super) fn kit_routes() -> Router<AppState> {
    Router::new().route("/api/page-studio", get(|| async { Json(KIT.clone()) }))
}

fn bad(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}
fn list<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}
fn on(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::as_bool).unwrap_or(false)
}

/// A table or column name: safe to put in SQL inside double quotes, and as a `:param`.
fn ident(n: &str) -> bool {
    !n.is_empty() && n.len() <= 60 && !n.as_bytes()[0].is_ascii_digit() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
fn table_name(n: &str) -> Result<&str, String> {
    let low = n.to_ascii_lowercase();
    if !ident(n) || low.starts_with('_') || low.starts_with("sqlite_") || RESERVED.contains(&low.as_str()) {
        return Err(format!("{n:?} cannot be used as a table here; use letters, digits and _"));
    }
    Ok(n)
}

// ── The document ────────────────────────────────────────────────────────────

fn section_id(s: &str) -> bool {
    (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}
fn new_id() -> String {
    let u = ulid::Ulid::new().to_string().to_lowercase();
    format!("s{}", &u[u.len() - 10..])
}
fn slug(t: &str) -> String {
    let mut out = String::new();
    for c in t.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() { out.push(c) } else if !out.ends_with('-') && !out.is_empty() { out.push('-') }
    }
    let out = out.trim_end_matches('-').chars().take(40).collect::<String>();
    if out.is_empty() { "page".into() } else { out }
}

/// Give every section an id and every page an address, and refuse what could
/// not be drawn. A worker may leave ids out; the ones it sends are kept.
fn settle(doc: &mut Value) -> Result<(), String> {
    let known: HashSet<&str> = list(&KIT, "sections").iter().map(|x| s(x, "type")).collect();
    let pages = doc.get_mut("pages").and_then(Value::as_array_mut).filter(|p| !p.is_empty()).ok_or("the page needs at least one entry in pages")?;
    let (mut ids, mut slugs) = (HashSet::new(), HashSet::new());
    for p in pages {
        let p = p.as_object_mut().ok_or("each page is an object")?;
        let title = p.get("title").and_then(Value::as_str).unwrap_or("Page").to_string();
        let base = slug(p.get("slug").and_then(Value::as_str).filter(|x| !x.trim().is_empty()).unwrap_or(&title));
        let mut at = base.clone();
        let mut n = 2;
        while !slugs.insert(at.clone()) {
            at = format!("{base}-{n}");
            n += 1;
        }
        p.insert("slug".into(), json!(at));
        p.insert("title".into(), json!(title));
        let secs = p.entry("sections").or_insert_with(|| json!([])).as_array_mut().ok_or("sections is a list")?;
        for sec in secs {
            let sec = sec.as_object_mut().ok_or("each section is an object")?;
            let kind = sec.get("type").and_then(Value::as_str).unwrap_or("").to_string();
            if !known.contains(kind.as_str()) {
                return Err(format!("no section type {kind:?}; there are: {}", list(&KIT, "sections").iter().map(|x| s(x, "type")).collect::<Vec<_>>().join(", ")));
            }
            let mut id = sec.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            if !section_id(&id) || ids.contains(&id) {
                id = new_id();
            }
            while !ids.insert(id.clone()) {
                id = new_id();
            }
            sec.insert("id".into(), json!(id));
            for k in ["props", "style"] {
                if !sec.get(k).is_some_and(Value::is_object) {
                    sec.insert(k.into(), json!({}));
                }
            }
        }
    }
    Ok(())
}

fn sections(doc: &Value) -> impl Iterator<Item = &Value> {
    list(doc, "pages").iter().flat_map(|p| list(p, "sections"))
}

// ── Data behind lists and forms ─────────────────────────────────────────────

fn tables(conn: &Connection) -> rusqlite::Result<Vec<(String, Vec<String>)>> {
    let names: Vec<String> = conn.prepare("SELECT name FROM sqlite_master WHERE type IN ('table','view') ORDER BY name")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    names.into_iter().filter(|n| table_name(n).is_ok()).map(|n| {
        let cols = conn.prepare("SELECT name FROM pragma_table_info(?1)")?.query_map([&n], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok((n, cols))
    }).collect()
}

/// The one statement a list section runs, or why it cannot.
fn list_sql(p: &Value, have: &[(String, Vec<String>)]) -> Result<String, String> {
    let t = s(p, "table");
    if t.is_empty() {
        return Err("choose the table this list shows".into());
    }
    let (_, cols) = have.iter().find(|(n, _)| n == table_name(t).unwrap_or("")).ok_or_else(|| format!("this app has no table {t:?}"))?;
    let col = |k: &str| -> Result<Option<&str>, String> {
        match s(p, k) {
            "" => Ok(None),
            c if ident(c) && cols.iter().any(|x| x == c) => Ok(Some(c)),
            c => Err(format!("the table {t} has no column {c:?}")),
        }
    };
    let mut shown = vec![];
    for (k, name) in [("map_title", "title"), ("map_text", "text"), ("map_note", "note"), ("map_image", "image"), ("map_link", "link")] {
        if let Some(c) = col(k)? {
            shown.push(format!("\"{c}\" AS {name}"));
        }
    }
    if shown.is_empty() {
        return Err("choose a column for the heading".into());
    }
    let order = col("order")?.map(|c| format!(" ORDER BY \"{c}\"{}", if on(p, "descending") { " DESC" } else { "" })).unwrap_or_default();
    let limit = p.get("limit").and_then(Value::as_i64).unwrap_or(50).clamp(1, 500);
    Ok(format!("SELECT {} FROM \"{t}\"{order} LIMIT {limit}", shown.join(", ")))
}

/// A form's columns, `(name, required)`.
fn form_fields(p: &Value) -> Result<Vec<(&str, bool)>, String> {
    let mut out: Vec<(&str, bool)> = vec![];
    for f in list(p, "items") {
        let n = s(f, "name");
        let low = n.to_ascii_lowercase();
        if !ident(n) || ["id", "created_at", "user_id", "user_email", "user_role"].contains(&low.as_str()) {
            return Err(format!("{n:?} cannot be a form's column; use letters, digits and _"));
        }
        if out.iter().any(|(o, _)| o.eq_ignore_ascii_case(n)) {
            return Err(format!("the form asks for {n} twice"));
        }
        out.push((n, on(f, "required")));
    }
    if out.is_empty() {
        return Err("add a field to the form".into());
    }
    Ok(out)
}

/// Adds one row. Nothing is added while a required answer is empty, whatever the page sent.
fn form_sql(p: &Value) -> Result<String, String> {
    let t = table_name(s(p, "table"))?;
    let f = form_fields(p)?;
    let join = |g: &dyn Fn(&str) -> String| f.iter().map(|(n, _)| g(n)).collect::<Vec<_>>().join(", ");
    let need: Vec<String> = f.iter().filter(|(_, r)| *r).map(|(n, _)| format!("trim(:{n}) <> ''")).collect();
    Ok(format!("INSERT INTO \"{t}\" ({}) SELECT {} WHERE {}", join(&|n| format!("\"{n}\"")), join(&|n| format!("substr(:{n}, 1, 5000)")), if need.is_empty() { "1".into() } else { need.join(" AND ") }))
}

/// Make the tables the forms keep answers in, and the columns they lack.
fn ensure_tables(conn: &Connection, doc: &Value) -> Result<(), String> {
    let e = |e: rusqlite::Error| e.to_string();
    for p in sections(doc).filter(|x| s(x, "type") == "form").map(|x| &x["props"]) {
        let (t, fields) = (table_name(s(p, "table"))?, form_fields(p)?);
        conn.execute_batch(&format!("CREATE TABLE IF NOT EXISTS \"{t}\" (id INTEGER PRIMARY KEY, created_at TEXT DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')))")).map_err(e)?;
        let have = tables(conn).map_err(e)?.into_iter().find(|(n, _)| n.eq_ignore_ascii_case(t)).map(|(_, c)| c).unwrap_or_default();
        for (n, _) in fields.iter().filter(|(n, _)| !have.iter().any(|h| h.eq_ignore_ascii_case(n))) {
            conn.execute_batch(&format!("ALTER TABLE \"{t}\" ADD COLUMN \"{n}\" TEXT")).map_err(e)?;
        }
    }
    Ok(())
}

/// A template's own rows, for a table the app does not have yet.
fn seed(conn: &Connection, template: &Value) -> Result<(), String> {
    let have = tables(conn).map_err(|e| e.to_string())?;
    for (t, rows) in template.get("tables").and_then(Value::as_object).into_iter().flatten() {
        if have.iter().any(|(n, _)| n == t) {
            continue;
        }
        let cols: Vec<&String> = rows.get(0).and_then(Value::as_object).map(|o| o.keys().collect()).unwrap_or_default();
        let q = |c: &dyn Fn(&str) -> String| cols.iter().map(|n| c(n)).collect::<Vec<_>>().join(", ");
        conn.execute_batch(&format!("CREATE TABLE \"{t}\" (id INTEGER PRIMARY KEY, {})", q(&|n| format!("\"{n}\" TEXT")))).map_err(|e| e.to_string())?;
        for r in rows.as_array().into_iter().flatten() {
            let vals: Vec<&str> = cols.iter().map(|c| s(r, c)).collect();
            conn.execute(&format!("INSERT INTO \"{t}\" ({}) VALUES ({})", q(&|n| format!("\"{n}\"")), q(&|_| "?".into())), rusqlite::params_from_iter(vals)).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

const OWN: &str = "/studio/";

/// The API routes the page needs, beside the ones the app already has.
fn sync_routes(dir: &Path, doc: &Value, have: &[(String, Vec<String>)]) -> Result<(), String> {
    let file = dir.join("routes.json");
    let mut cfg = match page_api::load_routes_pub(dir) {
        Some(c) => c,
        None if file.exists() => return Err("routes.json cannot be read; fix it before publishing, so its routes are not lost".into()),
        None => page_api::empty_config(),
    };
    let before = cfg.routes.len();
    // A policy someone put on a section's route is kept.
    let old: Vec<RouteSpec> = cfg.routes.iter().filter(|r| r.path.starts_with(OWN)).cloned().collect();
    cfg.routes.retain(|r| !r.path.starts_with(OWN));
    let mut made = 0;
    for sec in sections(doc) {
        let (id, p) = (s(sec, "id"), &sec["props"]);
        let (method, sql, what) = match s(sec, "type") {
            "collection" => ("GET", list_sql(p, have)?, format!("List on the page: {}", s(p, "table"))),
            "form" => ("POST", form_sql(p)?, format!("Form on the page: adds to {}", s(p, "table"))),
            _ => continue,
        };
        let path = format!("{OWN}{id}");
        let plugins = match old.iter().find(|r| r.path == path && r.method == method) {
            Some(r) => json!(r.plugins),
            None if method == "POST" => json!([{ "name": "rate-limiting", "config": { "minute": 10, "limit_by": "ip" } }]),
            None => json!([]),
        };
        let r = json!({ "method": method, "path": path, "description": what, "handler": "sql", "auth_required": false, "sql_template": sql, "plugins": plugins });
        cfg.routes.push(serde_json::from_value(r).map_err(|e| e.to_string())?);
        made += 1;
    }
    if before == 0 && made == 0 {
        return Ok(());
    }
    write(&file, &serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?)?;
    pages::refresh_api_guide(dir);
    Ok(())
}

/// Whole or not at all: a page is served from this file while it is written.
fn write(file: &Path, text: &str) -> Result<(), String> {
    let tmp = file.with_extension(format!("tmp-{}", ulid::Ulid::new()));
    std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, file)).map_err(|e| format!("could not write {}: {e}", file.display()))
}

// ── Rendering ───────────────────────────────────────────────────────────────

fn esc(t: &str) -> String {
    t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// Where a link may go. Anything that could run a script goes nowhere.
fn href(u: &str) -> String {
    let u = u.trim();
    let low = u.to_ascii_lowercase();
    let ok = u.is_empty() || ["https://", "http://", "mailto:", "tel:", "#", "/"].iter().any(|p| low.starts_with(p));
    match u {
        "" => "#".into(),
        _ if ok => esc(u),
        // example.com, typed without its https.
        _ if u.contains('.') && !u.contains([':', ' ', '"']) => format!("https://{}", esc(u)),
        _ => "#".into(),
    }
}
fn picture(u: &str) -> Option<String> {
    let u = u.trim();
    let low: String = u.chars().take(12).collect::<String>().to_ascii_lowercase();
    (low.starts_with("https://") || low.starts_with("http://") || low.starts_with("data:image/")).then(|| esc(u))
}

fn hex(c: &str) -> Option<[u32; 3]> {
    let h = c.trim().strip_prefix('#')?;
    let h = if h.len() == 3 { h.chars().flat_map(|c| [c, c]).collect() } else { h.to_string() };
    (h.len() == 6 && h.is_ascii()).then(|| [0, 2, 4].map(|i| u32::from_str_radix(&h[i..i + 2], 16).ok())).and_then(|a| Some([a[0]?, a[1]?, a[2]?]))
}
/// Black or white, whichever reads on this color.
fn reads_on(c: [u32; 3]) -> &'static str {
    let l = |v: u32| { let v = f64::from(v) / 255.0; if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) } };
    if 0.2126 * l(c[0]) + 0.7152 * l(c[1]) + 0.0722 * l(c[2]) > 0.179 { "#000000" } else { "#ffffff" }
}
fn font(k: &str) -> &'static str {
    match k {
        "serif" => "ui-serif,Georgia,Cambria,'Times New Roman',serif",
        "rounded" => "ui-rounded,'SF Pro Rounded','Arial Rounded MT Bold',Nunito,system-ui,sans-serif",
        "condensed" => "'Avenir Next Condensed','Helvetica Neue Condensed','Arial Narrow',system-ui,sans-serif",
        "mono" => "ui-monospace,Menlo,Consolas,monospace",
        _ => "system-ui,-apple-system,'Segoe UI',Roboto,sans-serif",
    }
}

struct Draw<'a> {
    edit: bool,
    have: &'a [(String, Vec<String>)],
    conn: Option<&'a Connection>,
}

impl Draw<'_> {
    /// Text the canvas can edit in place. `at` is where it is in the section's props.
    fn t(&self, tag: &str, cls: &str, at: &str, text: &str, hint: &str) -> String {
        if text.trim().is_empty() && !self.edit {
            return String::new();
        }
        let cls = if cls.is_empty() { String::new() } else { format!(" class=\"{cls}\"") };
        let edit = if self.edit { format!(" data-f=\"{}\" data-hint=\"{}\"", esc(at), esc(hint)) } else { String::new() };
        let text = esc(text);
        format!("<{tag}{cls}{edit}>{}</{tag}>", if tag == "h1" || tag == "h2" || tag == "h3" { text } else { text.replace('\n', "<br>") })
    }
    fn img(&self, src: &str, alt: &str) -> String {
        match picture(src) {
            Some(u) => format!("<img class=\"pic\" src=\"{u}\" alt=\"{}\" loading=\"lazy\">", esc(alt)),
            None if self.edit => "<div class=\"ph\">Add a picture</div>".into(),
            None => String::new(),
        }
    }
    fn button(&self, p: &Value, k: &str, cls: &str) -> String {
        if s(p, k).trim().is_empty() {
            return String::new();
        }
        let edit = if self.edit { format!(" data-f=\"{k}\"") } else { String::new() };
        format!("<a class=\"btn{cls}\" href=\"{}\"{edit}>{}</a>", href(s(p, &format!("{k}_link"))), esc(s(p, k)))
    }
    fn lead(&self, p: &Value, h: &str) -> String {
        let row = [self.button(p, "button", ""), self.button(p, "button2", " alt")].concat();
        let body = [
            if p.get("eyebrow").is_some() { self.t("p", "eyebrow", "eyebrow", s(p, "eyebrow"), "Small line") } else { String::new() },
            self.t(h, "", "title", s(p, "title"), "Heading"),
            if p.get("text").is_some() { self.t("p", "", "text", s(p, "text"), "Text") } else { String::new() },
            if row.is_empty() { row } else { format!("<div class=\"row\">{row}</div>") },
        ].concat();
        if body.is_empty() { body } else { format!("<div class=\"lead\">{body}</div>") }
    }
    fn grid(&self, p: &Value, cells: String) -> String {
        let n = s(p, "columns").parse::<u8>().unwrap_or(3).clamp(1, 4);
        format!("<div class=\"grid\" style=\"--n:{n}\">{cells}</div>")
    }

    fn body(&self, sec: &Value) -> String {
        let p = &sec["props"];
        let each = |f: &dyn Fn(usize, &Value) -> String| list(p, "items").iter().enumerate().map(|(i, x)| f(i, x)).collect::<String>();
        let item = |i: usize, x: &Value, tag: &str, cls: &str, k: &str, hint: &str| self.t(tag, cls, &format!("items.{i}.{k}"), s(x, k), hint);
        match s(sec, "type") {
            "hero" if s(p, "layout") == "split" => format!("<div class=\"two\">{}<div>{}</div></div>", self.lead(p, "h1"), self.img(s(p, "image"), s(p, "alt"))),
            "hero" => format!("<div class=\"hero-center\">{}</div>{}", self.lead(p, "h1"), if s(p, "image").is_empty() { String::new() } else { self.img(s(p, "image"), s(p, "alt")) }),
            "media" => format!("<div class=\"two{}\">{}<div>{}</div></div>", if s(p, "side") == "left" { " flip" } else { "" }, self.lead(p, "h2"), self.img(s(p, "image"), s(p, "alt"))),
            "cards" => self.lead(p, "h2") + &self.grid(p, each(&|i, x| {
                let inner = [if s(x, "image").is_empty() { String::new() } else { self.img(s(x, "image"), s(x, "title")) }, item(i, x, "h3", "", "title", "Heading"), item(i, x, "p", "", "text", "Text")].concat();
                if s(x, "link").is_empty() { format!("<div class=\"card\">{inner}</div>") } else { format!("<a class=\"card\" href=\"{}\">{inner}</a>", href(s(x, "link"))) }
            })),
            "gallery" => format!("{}<div class=\"gallery\">{}</div>", self.lead(p, "h2"), self.grid(p, each(&|_, x| self.img(s(x, "image"), s(x, "alt"))))),
            "stats" => {
                let n = list(p, "items").len().clamp(1, 4);
                format!("<div class=\"stats\"><div class=\"grid\" style=\"--n:{n}\">{}</div></div>", each(&|i, x| format!("<div class=\"stat\">{}{}</div>", item(i, x, "b", "", "value", "0"), item(i, x, "p", "", "label", "Label"))))
            }
            "quotes" => self.lead(p, "h2") + &self.grid(&json!({ "columns": list(p, "items").len().clamp(1, 3).to_string() }), each(&|i, x| format!("<figure class=\"card\" style=\"margin:0\">{}<figcaption class=\"who\">{}<div>{}{}</div></figcaption></figure>",
                item(i, x, "p", "", "text", "Quote"), picture(s(x, "image")).map(|u| format!("<img src=\"{u}\" alt=\"\">")).unwrap_or_default(), item(i, x, "b", "", "name", "Name"), item(i, x, "span", "", "role", "Role")))),
            "pricing" => self.lead(p, "h2") + &self.grid(&json!({ "columns": list(p, "items").len().clamp(1, 4).to_string() }), each(&|i, x| {
                let has: String = s(x, "features").lines().filter(|l| !l.trim().is_empty()).map(|l| format!("<li>{}</li>", esc(l.trim()))).collect();
                let button = if s(x, "button").is_empty() { String::new() } else { format!("<div class=\"row\"><a class=\"btn{}\" href=\"{}\">{}</a></div>", if on(x, "highlight") { "" } else { " alt" }, href(s(x, "button_link")), esc(s(x, "button"))) };
                let per = if s(x, "period").is_empty() { String::new() } else { format!(" <small>/ {}</small>", esc(s(x, "period"))) };
                format!("<div class=\"card{}\">{}<p class=\"price\">{}{per}</p><ul>{has}</ul>{button}</div>", if on(x, "highlight") { " up" } else { "" }, item(i, x, "h3", "", "name", "Plan"), esc(s(x, "price")))
            })),
            "faq" => format!("{}<div>{}</div>", self.lead(p, "h2"), each(&|i, x| if self.edit {
                format!("<details open><summary>{}</summary>{}</details>", item(i, x, "span", "", "title", "Question"), item(i, x, "p", "", "text", "Answer"))
            } else {
                format!("<details><summary>{}</summary><p>{}</p></details>", esc(s(x, "title")), esc(s(x, "text")).replace('\n', "<br>"))
            })),
            "collection" => self.lead(p, "h2") + &self.collection(s(sec, "id"), p),
            "form" => {
                // Its `button` is the one that sends, drawn with the fields.
                let mut head = p.clone();
                head["button"] = Value::Null;
                self.lead(&head, "h2") + &self.form(s(sec, "id"), p)
            }
            "embed" => s(p, "html").to_string(),
            "spacer" => format!("<div class=\"sp-{}\"></div>", match s(p, "size") { "s" => "s", "l" => "l", _ => "m" }),
            // text, cta
            _ => self.lead(p, "h2"),
        }
    }

    fn collection(&self, id: &str, p: &Value) -> String {
        let n = s(p, "columns").parse::<u8>().unwrap_or(3).clamp(1, 4);
        let sql = match list_sql(p, self.have) {
            Ok(q) => q,
            Err(why) => return format!("<div class=\"ph\" style=\"aspect-ratio:auto;padding:28px\">{}</div>", esc(&why)),
        };
        if !self.edit {
            return format!("<div class=\"grid\" style=\"--n:{n}\" data-rows=\"{id}\" data-sql=\"{}\" data-empty=\"{}\"></div>", esc(&sql), esc(s(p, "empty")));
        }
        // The canvas has no way to the app's data, so its rows are drawn here.
        let rows = self.conn.and_then(|c| {
            let mut st = c.prepare(&sql).ok()?;
            let names: Vec<String> = st.column_names().map(|c| c.to_string()).collect();
            let rows = st.query_map([], |r| {
                let mut o = Map::new();
                for (i, n) in names.iter().enumerate() {
                    let v = match r.get_ref(i)? {
                        rusqlite::types::ValueRef::Null => continue,
                        rusqlite::types::ValueRef::Integer(x) => x.to_string(),
                        rusqlite::types::ValueRef::Real(x) => x.to_string(),
                        rusqlite::types::ValueRef::Text(t) | rusqlite::types::ValueRef::Blob(t) => String::from_utf8_lossy(t).into_owned(),
                    };
                    o.insert(n.clone(), json!(v));
                }
                Ok(Value::Object(o))
            }).ok()?.filter_map(Result::ok).collect::<Vec<_>>();
            Some(rows)
        }).unwrap_or_default();
        let cells: String = rows.iter().map(|r| format!("<div class=\"card\">{}<div class=\"card-top\"><h3>{}</h3><b>{}</b></div><p>{}</p></div>",
            picture(s(r, "image")).map(|u| format!("<img class=\"pic\" src=\"{u}\" alt=\"\">")).unwrap_or_default(), esc(s(r, "title")), esc(s(r, "note")), esc(s(r, "text")))).collect();
        format!("<div class=\"grid\" style=\"--n:{n}\">{}</div>", if cells.is_empty() { format!("<p>{}</p>", esc(s(p, "empty"))) } else { cells })
    }

    fn form(&self, id: &str, p: &Value) -> String {
        let sql = match form_sql(p) {
            Ok(q) => q,
            Err(why) => return format!("<div class=\"ph\" style=\"aspect-ratio:auto;padding:28px\">{}</div>", esc(&why)),
        };
        let mut out = format!("<form data-form=\"{id}\" data-sql=\"{}\" data-thanks=\"{}\">", esc(&sql), esc(s(p, "thanks")));
        for (i, f) in list(p, "items").iter().enumerate() {
            let need = if on(f, "required") { " required" } else { "" };
            let name = esc(s(f, "name"));
            let input = match s(f, "kind") {
                "area" => format!("<textarea name=\"{name}\" rows=\"5\" maxlength=\"5000\"{need}></textarea>"),
                k => format!("<input type=\"{}\" name=\"{name}\" maxlength=\"5000\"{need}>", if ["email", "tel", "number", "date"].contains(&k) { k } else { "text" }),
            };
            out.push_str(&format!("<label>{}{input}</label>", self.t("span", "", &format!("items.{i}.label"), s(f, "label"), "Label")));
        }
        let button = if s(p, "button").is_empty() { "Send" } else { s(p, "button") };
        out.push_str(&format!("<button class=\"btn\" type=\"submit\">{}</button><p class=\"note\" role=\"status\"></p></form>", esc(button)));
        out
    }

    fn section(&self, sec: &Value) -> String {
        let st = &sec["style"];
        let one = |k: &str, of: &[&'static str]| of.iter().find(|x| **x == s(st, k)).copied();
        let mut cls: Vec<String> = vec![];
        if let Some(b) = one("background", &["surface", "accent", "dark", "image"]) { cls.push(format!("b-{b}")); }
        if let Some(x) = one("padding", &["s", "l", "none"]) { cls.push(format!("p-{x}")); }
        if let Some(x) = one("align", &["left", "center"]) { cls.push(format!("a-{x}")); }
        // A hidden section stays on the canvas, or nobody could show it again.
        if let Some(x) = one("hide", &["phone", "desktop"]).filter(|_| !self.edit) { cls.push(format!("h-{x}")); }
        let image = picture(s(st, "image")).filter(|_| s(st, "background") == "image")
            .map(|u| format!(" style=\"background-image:linear-gradient(rgb(0 0 0/.45),rgb(0 0 0/.45)),url('{}')\"", u.replace(['(', ')', '\\', '\n'], ""))).unwrap_or_default();
        let anchor = s(st, "anchor");
        let id = if anchor.trim().is_empty() { s(sec, "id").to_string() } else { slug(anchor) };
        let sid = if self.edit { format!(" data-sid=\"{}\"", s(sec, "id")) } else { String::new() };
        format!("<section id=\"{id}\" class=\"{}\"{image}{sid}><div class=\"w\">{}</div></section>\n", cls.join(" "), self.body(sec))
    }
}

/// The whole page. With `only`, the canvas: that page, editable.
fn render(doc: &Value, name: &str, have: &[(String, Vec<String>)], conn: Option<&Connection>, only: Option<&str>) -> String {
    let d = Draw { edit: only.is_some(), have, conn };
    let pages = list(doc, "pages");
    let (site, head, foot, theme) = (&doc["site"], &doc["header"], &doc["footer"], &doc["theme"]);
    let first = list(&KIT, "themes").first().cloned().unwrap_or_default();
    let color = |k: &str| hex(s(theme, k)).or_else(|| hex(s(&first, k))).unwrap_or([0; 3]);
    let css = |c: [u32; 3]| format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2]);
    let accent = color("accent");
    let vars = format!(":root{{--bg:{};--text:{};--accent:{a};--accent-was:{a};--on:{o};--on-was:{o};--surface:{};--radius:{}px;--heading:{};--body:{}}}",
        css(color("bg")), css(color("text")), css(color("surface")), s(theme, "radius").parse::<u8>().unwrap_or(8).min(40), font(s(theme, "heading")), font(s(theme, "body")), a = css(accent), o = reads_on(accent));
    let fallback = if s(head, "brand").is_empty() { name } else { s(head, "brand") };
    let title = if s(site, "title").is_empty() { fallback } else { s(site, "title") };
    let mut out = format!("<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<meta name=\"generator\" content=\"amux Studio\">\n<title>{}</title>\n", esc(title));
    for (k, v) in [("description", s(site, "description")), ("og:title", title), ("og:description", s(site, "description")), ("og:image", s(site, "image"))] {
        if !v.is_empty() {
            out.push_str(&format!("<meta {}=\"{k}\" content=\"{}\">\n", if k.starts_with("og:") { "property" } else { "name" }, esc(v)));
        }
    }
    out.push_str(&format!("<style>{vars}\n{CSS}{}</style></head><body>\n", if d.edit { EDIT_CSS } else { "" }));
    let sid = |x: &str| if d.edit { format!(" data-sid=\"{x}\"") } else { String::new() };
    if on(head, "show") {
        let links: String = pages.iter().filter(|_| pages.len() > 1).filter(|p| !on(p, "hidden")).map(|p| format!("<a href=\"#/{}\">{}</a>", esc(s(p, "slug")), esc(s(p, "title")))).collect();
        let nav = links + &d.button(head, "button", "");
        let logo = picture(s(head, "logo")).map(|u| format!("<img src=\"{u}\" alt=\"\">")).unwrap_or_default();
        out.push_str(&format!("<header class=\"top\"{}><div class=\"bar\"><a class=\"brand\" href=\"#/{}\">{logo}{}</a>{}<nav aria-label=\"Main\">{nav}</nav></div></header>\n",
            sid("_header"), esc(pages.first().map(|p| s(p, "slug")).unwrap_or("")), d.t("span", "", "brand", s(head, "brand"), "Name"), if nav.is_empty() { "" } else { "<button class=\"menu\" type=\"button\">Menu</button>" }));
    }
    out.push_str("<main>\n");
    for (i, p) in pages.iter().enumerate() {
        if only.is_some_and(|o| o != s(p, "slug")) {
            continue;
        }
        let body: String = list(p, "sections").iter().map(|x| d.section(x)).collect();
        out.push_str(&format!("<div data-page=\"{}\"{}>{body}</div>\n", esc(s(p, "slug")), if i > 0 && only.is_none() { " hidden" } else { "" }));
    }
    out.push_str("</main>\n");
    if on(foot, "show") {
        out.push_str(&format!("<footer{}><div class=\"w\">{}</div></footer>\n", sid("_footer"), d.t("p", "", "text", s(foot, "text"), "Footer text")));
    }
    out.push_str(&format!("<script>{}</script>\n</body></html>\n", if d.edit { EDIT_JS } else { RUN_JS }));
    out
}

// ── Routes ──────────────────────────────────────────────────────────────────

fn existing(name: &str) -> Result<PathBuf, Box<Response>> {
    let dir = pages::valid_name(name).then(|| pages::root().join(name)).ok_or_else(|| Box::new(bad(StatusCode::BAD_REQUEST, "invalid page name")))?;
    if !dir.join("index.html").is_file() {
        return Err(Box::new(bad(StatusCode::NOT_FOUND, format!("no page named {name}"))));
    }
    Ok(dir)
}

fn db(dir: &Path) -> Result<Connection, String> {
    let conn = Connection::open(dir.join("page.db")).map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(5)).map_err(|e| e.to_string())?;
    Ok(conn)
}

/// What is saved: `{rev, published_rev, rendered, doc}`. `None`: not a Studio
/// page. An unreadable file is an error, never "no page yet".
fn stored(dir: &Path) -> Result<Option<Value>, String> {
    let f = dir.join("studio.json");
    match std::fs::read_to_string(&f) {
        Ok(t) => serde_json::from_str(&t).map(Some).map_err(|e| format!("{} cannot be read: {e}", f.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{} cannot be read: {e}", f.display())),
    }
}
/// The page now is not what Studio last published: someone wrote its HTML.
fn by_hand(dir: &Path, saved: Option<&Value>) -> bool {
    let html = std::fs::read_to_string(dir.join("index.html")).unwrap_or_default();
    match saved.and_then(|v| v["rendered"].as_str()) {
        Some(h) => page_api::hash_key(&html) != h,
        None => !html.contains("Tell this page's worker what to build."),
    }
}

fn view(dir: &Path) -> Result<Value, String> {
    let saved = stored(dir)?;
    let have = tables(&db(dir)?).map_err(|e| e.to_string())?;
    let n = |k: &str| saved.as_ref().and_then(|v| v[k].as_i64()).unwrap_or(0);
    Ok(json!({ "exists": saved.is_some(), "doc": saved.as_ref().map(|v| v["doc"].clone()), "rev": n("rev"), "published_rev": n("published_rev"),
        "hand_edited": by_hand(dir, saved.as_ref()), "tables": have.into_iter().map(|(name, columns)| json!({ "name": name, "columns": columns })).collect::<Vec<_>>() }))
}

async fn blocking(f: impl FnOnce() -> Result<Value, (StatusCode, String)> + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err((c, e))) => bad(c, e),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}
const BROKEN: StatusCode = StatusCode::INTERNAL_SERVER_ERROR;
const WRONG: StatusCode = StatusCode::BAD_REQUEST;

async fn open(UrlPath(name): UrlPath<String>) -> Response {
    match existing(&name) {
        Ok(dir) => blocking(move || view(&dir).map_err(|e| (BROKEN, e))).await,
        Err(r) => *r,
    }
}

/// POST {doc, page}: the canvas for one page of an unsaved document, and that
/// document with its ids and addresses settled.
async fn preview(UrlPath(name): UrlPath<String>, Json(body): Json<Value>) -> Response {
    let dir = match existing(&name) {
        Ok(d) => d,
        Err(r) => return *r,
    };
    blocking(move || {
        let mut doc = body["doc"].clone();
        settle(&mut doc).map_err(|e| (WRONG, e))?;
        let conn = db(&dir).map_err(|e| (BROKEN, e))?;
        let have = tables(&conn).map_err(|e| (BROKEN, e.to_string()))?;
        let at = list(&doc, "pages").iter().map(|p| s(p, "slug")).find(|x| *x == s(&body, "page")).or_else(|| list(&doc, "pages").first().map(|p| s(p, "slug"))).unwrap_or("").to_string();
        let html = render(&doc, &name, &have, Some(&conn), Some(&at));
        Ok(json!({ "html": html, "page": at, "doc": doc }))
    }).await
}

/// PUT {doc | template, rev, publish, replace}. Without `publish` it is a draft:
/// the page people see does not change.
async fn save(UrlPath(name): UrlPath<String>, headers: axum::http::HeaderMap, Json(body): Json<Value>) -> Response {
    static ONE: Mutex<()> = Mutex::new(());
    let dir = match existing(&name) {
        Ok(d) => d,
        Err(r) => return *r,
    };
    let by = super::attribution::decider(&headers);
    blocking(move || {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        apply(&dir, &name, &body, &by)
    }).await
}

fn apply(dir: &Path, name: &str, body: &Value, by: &str) -> Result<Value, (StatusCode, String)> {
    let (broken, wrong) = (|e: String| (BROKEN, e), |e: String| (WRONG, e));
    let saved = stored(dir).map_err(broken)?;
    let (publish, replace) = (on(body, "publish"), on(body, "replace"));
    let rev = saved.as_ref().and_then(|v| v["rev"].as_i64()).unwrap_or(0);
    let conflict = |why: &str| {
        tracing::info!(target: "amux::pages", page = %name, by, rev, sent = ?body["rev"], measured = true, n_considered = 1, verdict = "page_studio_conflict", why, "a Studio save was refused");
        Err((StatusCode::CONFLICT, why.to_string()))
    };
    if !replace && body["rev"].as_i64().unwrap_or(0) != rev {
        return conflict("someone else changed this page since it was opened. Open it again to see their version");
    }
    if publish && !replace && by_hand(dir, saved.as_ref()) {
        return conflict("this page's HTML was written by hand. Publishing replaces it; the current one is kept in Versions");
    }
    let conn = db(dir).map_err(broken)?;
    let mut doc = match body["template"].as_str() {
        Some(id) => {
            let t = list(&KIT, "templates").iter().find(|t| s(t, "id") == id).ok_or_else(|| wrong(format!("no template {id:?}")))?;
            seed(&conn, t).map_err(broken)?;
            t["doc"].clone()
        }
        None => body["doc"].clone(),
    };
    settle(&mut doc).map_err(wrong)?;
    if serde_json::to_string(&doc).map_or(0, |t| t.len()) > MAX_DOC {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "the page is over 12 MB; use fewer or smaller pictures".into()));
    }
    let mut keep = json!({ "rev": rev + 1, "published_rev": saved.as_ref().map(|v| v["published_rev"].clone()).unwrap_or(json!(0)), "rendered": saved.as_ref().map(|v| v["rendered"].clone()).unwrap_or(Value::Null) });
    if publish {
        // Everything that can say no comes before anything is written.
        for p in sections(&doc).filter(|x| s(x, "type") == "form").map(|x| &x["props"]) {
            form_sql(p).map_err(wrong)?;
        }
        pages::take_snapshot(dir, "before-publish").map_err(broken)?;
        ensure_tables(&conn, &doc).map_err(wrong)?;
        let have = tables(&conn).map_err(|e| broken(e.to_string()))?;
        sync_routes(dir, &doc, &have).map_err(wrong)?;
        super::page_gateway::clear_cache(name);
        let html = render(&doc, name, &have, None, None);
        write(&dir.join("index.html"), &html).map_err(broken)?;
        keep["published_rev"] = json!(rev + 1);
        keep["rendered"] = json!(page_api::hash_key(&html));
    }
    keep["doc"] = doc;
    write(&dir.join("studio.json"), &serde_json::to_string_pretty(&keep).unwrap_or_default()).map_err(broken)?;
    tracing::info!(target: "amux::pages", page = %name, by, rev = rev + 1, publish, sections = sections(&keep["doc"]).count(), measured = true, n_considered = 1, verdict = "page_studio_saved", "a Studio page was saved");
    view(dir).map_err(broken)
}

/// What the page's worker is told about it (`pages.rs` contract).
pub(super) fn contract(name: &str) -> String {
    format!("## Studio\n\n\
The page can be made of sections instead of written by hand; the owner edits it the same way in\n\
Apps > Design. `GET $AMUX_URL/api/page-studio` lists the section types, their fields, themes and\n\
templates. `GET $AMUX_URL/api/pages/{name}/studio` returns `{{doc, rev}}`; change `doc` and send\n\
`PUT` to the same address with `{{doc, rev, publish: true}}`. Without `publish` it is a draft. If\n\
`exists` is true and `hand_edited` is false, change the page this way and leave `index.html`\n\
alone: publishing writes it. Lists and forms get their tables and API routes from publishing.\n\n")
}

#[cfg(test)]
#[path = "page_studio_tests.rs"]
mod tests;
