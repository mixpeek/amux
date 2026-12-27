//! The `view`, `resources` and `factories` stanzas of the environment YAML, and the export that
//! writes the whole environment back as YAML (owner, 2026-12-16: "All of this should be
//! configurable (the view + resources, usage, etc.) via yaml").
//!
//! ```yaml
//! view:
//!   level: results             # results | builder | everything; or say home and tabs yourself
//!   people:                    # who sees another level, by email or name
//!     sam@example.com: builder
//!   home: sessions             # a tab id, or "app: Acme Property" to open one app
//!   tabs: [sessions, pages]    # the bar, or `all`
//!   theme: amux-light
//!   dark_mode: false           # false removes dark mode for everyone on this server
//!   name: Acme Property         # the sign-in page and the browser tab
//!   tagline: Property operations
//!   color: "#b93f2c"
//! resources:
//!   worker_model: sonnet       # for workers and factories this YAML makes without a model
//!   helper_model: haiku
//!   card_max_usd: 5
//!   boxes_usd_per_day: 20
//! factories:
//!   - name: Close and reconciliation
//!     template: close          # GET /api/env/factory-templates
//!     rhythm: weekly           # nightly | weekdays | weekly | monthly | on request
//!     samples: true            # put the template's sample files in sources/
//!   - name: Unit turnover      # an outcome over workers and apps that already exist
//!     about: Every empty unit, from move-out to sign-off
//!     workers: [unit-turnover]
//!     apps: [Acme Property]
//!     results: ~/files/Reports
//!     reads: ~/files/Exports
//! ```
//!
//! It adds no new store. The view is the prefs the dashboard already reads, resources are keys in
//! the global scope file the Scope tab edits, and a factory is made through the same calls the
//! Factories view makes, so a factory from YAML and one from a click are the same thing.
//!
//! Verdicts: env_view_applied, env_resource_set, env_factory_created, env_factory_failed.

use super::AppState;
use crate::db::WriteOutcome;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub(crate) const TEMPLATES: &str = include_str!("factory_templates.json");

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewSpec {
    /// How much to show: results, builder or everything.
    pub level: Option<String>,
    /// A level per person (their email, or the name they go by here).
    #[serde(default)]
    pub people: std::collections::BTreeMap<String, String>,
    pub home: Option<String>,
    /// A list of tab ids, or the word `all`.
    pub tabs: Option<Value>,
    pub theme: Option<String>,
    pub dark_mode: Option<bool>,
    pub name: Option<String>,
    pub tagline: Option<String>,
    pub color: Option<String>,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResourceSpec {
    pub worker_model: Option<String>,
    pub helper_model: Option<String>,
    pub card_max_usd: Option<f64>,
    pub boxes_usd_per_day: Option<f64>,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct FactorySpec {
    pub name: String,
    #[serde(default)]
    pub template: String,
    pub rhythm: Option<String>,
    /// `hold` (wait for an OK) or `never`.
    pub approvals: Option<String>,
    pub sources: Option<String>,
    pub brief: Option<String>,
    pub model: Option<String>,
    #[serde(default)]
    pub samples: bool,
    /// One line on the outcome, for a factory over workers that already exist.
    pub about: Option<String>,
    /// How its result is checked, in a few words a person reads on its page.
    pub checks: Option<String>,
    /// Existing workers that do it, the one a person talks to first. None is created.
    #[serde(default)]
    pub workers: Vec<String>,
    /// Apps it made or uses, by name.
    #[serde(default)]
    pub apps: Vec<String>,
    /// Existing folders it writes to and reads, in place of its own outputs/ and sources/.
    pub results: Option<String>,
    pub reads: Option<String>,
}

/// The three layers (owner, 2026-12-16): someone who wants outcomes, someone who tweaks the parts,
/// and whoever runs the whole thing. (level, home, tabs); no tabs is every tab.
const LEVELS: &[(&str, &str, &[&str])] = &[
    ("results", "sessions", &["sessions", "board", "files"]),
    ("builder", "sessions", &["sessions", "board", "pages", "files", "scheduler", "messages"]),
    ("everything", "", &[]),
];

/// The personal prefs a level is.
fn level_prefs(level: &str) -> Result<Vec<(&'static str, String)>, String> {
    let (_, home, tabs) = LEVELS.iter().find(|l| l.0.eq_ignore_ascii_case(level.trim()))
        .ok_or_else(|| format!("view.level: \"{level}\" is not results, builder or everything"))?;
    let mut out = vec![("view_home", home.to_string()), ("home", if tabs.is_empty() { "fleet" } else { "intent" }.to_string())];
    if !tabs.is_empty() { out.push(("tabs_shown", json!(tabs).to_string())); }
    Ok(out)
}

/// Everyone's level, as the prefs it is for each of them. Err names whoever cannot be found.
fn people_prefs(state: &AppState, people: &std::collections::BTreeMap<String, String>) -> Result<Vec<(String, String)>, String> {
    let mut out = vec![];
    for (who, level) in people {
        let email: Option<String> = state.store.read().ok().and_then(|c| c.query_row(
            "SELECT email FROM org_members WHERE lower(email)=lower(?1) OR lower(name)=lower(?1) LIMIT 1", [who.trim()], |r| r.get(0)).ok());
        // An email that has not joined yet is kept for the day it does.
        let email = email.or_else(|| who.contains('@').then(|| who.trim().to_lowercase()))
            .ok_or_else(|| format!("view.people: nobody here is called \"{who}\"; use their email"))?;
        for (k, v) in level_prefs(level).map_err(|e| e.replace("view.level", &format!("view.people {who}")))? {
            out.push((super::prefs::personal_key(k, &format!("member:{email}")), v));
        }
    }
    Ok(out)
}

/// rhythm id -> (label, schedule expression). The Factories view's list (app.js FACTORY_RHYTHMS).
const RHYTHMS: &[(&str, &str, &str)] = &[
    ("nightly", "every night", "daily at 2am"),
    ("weekdays", "every weekday morning", "every weekday at 7am"),
    ("weekly", "every Monday morning", "weekly on Monday at 7am"),
    ("monthly", "first of the month", "monthly on 1 at 7am"),
    ("on request", "only when I ask", ""),
];

fn tab_id(s: &str) -> Option<String> {
    let t = s.trim().to_ascii_lowercase();
    // The names people see, and the ids the dashboard uses for them.
    // Factories and Outputs are no longer tabs (owner, 2026-12-26): a YAML that names one still
    // applies, on the tab that stands for it (app.js _tabOfView).
    let t = match t.as_str() {
        "apps" => "pages",
        "workers" | "factories" => "sessions",
        "outputs" | "artifacts" => "files",
        "chat" | "intent" => "home",
        x => x,
    }.to_string();
    (!t.is_empty() && t.len() <= 32 && t.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')).then_some(t)
}

/// Whether the dashboard has this tab: a typo is named, rather than opening nothing.
fn tab_exists(id: &str) -> bool {
    static HTML: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let html = HTML.get_or_init(|| amux_dashboard::asset("index.html").map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default());
    html.is_empty() || (!["everything", "customizer-menu"].contains(&id) && html.contains(&format!("id=\"tab-{id}\"")))
}

/// The prefs a view is. Err names the field that cannot be used.
pub(crate) fn view_prefs(v: &ViewSpec) -> Result<Vec<(&'static str, String)>, String> {
    let mut out = match v.level.as_deref() { Some(l) => level_prefs(l)?, None => vec![] };
    if v.home.is_some() { out.retain(|p| p.0 != "view_home"); }
    if v.tabs.is_some() { out.retain(|p| !["home", "tabs_shown"].contains(&p.0)); }
    if let Some(h) = v.home.as_deref() {
        let home = match h.trim().strip_prefix("app:") {
            Some(title) if !title.trim().is_empty() => format!("app:{}", title.trim()),
            _ => tab_id(h).filter(|t| tab_exists(t)).ok_or_else(|| format!("view.home: \"{h}\" is not a tab or \"app: <name>\""))?,
        };
        out.push(("view_home", home));
    }
    match v.tabs.as_ref() {
        None => {}
        Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("all") => out.push(("home", "fleet".into())),
        Some(Value::Array(a)) => {
            let mut ids = a.iter().map(|x| x.as_str().and_then(tab_id).filter(|t| tab_exists(t))
                .ok_or_else(|| format!("view.tabs: {x} is not a tab's name, such as workers or files"))).collect::<Result<Vec<_>, _>>()?;
            let mut seen = std::collections::HashSet::new();
            ids.retain(|t| seen.insert(t.clone()));
            if ids.is_empty() { return Err("view.tabs: name at least one tab, or the word all".into()); }
            out.push(("home", "intent".into()));
            out.push(("tabs_shown", json!(ids).to_string()));
        }
        Some(_) => return Err("view.tabs is a list of tab names, or the word all".into()),
    }
    let light_only = v.dark_mode == Some(false);
    if let Some(d) = v.dark_mode {
        out.push(("view_dark_mode", if d { "on" } else { "off" }.into()));
    }
    match v.theme.as_deref().map(str::trim) {
        Some("amux-dark" | "dark") if light_only => return Err("view.theme is dark but view.dark_mode is false".into()),
        Some(t) if !t.is_empty() => out.push(("ui_theme", match t { "light" => "amux-light", "dark" => "amux-dark", x => x }.into())),
        _ if light_only => out.push(("ui_theme", "amux-light".into())),
        _ => {}
    }
    if let Some(c) = v.color.as_deref() {
        let hex = c.trim().strip_prefix('#').unwrap_or("");
        if !(hex.len() == 6 && hex.chars().all(|x| x.is_ascii_hexdigit())) {
            return Err(format!("view.color: \"{c}\" is not a color like #b93f2c"));
        }
        out.push(("brand_color", c.trim().into()));
    }
    for (k, s) in [("brand_name", &v.name), ("brand_tagline", &v.tagline)] {
        if let Some(s) = s { out.push((k, s.trim().chars().take(80).collect())); }
    }
    Ok(out)
}

/// The global scope keys a resource is, as (friendly name, key, value).
pub(crate) fn resource_keys(r: &ResourceSpec) -> Result<Vec<(&'static str, &'static str, String)>, String> {
    let mut out = vec![];
    let model = |name: &'static str, m: &str| -> Result<String, String> {
        let m = m.trim();
        (!m.is_empty() && m.len() <= 80 && m.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:/[]".contains(c)))
            .then(|| m.to_string()).ok_or_else(|| format!("resources.{name}: \"{m}\" is not a model name"))
    };
    if let Some(m) = &r.worker_model { out.push(("worker_model", "AMUX_WORKER_MODEL_DEFAULT", model("worker_model", m)?)); }
    if let Some(m) = &r.helper_model { out.push(("helper_model", "AMUX_HELPER_MODEL", model("helper_model", m)?)); }
    for (name, key, v) in [("card_max_usd", "AMUX_CARD_MAX_USD", r.card_max_usd), ("boxes_usd_per_day", "AMUX_BOX_FLEET_USD_DAY_MAX", r.boxes_usd_per_day)] {
        if let Some(v) = v {
            if !(v.is_finite() && (0.0..=100_000.0).contains(&v)) { return Err(format!("resources.{name} needs an amount in dollars, 0 or more")); }
            out.push((name, key, v.to_string()));
        }
    }
    Ok(out)
}

fn global_env(home: &Path) -> PathBuf { home.join("amux.env") }

fn env_line(home: &Path, key: &str) -> Option<String> {
    crate::config::parse_env_file(&global_env(home)).get(key).cloned().filter(|v| !v.is_empty())
}

/// Set keys in the global scope file, every other line kept as it is.
fn set_global(home: &Path, pairs: &[(&'static str, &'static str, String)]) -> std::io::Result<()> {
    let p = global_env(home);
    let old = std::fs::read_to_string(&p).unwrap_or_default();
    let mut lines: Vec<String> = old.lines().filter(|l| !pairs.iter().any(|(_, k, _)| l.trim_start().starts_with(&format!("{k}=")))).map(String::from).collect();
    lines.extend(pairs.iter().map(|(_, k, v)| format!("{k}={v}")));
    let tmp = p.with_extension("env.tmp");
    std::fs::write(&tmp, lines.join("\n") + "\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, &p)
}

fn prefs(state: &AppState) -> std::collections::HashMap<String, String> {
    let Ok(c) = state.store.read() else { return Default::default() };
    let Ok(mut st) = c.prepare("SELECT key, value FROM prefs") else { return Default::default() };
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map(|rows| rows.flatten().collect()).unwrap_or_default()
}

fn action(now: Option<&String>, want: &str) -> &'static str {
    match now { Some(v) if v == want => "unchanged", Some(_) => "update", None => "create" }
}

/// What the three stanzas would change, and any field that cannot be used. Writes nothing.
pub(crate) fn plan(state: &AppState, home: &Path, view: Option<&ViewSpec>, res: Option<&ResourceSpec>, factories: &[FactorySpec]) -> Vec<Value> {
    let mut out = vec![];
    let have = prefs(state);
    match view.map(view_prefs) {
        Some(Ok(p)) => out.extend(p.iter().map(|(k, v)| json!({"kind": "view", "name": k, "value": v, "action": action(have.get(*k), v)}))),
        Some(Err(e)) => out.push(json!({"kind": "view", "action": "error", "detail": e})),
        None => {}
    }
    if let Some(v) = view {
        match people_prefs(state, &v.people) {
            Ok(p) => out.extend(p.iter().map(|(k, v)| json!({"kind": "view", "name": k, "value": v, "action": action(have.get(k), v)}))),
            Err(e) => out.push(json!({"kind": "view", "action": "error", "detail": e})),
        }
    }
    match res.map(resource_keys) {
        Some(Ok(p)) => out.extend(p.iter().map(|(n, k, v)| json!({"kind": "resource", "name": n, "key": k, "value": v, "action": action(env_line(home, k).as_ref(), v)}))),
        Some(Err(e)) => out.push(json!({"kind": "resource", "action": "error", "detail": e})),
        None => {}
    }
    let made = read_factories();
    for f in factories {
        out.push(match check_factory(f) {
            Err(e) => json!({"kind": "factory", "name": f.name, "action": "error", "detail": e}),
            Ok(_) if find_factory(&made, f).is_some() => json!({"kind": "factory", "name": f.name,
                "action": if find_factory(&made, f).and_then(|(_, m)| changed_record(m, f)).is_some() { "update" } else { "unchanged" }}),
            Ok(_) => json!({"kind": "factory", "name": f.name, "action": "create"}),
        });
    }
    out
}

pub(crate) fn templates() -> Vec<Value> {
    serde_json::from_str::<Value>(TEMPLATES).ok().and_then(|v| v["templates"].as_array().cloned()).unwrap_or_default()
}

/// The template a factory starts from (Null when it brings its own brief).
fn check_factory(f: &FactorySpec) -> Result<Value, String> {
    if slug(&f.name).is_empty() { return Err("a factory needs a name".into()); }
    if let Some(r) = f.rhythm.as_deref() {
        if !RHYTHMS.iter().any(|(id, _, _)| *id == r) {
            return Err(format!("rhythm \"{r}\" is not one of: {}", RHYTHMS.iter().map(|r| r.0).collect::<Vec<_>>().join(", ")));
        }
    }
    if let Some(a) = f.approvals.as_deref() {
        if !matches!(a, "hold" | "never") { return Err("approvals is hold or never".into()); }
    }
    for (what, p) in [("results", &f.results), ("reads", &f.reads)] {
        if let Some(p) = p { folder(p).map_err(|e| format!("{what}: {e}"))?; }
    }
    for w in &f.workers {
        if w.is_empty() || !w.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)) || !crate::config::amux_home().join("sessions").join(format!("{w}.env")).exists() {
            return Err(format!("no worker here is called \"{w}\""));
        }
    }
    if f.template.is_empty() && !f.workers.is_empty() { return Ok(Value::Null); }
    if f.template.is_empty() {
        return if f.brief.as_deref().is_some_and(|b| !b.trim().is_empty()) { Ok(Value::Null) } else { Err("a factory needs a template, or a brief that says what it does".into()) };
    }
    templates().into_iter().find(|t| t["id"] == json!(f.template)).ok_or_else(|| format!("no template \"{}\"; GET /api/env/factory-templates lists them", f.template))
}

fn factory_root() -> PathBuf { PathBuf::from(std::env::var("HOME").unwrap_or_default()).join("factories") }

fn read_factories() -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = std::fs::read_dir(factory_root()).map(|rd| rd.flatten().filter_map(|e| {
        let v: Value = serde_json::from_str(&std::fs::read_to_string(e.path().join("factory.json")).ok()?).ok()?;
        v["name"].as_str()?;
        Some((e.file_name().to_string_lossy().into_owned(), v))
    }).collect()).unwrap_or_default();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}
fn find_factory<'a>(made: &'a [(String, Value)], f: &FactorySpec) -> Option<&'a (String, Value)> {
    made.iter().find(|(_, m)| m["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(f.name.trim())))
}

/// A folder a factory may point at: one that exists, inside this home.
fn folder(p: &str) -> Result<PathBuf, String> {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let path = match p.trim().strip_prefix("~/") { Some(r) => home.join(r), None => PathBuf::from(p.trim()) };
    let real = path.canonicalize().map_err(|_| format!("\"{p}\" is not a folder here"))?;
    let inside = home.canonicalize().is_ok_and(|h| real.starts_with(h));
    if real.is_dir() && inside { Ok(real) } else { Err(format!("\"{p}\" is not a folder in this home")) }
}

/// What the YAML says about a factory's parts, as its record keeps them.
fn parts(f: &FactorySpec) -> Vec<(&'static str, Value)> {
    let mut out = vec![];
    if let Some(a) = &f.about { out.push(("about", json!(a.trim()))); }
    if let Some(s) = &f.sources { out.push(("sources", json!(s.trim()))); }
    if let Some(c) = &f.checks { out.push(("checks", json!(c.trim()))); }
    if !f.workers.is_empty() { out.push(("workers", json!(f.workers))); out.push(("lead", json!(f.workers[0]))); }
    if !f.apps.is_empty() { out.push(("apps", json!(f.apps))); }
    for (k, p) in [("results", &f.results), ("reads", &f.reads)] {
        if let Some(d) = p.as_deref().and_then(|p| folder(p).ok()) { out.push((k, json!(d))); }
    }
    out
}

/// The record with the YAML's parts in it, when that differs.
fn changed_record(meta: &Value, f: &FactorySpec) -> Option<Value> {
    let mut m = meta.clone();
    for (k, v) in parts(f) { m[k] = v; }
    (m != *meta).then_some(m)
}

fn write_record(id: &str, meta: &Value) -> Result<(), String> {
    let p = factory_root().join(id).join("factory.json");
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(meta).unwrap_or_default() + "\n").and_then(|_| std::fs::rename(&tmp, &p)).map_err(|e| e.to_string())
}

fn slug(s: &str) -> String {
    let mut o = String::new();
    for c in s.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() { o.push(c) } else if !o.ends_with('-') { o.push('-') }
    }
    o.trim_matches('-').chars().take(40).collect::<String>().trim_matches('-').to_string()
}

/// A part of the YAML that was not applied, and why: in the answer and in the log.
fn unused(kind: &str, why: &str) -> Value {
    tracing::warn!(kind, error = %why, measured = true, n_considered = 1, verdict = "env_stanza_unused", "a part of the YAML could not be used");
    json!({"kind": kind, "error": why})
}

/// Write the three stanzas. `ident` is the caller's own identity headers: a factory is made through
/// the API as whoever applied the YAML, with no more reach than they have.
pub(crate) async fn apply(state: &AppState, home: &Path, ident: &[(String, String)], view: Option<&ViewSpec>, res: Option<&ResourceSpec>, factories: &[FactorySpec]) -> Vec<Value> {
    let mut errors = vec![];
    // What cannot be used is said here too, not only by a dry run: an apply that skipped someone's
    // level in silence read as done (land review F2).
    let people = match view.map(|v| people_prefs(state, &v.people)) {
        Some(Ok(p)) => p,
        Some(Err(e)) => { errors.push(unused("view", &e)); vec![] }
        None => vec![],
    };
    if let Some(Err(e)) = view.map(view_prefs) { errors.push(unused("view", &e)); }
    if let Some(Err(e)) = res.map(resource_keys) { errors.push(unused("resource", &e)); }
    if let Some(Ok(pairs)) = view.map(view_prefs) {
        let mut pairs: Vec<(String, String)> = pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        pairs.extend(people);
        let n = pairs.len();
        let r = state.store.write_async(move |c| {
            for (k, v) in &pairs {
                c.execute("INSERT INTO prefs (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", rusqlite::params![k, v])?;
            }
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).await;
        match r {
            Ok(_) => tracing::info!(measured = true, n_considered = n, verdict = "env_view_applied", "the view was set from YAML"),
            Err(e) => errors.push(json!({"kind": "view", "error": e.to_string()})),
        }
    }
    if let Some(Ok(pairs)) = res.map(resource_keys) {
        match set_global(home, &pairs) {
            Ok(()) => tracing::info!(measured = true, n_considered = pairs.len(), verdict = "env_resource_set", "resources were set from YAML"),
            Err(e) => errors.push(json!({"kind": "resource", "error": e.to_string()})),
        }
    }
    for f in factories {
        let Ok(t) = check_factory(f) else { continue };
        if let Some((id, meta)) = find_factory(&read_factories(), f) {
            if let Some(m) = changed_record(meta, f) {
                match write_record(id, &m) {
                    Ok(()) => tracing::info!(factory = %id, measured = true, n_considered = 1, verdict = "env_factory_updated", "a factory's parts were set from YAML"),
                    Err(e) => errors.push(json!({"kind": "factory", "name": f.name, "error": e})),
                }
            }
            continue;
        }
        match make_factory(home, ident, f, &t).await {
            Ok(id) => tracing::info!(factory = %id, measured = true, n_considered = 1, verdict = "env_factory_created", "a factory was made from YAML"),
            Err(e) => {
                tracing::warn!(factory = %f.name, error = %e, measured = true, n_considered = 1, verdict = "env_factory_failed", "a factory from YAML could not be made");
                errors.push(json!({"kind": "factory", "name": f.name, "error": e}));
            }
        }
    }
    errors
}

/// What one setup step made, so a later step's failure can take it back.
#[derive(Default)]
struct Made { lead: Option<String>, schedule: Option<String> }

/// Make a factory, or leave nothing: a step that fails part way takes back the worker, the schedule
/// and the folder made so far. Without that a worker ran on with no factory, and the next apply
/// made a second one under a new name (land review F1).
async fn make_factory(home: &Path, ident: &[(String, String)], f: &FactorySpec, t: &Value) -> Result<String, String> {
    let base = slug(f.name.trim());
    let id = (1..100).map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") })
        .find(|i| !factory_root().join(i).exists() && !home.join("sessions").join(format!("{i}-lead.env")).exists())
        .ok_or("no free folder name")?;
    let mut made = Made::default();
    let Err(why) = build_factory(home, ident, f, t, &id, &mut made).await else { return Ok(id) };
    let mut left = vec![];
    for p in undo_paths(&made) {
        let (st, r) = super::discover::local(ident, "DELETE", &p, None).await;
        if !(200..300).contains(&st) { left.push(format!("{p}: {st} {}", r["error"].as_str().unwrap_or(""))); }
    }
    // The folder is this call's own: the name was free when it began.
    if let Err(e) = std::fs::remove_dir_all(factory_root().join(&id)) {
        if e.kind() != std::io::ErrorKind::NotFound { left.push(format!("folder: {e}")); }
    }
    tracing::warn!(factory = %id, error = %why, left = ?left, measured = true, n_considered = 1, verdict = "env_factory_undone", "a factory's setup failed part way; what it had made was removed");
    Err(if left.is_empty() { why } else { format!("{why}. Still there, remove by hand: {}", left.join("; ")) })
}

/// The schedule first, so it cannot fire at a worker that is going.
fn undo_paths(m: &Made) -> Vec<String> {
    m.schedule.iter().map(|s| format!("/api/schedules/{s}")).chain(m.lead.iter().map(|l| format!("/api/sessions/{l}"))).collect()
}

async fn build_factory(home: &Path, ident: &[(String, String)], f: &FactorySpec, t: &Value, id: &str, made: &mut Made) -> Result<(), String> {
    let call = |m: &'static str, p: String, b: Value| async move {
        let (st, r) = super::discover::local(ident, m, &p, Some(b)).await;
        if (200..300).contains(&st) { Ok(r) } else { Err(format!("{m} {p}: {} {}", st, r["error"].as_str().unwrap_or(""))) }
    };
    let name = f.name.trim().to_string();
    let dir = factory_root().join(id);
    for d in ["outputs", "sources"] { std::fs::create_dir_all(dir.join(d)).map_err(|e| e.to_string())?; }
    if f.samples {
        for (file, text) in t["samples"].as_object().into_iter().flatten() {
            std::fs::write(dir.join("sources").join(file), text.as_str().unwrap_or("")).map_err(|e| e.to_string())?;
        }
    }
    // An outcome over workers that already exist: its record names them, and nothing is started.
    if !f.workers.is_empty() {
        let mut meta = json!({"name": name, "template": f.template, "approvals": if f.approvals.as_deref() == Some("never") { "never" } else { "hold" }, "schedule": null,
            "created": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)});
        for (k, v) in parts(f) { meta[k] = v; }
        return write_record(id, &meta);
    }
    let lead = format!("{id}-lead");
    let pitch = t["pitch"].as_str().unwrap_or("").to_string();
    let brief = f.brief.clone().unwrap_or_else(|| t["brief"].as_str().unwrap_or("").to_string());
    let shown = format!("~/factories/{id}");
    let rhythm = f.rhythm.as_deref().or(t["rhythm"].as_str()).unwrap_or("on request").to_string();
    let (_, label, expr) = *RHYTHMS.iter().find(|r| r.0 == rhythm).unwrap_or(&RHYTHMS[4]);
    let model = f.model.clone().or_else(|| env_line(home, "AMUX_WORKER_MODEL_DEFAULT")).unwrap_or_default();
    let never = f.approvals.as_deref() == Some("never");
    let prompt = format!("{brief} Your folder is {shown}.{} Start by reading sources/ and saying in one line what you need.",
        if never { " Send no message to anyone outside the company, not even a draft." } else { "" });
    call("POST", "/api/sessions".into(), json!({"name": lead, "dir": dir, "desc": format!("{name}: {pitch}"), "creator": format!("factory:{id}"), "model": model, "prompt": prompt})).await?;
    made.lead = Some(lead.clone());
    call("PATCH", format!("/api/sessions/{lead}/config"), json!({"board_enabled": true, "reason": format!("factory {id}: its Needs you lives on this board")})).await?;
    let mut schedule = Value::Null;
    if !expr.is_empty() {
        let (d, mark) = (format!("$HOME/factories/{id}"), format!("$HOME/factories/{id}/.last-run"));
        let r = call("POST", "/api/schedules".into(), json!({"title": format!("{name}: {label}"), "session": lead, "kind": "tmux", "schedule_expr": expr,
            "when": format!("[ ! -e \"{mark}\" ] || [ -n \"$(find \"{d}/sources\" -type f -newer \"{mark}\" 2>/dev/null | head -1)\" ]"),
            "command": format!("Run the {name} rebuild now: read sources/, write to outputs/, file a needsyou card for anything that needs me, then touch {shown}/.last-run.")})).await?;
        made.schedule = r["id"].as_str().or(r["schedule"]["id"].as_str()).map(String::from);
        schedule = json!(made.schedule);
    }
    let mut meta = json!({"name": name, "template": f.template, "rhythm": rhythm, "approvals": if never { "never" } else { "hold" },
        "sources": f.sources.clone().unwrap_or_else(|| t["sources"].as_str().unwrap_or("").to_string()), "workers": [lead], "lead": lead, "schedule": schedule,
        "created": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)});
    for (k, v) in parts(f) { meta[k] = v; }
    write_record(id, &meta)
}

/// The environment as YAML: what is set now, in the shape `apply` reads. Secrets are never in it.
pub(crate) fn export(state: &AppState, home: &Path) -> Value {
    let p = prefs(state);
    let mut view = serde_json::Map::new();
    if let Some(h) = p.get("view_home") { view.insert("home".into(), json!(h)); }
    view.insert("tabs".into(), match p.get("home").map(String::as_str) {
        Some("fleet") => json!("all"),
        _ => p.get("tabs_shown").and_then(|t| serde_json::from_str(t).ok()).unwrap_or_else(|| json!(["sessions"])),
    });
    for (pref, key) in [("ui_theme", "theme"), ("brand_name", "name"), ("brand_tagline", "tagline"), ("brand_color", "color")] {
        if let Some(v) = p.get(pref).filter(|v| !v.is_empty()) { view.insert(key.into(), json!(v)); }
    }
    view.insert("dark_mode".into(), json!(p.get("view_dark_mode").map(String::as_str) != Some("off")));
    let mut people = serde_json::Map::new();
    for (k, v) in &p {
        let Some(who) = k.strip_prefix("home@member:") else { continue };
        let tabs = p.get(&super::prefs::personal_key("tabs_shown", &format!("member:{who}")));
        let level = LEVELS.iter().find(|l| if l.2.is_empty() { v == "fleet" } else { v == "intent" && tabs == Some(&json!(l.2).to_string()) });
        if let Some(l) = level { people.insert(who.into(), json!(l.0)); }
    }
    if !people.is_empty() { view.insert("people".into(), Value::Object(people)); }
    let mut res = serde_json::Map::new();
    for (name, key, num) in [("worker_model", "AMUX_WORKER_MODEL_DEFAULT", false), ("helper_model", "AMUX_HELPER_MODEL", false), ("card_max_usd", "AMUX_CARD_MAX_USD", true), ("boxes_usd_per_day", "AMUX_BOX_FLEET_USD_DAY_MAX", true)] {
        if let Some(v) = env_line(home, key) {
            res.insert(name.into(), if num { v.parse::<f64>().map_or(json!(v), |n| json!(n)) } else { json!(v) });
        }
    }
    let facs: Vec<Value> = read_factories().into_iter().map(|(_, f)| {
        let mut o = serde_json::Map::new();
        // The lead a factory made for itself is implied by it; workers it was given are named.
        let given = f["about"].is_string() || f["apps"].is_array();
        for k in ["name", "about", "template", "rhythm", "approvals", "sources", "checks", "workers", "apps", "results", "reads"] {
            if f[k].is_null() || f[k] == json!("") || (k == "workers" && !given) { continue; }
            o.insert(k.into(), f[k].clone());
        }
        Value::Object(o)
    }).collect();
    // A worker the factory made comes back with it; one that was there first is exported itself.
    let leads: Vec<String> = read_factories().iter().filter_map(|(id, f)| f["lead"].as_str().filter(|l| **l == format!("{id}-lead")).map(String::from)).collect();
    let mut workers: Vec<Value> = std::fs::read_dir(home.join("sessions")).map(|rd| rd.flatten().filter_map(|e| {
        let file = e.file_name().to_string_lossy().into_owned();
        let name = file.strip_suffix(".env").filter(|n| !n.starts_with('.'))?.to_string();
        // A factory's lead is made by its factory.
        if leads.contains(&name) { return None; }
        let c = crate::config::parse_env_file(&e.path());
        if super::session_verbs::env_flag_on(c.get("CC_ARCHIVED").map(String::as_str)) { return None; }
        let g = |k: &str| c.get(k).cloned().unwrap_or_default();
        let flags = g("CC_FLAGS");
        let model = if g("CC_MODEL").is_empty() { flags.split("--model ").nth(1).and_then(|m| m.split_whitespace().next()).unwrap_or("").to_string() } else { g("CC_MODEL") };
        let groups: Vec<String> = g("CC_TAGS").split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
        let mut w = serde_json::Map::new();
        w.insert("name".into(), json!(name));
        for (k, v) in [("dir", g("CC_DIR")), ("desc", g("CC_DESC")), ("provider", g("CC_PROVIDER")), ("model", model)] { if !v.is_empty() { w.insert(k.into(), json!(v)); } }
        if !groups.is_empty() { w.insert("groups".into(), json!(groups)); }
        Some(Value::Object(w))
    }).collect()).unwrap_or_default();
    workers.sort_by_key(|w| w["name"].as_str().unwrap_or("").to_string());
    let schedules: Vec<Value> = state.store.read().ok().map(|c| crate::runtime_jobs::scheduler::list_schedules(&c, None).unwrap_or_default().iter()
        .filter(|s| {
            if leads.iter().any(|l| l == s.str_field("session")) { return false; }
            !s.str_field("schedule_expr").is_empty() || s.str_field("sched_type") == "once"
        })
        .map(|s| {
            let mut m = serde_json::Map::new();
            m.insert("worker".into(), json!(s.str_field("session")));
            m.insert("title".into(), json!(s.str_field("title")));
            let expr = s.str_field("schedule_expr");
            if !expr.is_empty() { m.insert("expr".into(), json!(expr)); }
            m.insert("command".into(), json!(s.str_field("command")));
            let kind = s.str_field("kind");
            if !kind.is_empty() && kind != "tmux" { m.insert("kind".into(), json!(kind)); }
            let enabled = s.raw().get("enabled").and_then(Value::as_i64).unwrap_or(0) != 0;
            if enabled { m.insert("enabled".into(), json!(true)); }
            let when = s.str_field("when");
            if !when.is_empty() { m.insert("when".into(), json!(when)); }
            if let Some(max) = s.raw().get("max_runs").and_then(Value::as_i64) { m.insert("max_runs".into(), json!(max)); }
            let until = s.str_field("until");
            if !until.is_empty() { m.insert("until".into(), json!(until)); }
            if s.str_field("sched_type") == "once" && expr.is_empty() {
                let run_at = s.str_field("run_at");
                if !run_at.is_empty() { m.insert("once".into(), json!(run_at)); }
            }
            Value::Object(m)
        }).collect()).unwrap_or_default();

    // ---- columns: board statuses --------------------------------------------
    let columns: Vec<Value> = state.store.read().ok().map(|conn| {
        let mut cols = Vec::new();
        if let Ok(mut st) = conn.prepare(
            "SELECT id, label, position, gate, mode, COALESCE(gate_custom,0) FROM statuses ORDER BY position",
        ) {
            if let Ok(rows) = st.query_map([], |r| {
                let gate_custom = r.get::<_, i64>(5)? == 1;
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "label": r.get::<_, Option<String>>(1)?,
                    "position": r.get::<_, Option<i64>>(2)?,
                    "gate": if gate_custom {
                        r.get::<_, Option<String>>(3)?
                            .and_then(|g| serde_json::from_str::<Value>(&g).ok())
                    } else { None },
                    "mode": r.get::<_, Option<String>>(4)?,
                }))
            }) {
                cols.extend(rows.flatten());
            }
        }
        cols
    }).unwrap_or_default();

    // ---- skins: all three scope levels --------------------------------------
    let skins: Value = state.store.read().ok().map(|conn| {
        let mut skins = serde_json::Map::new();
        if let Ok(mut st) = conn.prepare("SELECT key, value FROM prefs WHERE key LIKE 'skin:%'") {
            if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                for (k, v) in rows.flatten() {
                    let parsed: Value = serde_json::from_str(&v).unwrap_or(Value::Null);
                    let rest = k.trim_start_matches("skin:");
                    match rest.split_once(':') {
                        Some((lvl, name)) => {
                            skins.entry(lvl.to_string())
                                .or_insert_with(|| json!({}))
                                .as_object_mut()
                                .map(|m| m.insert(name.to_string(), parsed));
                        }
                        None => { skins.insert(rest.to_string(), parsed); }
                    }
                }
            }
        }
        Value::Object(skins)
    }).unwrap_or(json!({}));

    // ---- global: server.env key-value pairs ---------------------------------
    let global: Value = {
        let env = crate::config::parse_env_file(&home.join("server.env"));
        let mut m = serde_json::Map::new();
        for (k, v) in &env {
            if exportable(k, v) {
                m.insert(k.clone(), json!(v));
            }
        }
        tracing::info!(verdict = "env_export_withheld", withheld = env.len() - m.len(), measured = true, n_considered = env.len(),
            "server.env lines left out of the environment export");
        Value::Object(m)
    };

    // ---- scope: per-group and per-worker env vars ---------------------------
    let mut scope: Vec<Value> = vec![];
    if let Ok(rd) = std::fs::read_dir(home.join("env")) {
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                e.file_name().to_string_lossy().strip_suffix(".env")?.to_string().into()
            })
            .collect();
        names.sort();
        for name in names {
            let env = crate::config::parse_env_file(&home.join("env").join(format!("{name}.env")));
            if !env.is_empty() {
                let m: serde_json::Map<String, Value> = env.into_iter()
                    .filter(|(k, v)| exportable(k, v))
                    .map(|(k, v)| (k, json!(v)))
                    .collect();
                if !m.is_empty() {
                    scope.push(json!({"name": name, "level": "group", "env": Value::Object(m)}));
                }
            }
        }
    }

    let mut out = serde_json::Map::new();
    out.insert("view".into(), Value::Object(view));
    out.insert("resources".into(), Value::Object(res));
    out.insert("factories".into(), json!(facs));
    out.insert("groups".into(), export_groups(state));
    out.insert("workers".into(), json!(workers));
    out.insert("schedules".into(), json!(schedules));
    out.insert("columns".into(), json!(columns));
    if skins.as_object().is_some_and(|o| !o.is_empty()) {
        out.insert("skins".into(), skins);
    }
    if global.as_object().is_some_and(|o| !o.is_empty()) {
        out.insert("global".into(), global);
    }
    if !scope.is_empty() {
        out.insert("scope".into(), json!(scope));
    }
    Value::Object(out)
}

/// Whether a line of an env file may leave in the export: one of amux's own
/// settings, holding nothing that opens a door. server.env is also where every
/// credential lives (docs/credentials.md), and for part of 2026-12-24 the export
/// carried them all, about 60 by name, to any local caller. So a line this is not
/// sure of stays: leaving one out costs a line to copy by hand.
fn exportable(key: &str, value: &str) -> bool {
    let k = key.to_ascii_uppercase();
    let ours = k.starts_with("AMUX_") || k.starts_with("CC_");
    let named = crate::runtime_jobs::registry::is_secret_env(&k)
        || super::worker_identity::credential_like(&k)
        || ["PASS", "COOKIE", "DSN", "WEBHOOK", "PRIVATE", "BEARER", "AUTH", "PHONE"].iter().any(|w| k.contains(w));
    // A login inside a URL, or a value with a known credential's shape.
    let held = value.split_once("://").is_some_and(|(_, rest)| rest.split('/').next().unwrap_or("").contains('@'))
        || ["sk-", "sk_", "ghp_", "github_pat_", "xox", "AKIA", "AIza", "ya29.", "eyJ", "-----BEGIN"].iter().any(|p| value.contains(p));
    ours && !value.is_empty() && !named && !held
}

fn export_groups(state: &AppState) -> Value {
    state.store.read().ok().map(|conn| {
        let mut groups = Vec::new();
        if let Ok(mut st) = conn.prepare("SELECT name, department, goal FROM group_config ORDER BY name") {
            if let Ok(rows) = st.query_map([], |r| {
                Ok(json!({
                    "name": r.get::<_, String>(0)?,
                    "department": r.get::<_, String>(1)?,
                    "goal": r.get::<_, String>(2)?,
                }))
            }) {
                groups.extend(rows.flatten());
            }
        }
        json!(groups)
    }).unwrap_or(json!([]))
}

/// The export as a person reads it: what they see first, then limits, then who does the work, each
/// with the settings it takes.
pub(crate) fn as_yaml(all: &Value) -> Result<String, serde_yaml::Error> {
    const PARTS: &[(&str, &str)] = &[
        ("view", "What people see. level: results, builder or everything; people: a level each, by email. Or home (a tab, or \"app: <name>\") and tabs (a list, or all). Also theme, dark_mode, name, tagline, color."),
        ("resources", "Limits and models. worker_model, helper_model, card_max_usd, boxes_usd_per_day."),
        ("factories", "Each is an outcome: name, about, template, rhythm, approvals (hold or never), sources, checks, samples. Over what already exists: workers, apps, results, reads."),
        ("groups", "Each: name, department, goal."),
        ("workers", "Each: name, dir, desc, model, groups."),
        ("schedules", "Each: worker, title, expr, command, kind (tmux or shell), when, max_runs, once, until."),
        ("columns", "Board statuses. Each: id, label, position, gate, mode."),
        ("skins", "UI themes at global, group and worker scope. global: {...}, group: {ops: {...}}, worker: {backend-dev: {...}}."),
        ("global", "amux's own server-wide settings. Key-value pairs. Credentials are never listed: they stay in server.env."),
        ("scope", "Per-group and per-worker settings. Each: name, level (group or worker), env (key-value), skin."),
    ];
    let mut out = String::new();
    for (key, about) in PARTS {
        if all.get(key).is_none() || all[key].is_null()
            || all[key].as_object().is_some_and(|o| o.is_empty())
            || all[key].as_array().is_some_and(|a| a.is_empty())
        {
            continue;
        }
        let mut one = serde_json::Map::new();
        one.insert((*key).into(), all[*key].clone());
        out.push_str(&format!("{}# {about}\n{}", if out.is_empty() { "" } else { "\n" }, serde_yaml::to_string(&one)?));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(y: &str) -> ViewSpec { serde_yaml::from_str(y).unwrap() }

    /// 2026-12-24: the export carried every line of server.env.
    #[test]
    fn only_settings_are_exportable() {
        for (k, v) in [("AMUX_HELPER_MODEL", "haiku"), ("AMUX_CARD_MAX_USD", "5"), ("CC_WORKTREE", "1"), ("AMUX_SITE", "https://amux.io/a@b")] {
            assert!(exportable(k, v), "{k} is a setting");
        }
        for (k, v) in [("AMUX_TUNNEL_TOKEN", "x"), ("AMUX_GODMODE_PASSWORD", "x"), ("AMUX_S3_KEY", "x"), ("AMUX_BASIC_AUTH", "x"), ("AMUX_OWNER_PHONE", "+1"),
            ("OPENAI_API_KEY", "x"), ("NETSUITE_LOGIN_PASSWORD", "x"), ("STRIPE", "plain"), ("AMUX_DB", "postgres://me:pw@host/db"),
            ("AMUX_NOTE", "sk-ant-abc"), ("AMUX_BLOB", "eyJhbGciOi"), ("AMUX_EMPTY", ""), ("#AMUX_X", "1")] {
            assert!(!exportable(k, v), "{k} stays where it is");
        }
    }

    #[test]
    fn no_credential_from_the_server_or_a_group_reaches_the_yaml() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("env")).unwrap();
        std::fs::write(d.path().join("server.env"), "AMUX_HELPER_MODEL=haiku\nOPENAI_API_KEY=leak-one\nAMUX_TUNNEL_TOKEN=leak-two\n").unwrap();
        std::fs::write(d.path().join("env/ops.env"), "AMUX_WORKER_CPUS=4\nSLACK_CLIENT_SECRET=leak-three\n").unwrap();
        let state = AppState {
            store: std::sync::Arc::new(crate::db::Store::open(&d.path().join("t.db")).unwrap()),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let y = as_yaml(&export(&state, d.path())).unwrap();
        assert!(y.contains("AMUX_HELPER_MODEL") && y.contains("AMUX_WORKER_CPUS"), "{y}");
        assert!(!y.contains("leak-"), "{y}");
    }

    #[test]
    fn a_view_becomes_the_prefs_the_dashboard_reads() {
        let p = view_prefs(&view("home: 'app: Acme Property'\ntabs: [Factories, apps, files]\ndark_mode: false\nname: Acme Property\ncolor: '#b93f2c'\n")).unwrap();
        let g = |k: &str| p.iter().find(|x| x.0 == k).map(|x| x.1.as_str());
        assert_eq!(g("view_home"), Some("app:Acme Property"));
        assert_eq!(g("home"), Some("intent"), "a list of tabs is the short bar");
        assert_eq!(g("tabs_shown"), Some(r#"["sessions","pages","files"]"#), "Apps is the tab people see; pages is its id");
        assert_eq!(view_prefs(&view("home: factories\ntabs: [factories, workers, outputs, files]")).unwrap(),
            vec![("view_home", "sessions".to_string()), ("home", "intent".into()), ("tabs_shown", r#"["sessions","files"]"#.into())],
            "a YAML written when Factories and Outputs were tabs still applies, each tab once");
        assert_eq!((g("view_dark_mode"), g("ui_theme")), (Some("off"), Some("amux-light")), "no dark mode means the light theme");
        assert_eq!(view_prefs(&view("tabs: [chat, files]")).unwrap()[1].1, r#"["home","files"]"#, "Intent shows where the view asks for it");
        assert_eq!(view_prefs(&view("tabs: all")).unwrap(), vec![("home", "fleet".to_string())]);
        assert!(view_prefs(&view("theme: dark\ndark_mode: false")).is_err(), "the two cannot both hold");
        for bad in ["tabs: 7", "tabs: [3]", "tabs: []", "tabs: [filez]", "home: nowhere", "home: '../x'", "color: red"] { assert!(view_prefs(&view(bad)).is_err(), "{bad}"); }
        assert!(serde_yaml::from_str::<ViewSpec>("tab: [files]").is_err(), "a misspelled field is refused, not ignored");
    }

    #[test]
    fn a_level_is_a_home_and_tabs_and_either_can_be_said_instead() {
        let g = |y: &str, k: &str| view_prefs(&view(y)).unwrap().into_iter().find(|p| p.0 == k).map(|p| p.1);
        assert_eq!(g("level: results", "tabs_shown").as_deref(), Some(r#"["sessions","board","files"]"#));
        assert_eq!(g("level: Builder", "view_home").as_deref(), Some("sessions"));
        assert_eq!(g("level: everything", "home").as_deref(), Some("fleet"));
        assert_eq!(g("level: results\ntabs: [factories, files]", "tabs_shown").as_deref(), Some(r#"["sessions","files"]"#));
        assert!(view_prefs(&view("level: boss")).is_err());
        // Every tab a level shows is one the dashboard has.
        for l in LEVELS { for t in l.2 { assert!(tab_exists(t), "{t}"); } }
    }

    #[test]
    fn a_factory_can_name_the_workers_apps_and_folders_it_is_made_of() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let sess = crate::config::amux_home().join("sessions");
        std::fs::create_dir_all(&sess).unwrap();
        std::fs::write(sess.join("turnover.env"), "CC_DIR=/tmp\n").unwrap();
        let reports = PathBuf::from(std::env::var("HOME").unwrap()).join("Reports");
        std::fs::create_dir_all(&reports).unwrap();
        let f: FactorySpec = serde_yaml::from_str("{name: Unit turnover, about: From move-out to sign-off, workers: [turnover], apps: [Desk], results: ~/Reports}").unwrap();
        assert!(check_factory(&f).unwrap().is_null(), "no template or brief is needed");
        let m = changed_record(&json!({"name": "Unit turnover"}), &f).expect("the record takes the parts");
        assert_eq!((m["lead"].clone(), m["apps"].clone()), (json!("turnover"), json!(["Desk"])));
        assert!(m["results"].as_str().unwrap().ends_with("/Reports"));
        assert!(changed_record(&m, &f).is_none(), "applied again, nothing changes");
        for bad in ["{name: A, workers: [nobody]}", "{name: A, workers: ['../x']}", "{name: A, workers: [turnover], results: /etc}", "{name: A, workers: [turnover], reads: ~/Nope}"] {
            assert!(check_factory(&serde_yaml::from_str(bad).unwrap()).is_err(), "{bad}");
        }
    }

    #[test]
    fn resources_are_set_in_the_global_file_and_nothing_else_moves() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("amux.env"), "# kept\nOTHER=1\nAMUX_CARD_MAX_USD=9\n").unwrap();
        let r: ResourceSpec = serde_yaml::from_str("worker_model: sonnet\ncard_max_usd: 5\n").unwrap();
        set_global(home.path(), &resource_keys(&r).unwrap()).unwrap();
        let t = std::fs::read_to_string(home.path().join("amux.env")).unwrap();
        assert_eq!(t, "# kept\nOTHER=1\nAMUX_WORKER_MODEL_DEFAULT=sonnet\nAMUX_CARD_MAX_USD=5\n");
        for bad in ["card_max_usd: -1", "worker_model: 'x; rm'"] { assert!(resource_keys(&serde_yaml::from_str(bad).unwrap()).is_err(), "{bad}"); }
    }

    #[test]
    fn a_half_made_factory_takes_back_exactly_what_it_made() {
        assert!(undo_paths(&Made::default()).is_empty(), "nothing made, nothing deleted");
        let lead = Made { lead: Some("close-lead".into()), schedule: None };
        assert_eq!(undo_paths(&lead), ["/api/sessions/close-lead"]);
        let both = Made { lead: Some("close-lead".into()), schedule: Some("SCHED-9".into()) };
        assert_eq!(undo_paths(&both), ["/api/schedules/SCHED-9", "/api/sessions/close-lead"], "the schedule goes before its worker");
    }

    #[test]
    fn a_factory_is_checked_before_anything_is_made() {
        let f = |y: &str| check_factory(&serde_yaml::from_str(y).unwrap());
        assert_eq!(f("{name: Close, template: close, rhythm: weekly}").unwrap()["id"], "close");
        assert!(f("{name: Mine, brief: Watch the mailbox}").unwrap().is_null(), "its own brief needs no template");
        for bad in ["{name: '!!', template: close}", "{name: A, template: nope}", "{name: A}", "{name: A, template: close, rhythm: hourly}", "{name: A, template: close, approvals: send}"] { assert!(f(bad).is_err(), "{bad}"); }
        assert_eq!(slug("Close & Reconciliation!"), "close-reconciliation");
    }

    #[test]
    fn the_export_reads_view_first_and_reads_back_the_same() {
        let all = json!({"workers": [{"name": "a"}], "view": {"home": "factories", "tabs": ["factories"]}, "resources": {"card_max_usd": 5.0}, "factories": [{"name": "Close"}], "schedules": [{"title": "nightly"}]});
        let y = as_yaml(&all).unwrap();
        // `view` is the first key, so it starts the document with no newline before it.
        let at = |k: &str| format!("\n{y}").find(&format!("\n{k}:")).unwrap();
        assert!(at("view") < at("resources") && at("resources") < at("factories") && at("factories") < at("workers"), "{y}");
        assert_eq!(serde_yaml::from_str::<Value>(&y).unwrap(), all);
    }

    /// The gallery, the YAML and a first run all read this file.
    #[test]
    fn every_template_is_complete_and_has_sample_files() {
        let t = templates();
        assert_eq!(t.len(), 5);
        for x in &t {
            for k in ["id", "name", "pitch", "rhythm", "sources", "brief", "needs"] { assert!(x[k].as_str().is_some_and(|s| !s.is_empty()), "{k} of {}", x["id"]); }
            assert!(RHYTHMS.iter().any(|r| json!(r.0) == x["rhythm"]), "{}", x["rhythm"]);
            assert!(x["samples"].as_object().is_some_and(|s| s.len() >= 3), "{}", x["id"]);
            assert!(x["samples"].as_object().unwrap().keys().all(|k| !k.contains('/') && !k.starts_with('.')));
        }
    }
}
