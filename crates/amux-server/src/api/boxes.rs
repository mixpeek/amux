//! Boxes: the cloud machines `amux box` makes, seen and driven from the dashboard.
//!
//! A box is one goal's machine with an end (docs/design/amux-box.md). The CLI helper
//! (`scripts/amux-box.py`) owns the lifecycle and keeps one JSON record per box, plus
//! `receipts.jsonl`, in `AMUX_BOX_DIR` (`~/.amux/boxes`). This module reads those records,
//! joins each box's owner to the worker registry so boxes group by the worker's groups, and
//! runs the same `amux box` verbs for the tab's actions, so the dashboard and a worker's
//! terminal cannot drift apart.
//!
//! - `GET /api/boxes[?worker=W][&group=G]`: boxes, receipts and totals, with `measured` and
//!   `n_considered`.
//! - `POST /api/boxes`: start one for a worker, with that worker's scoped `AMUX_BOX_*`
//!   settings, in its directory; `grants`, `dirs` and `repos` become `--grant`, `--dir`, `--repo`.
//! - `POST /api/boxes/quote`: `amux box quote` for the New box form's price.
//! - `POST /api/boxes/{id}/verify`: `amux box verify --json`, every promise checked live.
//! - `POST /api/boxes/{id}/exec`: run one command on the box over its tunnel.
//! - `POST /api/boxes/{id}/down`: end it now, with a receipt.
//! - `POST /api/boxes/{id}/ui`: open the box's own amux inside the tab (box_ui.rs);
//!   `POST /api/boxes/{id}/ui/release` when Back is pressed.
//!
//! Every write is the owner's (spend, and a shell on a cloud machine). Verdicts:
//! `boxes_listed`, `box_action_ran`, `box_action_failed`, `box_action_refused`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::extract::{Path as AxPath, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::{json, Value};

use super::AppState;

/// The settings `amux box` reads, resolved per worker for a box started from the tab.
pub(crate) const BOX_KEYS: &[&str] = &[
    "AMUX_BOX_PLACE",
    "AMUX_BOX_PROVIDER",
    "AMUX_BOX_IMPERSONATE",
    "AMUX_BOX_PROJECT",
    "AMUX_BOX_ZONE",
    "AMUX_BOX_ACCOUNT",
    "AMUX_BOX_NETWORK",
    "AMUX_BOX_SUBNET",
    "AMUX_BOX_IMAGE",
    "AMUX_BOX_SNAPSHOT",
    "AMUX_BOX_DISK_GB",
    "AMUX_BOX_LABELS",
    "AMUX_BOX_CAP_CHECK",
    "AMUX_BOX_IDLE_MIN",
    "AMUX_BOX_REAP_EVERY",
    "AMUX_BOX_TAG",
    "AMUX_BOX_TAILSCALE_TAG",
    "AMUX_GOAL_CHECK",
    "AMUX_BOX_FLEET_USD_DAY_MAX",
];
const RECEIPTS_SHOWN: usize = 200;
const OUTPUT_CAP: usize = 64 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", axum::routing::get(list).post(start))
        .route("/quote", axum::routing::post(quote))
        .route("/{id}/verify", axum::routing::post(verify))
        .route("/{id}/exec", axum::routing::post(exec))
        .route("/{id}/down", axum::routing::post(down))
        .route("/{id}/ui", axum::routing::post(super::box_ui::open))
        .route("/{id}/ui/release", axum::routing::post(super::box_ui::release))
}

pub(crate) fn box_dir(home: &Path) -> PathBuf {
    crate::environment::process("AMUX_BOX_DIR")
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("boxes"))
}

fn valid_id(id: &str) -> bool {
    id.starts_with("box-") && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn now_s() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Box records with what the tab needs beside each: the owner's groups, minutes left and
/// USD so far at the quoted rate.
pub(crate) fn read_boxes(home: &Path, dir: &Path) -> Vec<Value> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let now = now_s();
    let mut out: Vec<Value> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.starts_with("box-") && name.ends_with(".json")
        })
        .filter_map(|p| std::fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()))
        .map(|mut b| {
            let owner = b["owner"].as_str().unwrap_or("").to_string();
            let created = b["created"].as_i64().unwrap_or(now);
            let expires = b["expires"].as_i64().unwrap_or(now);
            let live = matches!(b["state"].as_str(), Some("running") | Some("creating"));
            let ended = b["receipt"]["ended"].as_i64();
            let hours = ((ended.unwrap_or(now).min(expires) - created).max(0) as f64) / 3600.0;
            let usd_so_far = b["quote"]["usd_hour"].as_f64().map(|r| (r * hours * 100.0).round() / 100.0);
            b["usd_hour"] = json!(b["quote"]["usd_hour"].as_f64());
            // The record keeps the place's settings, so a box can still be ended after they change. A page needs its name.
            if b["place"].is_object() {
                b["place"] = json!({ "name": b["place"]["name"], "title": b["place"]["title"], "provider": b["place"]["provider"] });
            }
            // Every file name the settings copy passed over, 2,800 for each box: 37 of the 38 MB
            // this list sent every 15 s. Nothing reads the names; the box's own file keeps them.
            for k in ["skipped", "denied"] {
                let n = match &b["config"][k] { Value::Array(a) => a.len(), Value::Object(o) => o.len(), _ => continue };
                b["config"][k] = json!(n);
            }
            b["grant_labels"] = json!(b["grants"].as_array().map(|g| g.iter().map(grant_label).collect::<Vec<_>>()).unwrap_or_default());
            b["health"] = health_chips(&b["last_verify"]);
            b["groups"] = json!(super::scope::session_tags_of(home, &owner));
            b["left_s"] = json!(if live { (expires - now).max(0) } else { 0 });
            b["live"] = json!(live);
            b["usd_so_far"] = json!(usd_so_far);
            b
        })
        .collect();
    out.sort_by_key(|b| std::cmp::Reverse(b["created"].as_i64().unwrap_or(0)));
    out
}

/// A grant as the receipt names it (scripts/amux-box.py `grant_label`): what was granted,
/// never a token or a value.
pub(crate) fn grant_label(gr: &Value) -> String {
    let s = |k: &str| gr[k].as_str().unwrap_or("?").to_string();
    let short = |k: &str| s(k).rsplit('.').next().unwrap_or("?").to_string();
    match gr["kind"].as_str().unwrap_or("") {
        "secret" => format!("secret:{}{}", s("secret"), gr["secret_project"].as_str().map(|p| format!("@{p}")).unwrap_or_default()),
        "github" => format!("github:{}:{}", s("repo"), s("mode")),
        "bucket" => format!("bucket:{}:{}", s("bucket"), short("role")),
        "registry" => format!("registry:{}/{}:{}", s("location"), s("repo"), short("role")),
        _ => format!("role:{}", s("role")),
    }
}

/// The card's health chips from the box's last `amux box verify`: ready (the door answers),
/// private (the network checks), and each provider signed in. `ok: null` is a chip the
/// verify did not measure; a failing chip names its failing checks in `detail`.
pub(crate) fn health_chips(v: &Value) -> Value {
    let Some(checks) = v["checks"].as_array() else {
        return json!({"measured": false, "why": "never verified", "at": Value::Null, "chips": []});
    };
    let chip = |key: &str, label: String, pick: &dyn Fn(&str) -> bool| {
        let hit: Vec<&Value> = checks.iter().filter(|c| pick(c["name"].as_str().unwrap_or(""))).collect();
        let failed: Vec<String> = hit.iter().filter(|c| c["ok"] != json!(true))
            .map(|c| format!("{}{}", c["name"].as_str().unwrap_or(""), c["detail"].as_str().filter(|d| !d.is_empty()).map(|d| format!(": {d}")).unwrap_or_default()))
            .collect();
        json!({"key": key, "label": label, "ok": if hit.is_empty() { Value::Null } else { json!(failed.is_empty()) },
               "n_considered": hit.len(), "detail": failed.join("; ")})
    };
    let mut chips = vec![
        chip("ready", "ready".into(), &|n: &str| n.starts_with("door ready") || n == "amux answers on the box"),
        chip("private", "private".into(), &|n: &str| matches!(n, "no public IP" | "the box sees no public IP" | "firewall: only IAP reaches tcp:22"
            | "nothing but sshd listens off loopback" | "amux listens on loopback only" | "OS Login, no project SSH keys")),
    ];
    let p = &v["providers"];
    // Grok is left off boxes (owner, 2026-12-14: "Forget grok in box").
    for name in ["claude", "codex", "gemini"] {
        let label = if name == "claude" {
            let a = &p["claude_accounts"];
            match (a["signed_on_box"].as_i64(), a["local"].as_i64()) {
                (Some(s), Some(l)) => format!("claude {s}/{l}"),
                _ => "claude".into(),
            }
        } else {
            name.to_string()
        };
        let signed = format!("{name} signed in");
        let installed = format!("{name} CLI installed");
        chips.push(chip(name, label, &|n: &str| n.starts_with(&signed) || n == installed || (name == "claude" && n == "Claude accounts signed in")));
    }
    json!({"measured": true, "at": v["at"], "ok": v["ok"], "n_considered": checks.len(), "chips": chips})
}

fn read_receipts(dir: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(dir.join("receipts.jsonl")).unwrap_or_default();
    let mut all: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    all.reverse();
    all.truncate(RECEIPTS_SHOWN);
    all
}

fn matches(b: &Value, worker: Option<&str>, group: Option<&str>) -> bool {
    worker.is_none_or(|w| b["owner"].as_str() == Some(w))
        && group.is_none_or(|g| b["groups"].as_array().is_some_and(|gs| gs.iter().any(|x| x.as_str() == Some(g))))
}

async fn list(Query(q): Query<HashMap<String, String>>) -> Response {
    let home = crate::config::amux_home();
    let dir = box_dir(&home);
    let worker = q.get("worker").map(String::as_str).filter(|s| !s.is_empty());
    let group = q.get("group").map(String::as_str).filter(|s| !s.is_empty());
    let all = read_boxes(&home, &dir);
    let n_considered = all.len();
    let state = q.get("state").map(String::as_str).filter(|s| !s.is_empty());
    let scoped: Vec<Value> = all.into_iter().filter(|b| matches(b, worker, group)).collect();
    // What runs now, for the spend line: whatever the state filter shows.
    let usd_day: f64 = scoped.iter().filter(|b| b["live"] == json!(true)).filter_map(|b| b["usd_hour"].as_f64()).sum::<f64>() * 24.0;
    let unpriced_live = scoped.iter().filter(|b| b["live"] == json!(true) && b["usd_hour"].is_null()).count();
    let boxes: Vec<Value> = scoped.into_iter().filter(|b| match state {
        Some("running") => b["live"] == json!(true),
        Some("ended") => b["live"] != json!(true),
        _ => true,
    }).collect();
    let receipts: Vec<Value> = read_receipts(&dir)
        .into_iter()
        .filter(|r| worker.is_none_or(|w| r["owner"].as_str() == Some(w)))
        .filter(|r| group.is_none_or(|g| super::scope::session_tags_of(&home, r["owner"].as_str().unwrap_or("")).iter().any(|t| t == g)))
        .collect();
    let usd: f64 = receipts.iter().filter_map(|r| r["usd"].as_f64()).sum();
    let week_ago = now_s() - 7 * 86400;
    let week: Vec<&Value> = receipts.iter().filter(|r| r["ended"].as_i64().is_some_and(|e| e >= week_ago)).collect();
    let cap = crate::integrations::computer::scoped(&home, worker.unwrap_or(""), "AMUX_BOX_FLEET_USD_DAY_MAX")
        .and_then(|v| v.trim().parse::<f64>().ok());
    let idle_min = crate::integrations::computer::scoped(&home, worker.unwrap_or(""), "AMUX_BOX_IDLE_MIN")
        .and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(30);
    let unpriced = receipts.iter().filter(|r| r["usd"].is_null()).count();
    let configured = configured_keys(&home, worker);
    tracing::debug!(n_considered, shown = boxes.len(), verdict = "boxes_listed", "boxes listed");
    Json(json!({
        "measured": true,
        "n_considered": n_considered,
        "dir": dir.display().to_string(),
        "dir_exists": dir.is_dir(),
        "boxes": boxes,
        "receipts": receipts,
        "totals": {"usd": (usd * 100.0).round() / 100.0, "receipts": receipts.len(), "unpriced": unpriced,
                    "live": boxes.iter().filter(|b| b["live"] == json!(true)).count(),
                    "usd_day": (usd_day * 100.0).round() / 100.0, "usd_day_unpriced": unpriced_live, "cap_usd_day": cap,
                    "ended_7d": {"boxes": week.len(), "hours": (week.iter().filter_map(|r| r["hours"].as_f64()).sum::<f64>() * 10.0).round() / 10.0,
                                 "usd": (week.iter().filter_map(|r| r["usd"].as_f64()).sum::<f64>() * 100.0).round() / 100.0,
                                 "unpriced": week.iter().filter(|r| r["usd"].is_null()).count()}},
        "idle_min": idle_min,
        "configured": configured,
        "project_set": configured.contains(&"AMUX_BOX_PROJECT"),
        "places": places(&dir),
        "place": crate::integrations::computer::scoped(&home, worker.unwrap_or(""), "AMUX_BOX_PLACE").unwrap_or_default(),
    }))
    .into_response()
}

/// The clouds a box can run in, by name (amux-box.py, Places): name, title and provider. Never a setting.
fn places(dir: &Path) -> Vec<Value> {
    let Some(Value::Object(m)) = std::fs::read_to_string(dir.join("places.json")).ok().and_then(|t| serde_json::from_str(&t).ok()) else { return vec![] };
    m.iter().map(|(k, v)| json!({"name": k, "title": v["title"].as_str().unwrap_or(k), "provider": v["provider"]})).collect()
}

/// The chosen place as `--place NAME`, and whether anything says where a box runs. `Err` is a name that is not one.
fn place_args(home: &Path, envs: &[(String, String)], body: &Value) -> Result<Vec<String>, &'static str> {
    let asked = body["place"].as_str().unwrap_or("").trim();
    if !asked.is_empty() {
        let known = places(&box_dir(home)).iter().any(|p| p["name"] == asked);
        return if known { Ok(vec!["--place".into(), asked.into()]) } else { Err("no place has that name") };
    }
    let set = |k: &str| envs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    if set("AMUX_BOX_PLACE").is_none() && set("AMUX_BOX_PROJECT").is_none() && set("AMUX_BOX_PROVIDER") != Some("modal") {
        return Err("nothing says where this worker's boxes run: choose a place, or set AMUX_BOX_PLACE (Scope tab)");
    }
    Ok(vec![])
}

fn refuse(code: StatusCode, error: &str) -> Response {
    tracing::warn!(error, verdict = "box_action_refused", "box action refused");
    (code, Json(json!({"ok": false, "error": error}))).into_response()
}

/// The amux CLI beside this server, else the PATH's.
pub(crate) fn amux_cli() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("amux")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("amux"))
}

fn cap(s: &[u8]) -> String {
    let s = String::from_utf8_lossy(s);
    if s.len() <= OUTPUT_CAP {
        return s.into_owned();
    }
    let mut cut = s.len() - OUTPUT_CAP;
    while !s.is_char_boundary(cut) {
        cut += 1;
    }
    format!("(first {} bytes cut)\n{}", cut, &s[cut..])
}

/// Run `amux box <args>` and answer with its exit, output and any JSON line it printed.
/// Run `amux box <args>` to its end. Err is an action that gave no result.
async fn box_output(action: &str, id: &str, args: Vec<String>, envs: Vec<(String, String)>, cwd: Option<PathBuf>, timeout_s: u64) -> Result<Value, (StatusCode, String)> {
    let mut cmd = tokio::process::Command::new(amux_cli());
    cmd.arg("box").args(&args).envs(envs).kill_on_drop(true);
    // The server's own lane identity must not ride along: the box's owner is in its record.
    cmd.env_remove("AMUX_SESSION").env_remove("AMUX_WORKER").env_remove("AMUX_WORKER_TOKEN");
    if let Some(d) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(d);
    }
    let started = std::time::Instant::now();
    let out = match tokio::time::timeout(Duration::from_secs(timeout_s), cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            tracing::warn!(action, id, error = %e, verdict = "box_action_failed", "amux box did not start");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, format!("amux box did not start: {e}")));
        }
        Err(_) => {
            tracing::warn!(action, id, timeout_s, verdict = "box_action_failed", "amux box timed out");
            return Err((StatusCode::GATEWAY_TIMEOUT, format!("amux box {action} took over {timeout_s} s")));
        }
    };
    let stdout = cap(&out.stdout);
    let stderr = cap(&out.stderr);
    let code = out.status.code().unwrap_or(-1);
    let result = stdout.lines().rev().find_map(|l| serde_json::from_str::<Value>(l.trim()).ok().filter(Value::is_object));
    tracing::info!(action, id, exit = code, ms = started.elapsed().as_millis() as u64, verdict = "box_action_ran", "amux box ran");
    Ok(json!({"ok": code == 0, "exit": code, "stdout": stdout, "stderr": stderr, "result": result}))
}

async fn run_box(action: &str, id: &str, args: Vec<String>, envs: Vec<(String, String)>, cwd: Option<PathBuf>, timeout_s: u64) -> Response {
    match box_output(action, id, args, envs, cwd, timeout_s).await {
        Ok(v) => Json(v).into_response(),
        Err((code, e)) => (code, Json(json!({"ok": false, "error": e}))).into_response(),
    }
}

/// What a failed `amux box` run said last.
fn box_why(v: &Value) -> String {
    let last = |k: &str| v[k].as_str().unwrap_or("").lines().rev().map(str::trim).find(|l| !l.is_empty()).map(str::to_string);
    last("stderr").or_else(|| last("stdout")).unwrap_or_else(|| format!("exit {}", v["exit"]))
}

/// Creating a box (kind `box.up`), once: it costs money, so nothing repeats it
/// without a person. It runs here and not in the request, whose page used to end
/// it half made by reloading or by the outbox's 15 s limit.
pub(crate) fn run_up(ctx: super::ops::Ctx) -> super::ops::Work {
    use super::ops::Fail;
    Box::pin(async move {
        let owner = ctx.params["owner"].as_str().unwrap_or("").to_string();
        let args: Vec<String> = serde_json::from_value(ctx.params["args"].clone()).map_err(|e| Fail::Final(e.to_string()))?;
        let home = crate::config::amux_home();
        let cwd = super::session_verbs::EnvFile::load(&home.join("sessions").join(format!("{owner}.env"))).get("CC_DIR").map(|d| PathBuf::from(d.trim()));
        let v = box_output("up", &owner, args, box_env(&home, &owner), cwd, 290).await.map_err(|(_, e)| Fail::Final(e))?;
        let out = v["stdout"].as_str().unwrap_or("");
        if v["ok"] == true && out.contains("verdict=box_up") {
            return Ok(json!({"owner": owner, "box": v["result"]}));
        }
        Err(Fail::Final(if out.contains("box_refused_over_cap") { "Refused: the owner is over its daily cap".into() } else { box_why(&v) }))
    })
}

/// Ending a box (kind `box.down`). Tried again until it ends: one left up costs money.
pub(crate) fn run_down(ctx: super::ops::Ctx) -> super::ops::Work {
    use super::ops::Fail;
    Box::pin(async move {
        let args = vec!["down".into(), ctx.key.clone(), "--why".into(), "ended from the dashboard".into()];
        let v = box_output("down", &ctx.key, args, vec![], None, 290).await.map_err(|(_, e)| Fail::Retry(e))?;
        let receipt = v["stdout"].as_str().unwrap_or("").lines().find(|l| l.starts_with("amux box receipt:")).unwrap_or("").trim().to_string();
        if v["ok"] == true { Ok(json!({"box": ctx.key, "receipt": receipt})) } else { Err(Fail::Retry(box_why(&v))) }
    })
}

pub(crate) fn owner_gate(state: &AppState, headers: &HeaderMap, uri: &Uri, what: &str) -> Result<(), Box<Response>> {
    super::land_approvals::owner_only(state, headers, uri, "box_action_refused", what)
}

pub(crate) fn known_box(id: &str) -> Result<(), Box<Response>> {
    if !valid_id(id) {
        return Err(Box::new(refuse(StatusCode::BAD_REQUEST, "not a box id")));
    }
    let home = crate::config::amux_home();
    if !box_dir(&home).join(format!("{id}.json")).is_file() {
        return Err(Box::new(refuse(StatusCode::NOT_FOUND, "no such box")));
    }
    Ok(())
}

async fn verify(State(state): State<AppState>, headers: HeaderMap, uri: Uri, AxPath(id): AxPath<String>) -> Response {
    if let Err(r) = owner_gate(&state, &headers, &uri, "verify a box").and_then(|_| known_box(&id)) {
        return *r;
    }
    run_box("verify", &id, vec!["verify".into(), id.clone(), "--json".into()], vec![], None, 180).await
}

async fn down(State(state): State<AppState>, headers: HeaderMap, uri: Uri, AxPath(id): AxPath<String>) -> Response {
    if let Err(r) = owner_gate(&state, &headers, &uri, "end a box").and_then(|_| known_box(&id)) {
        return *r;
    }
    super::ops::start_response(&state, super::ops::Spec {
        kind: "box.down", key: &id, title: format!("End box {id}"), open: "#view=boxes", params: Value::Null,
    }).await
}

async fn exec(State(state): State<AppState>, headers: HeaderMap, uri: Uri, AxPath(id): AxPath<String>, Json(body): Json<Value>) -> Response {
    if let Err(r) = owner_gate(&state, &headers, &uri, "run a command on a box").and_then(|_| known_box(&id)) {
        return *r;
    }
    let command = body["command"].as_str().unwrap_or("").trim().to_string();
    if command.is_empty() || command.len() > 4000 {
        return refuse(StatusCode::BAD_REQUEST, "command must be 1 to 4000 characters");
    }
    run_box("exec", &id, vec!["ssh".into(), id.clone(), "--".into(), "bash".into(), "-lc".into(), command], vec![], None, 300).await
}

/// The worker's settings for `amux box`, resolved the way every scoped key is, so a group
/// that set AMUX_BOX_PROJECT or AMUX_BOX_CAP_CHECK applies to boxes started from the tab.
pub(crate) fn box_env(home: &Path, worker: &str) -> Vec<(String, String)> {
    BOX_KEYS
        .iter()
        .filter_map(|k| crate::integrations::computer::scoped(home, worker, k).map(|v| (k.to_string(), v)))
        .collect()
}

/// `POST /api/boxes/quote {owner, size, ttl, standard}`: `amux box quote` with that worker's
/// settings, for the New box form's live price. Reads the price catalog; makes nothing.
async fn quote(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Json(body): Json<Value>) -> Response {
    if let Err(r) = owner_gate(&state, &headers, &uri, "price a box") {
        return *r;
    }
    let home = crate::config::amux_home();
    let owner = body["owner"].as_str().unwrap_or("").trim().to_string();
    let mut args: Vec<String> = vec!["quote".into()];
    for (field, flag) in [("size", "--size"), ("ttl", "--ttl")] {
        if let Some(v) = body[field].as_str().map(str::trim).filter(|v| !v.is_empty()) {
            if v.starts_with('-') || v.len() > 64 {
                return refuse(StatusCode::BAD_REQUEST, &format!("{field} is not a size or a duration"));
            }
            args.push(flag.into());
            args.push(v.to_string());
        }
    }
    if body["standard"] == json!(true) {
        args.push("--standard".into());
    }
    let envs = box_env(&home, &owner);
    match place_args(&home, &envs, &body) {
        Ok(p) => args.extend(p),
        Err(why) => return refuse(StatusCode::CONFLICT, why),
    }
    run_box("quote", &owner, args, envs, None, 60).await
}

async fn start(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Json(body): Json<Value>) -> Response {
    if let Err(r) = owner_gate(&state, &headers, &uri, "start a box") {
        return *r;
    }
    let home = crate::config::amux_home();
    let owner = body["owner"].as_str().unwrap_or("").trim().to_string();
    let goal = body["goal"].as_str().unwrap_or("").trim().to_string();
    let env_path = home.join("sessions").join(format!("{owner}.env"));
    if owner.is_empty() || owner.contains('/') || !env_path.is_file() {
        return refuse(StatusCode::BAD_REQUEST, "owner must be an existing worker");
    }
    if goal.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "a box needs a goal");
    }
    let mut args: Vec<String> = vec!["up".into(), "--owner".into(), owner.clone(), "--goal".into(), goal];
    for (field, flag) in [("ttl", "--ttl"), ("size", "--size"), ("check", "--check")] {
        if let Some(v) = body[field].as_str().map(str::trim).filter(|v| !v.is_empty()) {
            args.push(flag.into());
            args.push(v.to_string());
        }
    }
    // What the box brings: grants (secret:, github:, bucket:, ...), folders from this
    // machine's disk (--dir PATH[:DEST]) and repos (--repo owner/name[:DEST]).
    for (field, flag) in [("grants", "--grant"), ("dirs", "--dir"), ("repos", "--repo")] {
        for v in body[field].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::trim).filter(|v| !v.is_empty()) {
            if v.starts_with('-') {
                return refuse(StatusCode::BAD_REQUEST, &format!("{field} entries cannot start with '-'"));
            }
            args.push(flag.into());
            args.push(v.to_string());
        }
    }
    if body["standard"] == json!(true) {
        args.push("--standard".into());
    }
    let envs = box_env(&home, &owner);
    match place_args(&home, &envs, &body) {
        Ok(p) => args.extend(p),
        Err(why) => return refuse(StatusCode::CONFLICT, why),
    }
    // The same box asked for twice while the first is being made is one box.
    let key = format!("{owner}: {}", args[1..].join(" "));
    super::ops::start_response(&state, super::ops::Spec {
        kind: "box.up", key: &key, title: format!("Start a box for {owner}"), open: "#view=boxes", params: json!({"owner": owner, "args": args}),
    }).await
}

/// The box settings in effect for `worker`, or for everyone when no worker is chosen. With no worker
/// ("All workers") the lane resolver reads no scope file, so settings set for everyone in amux.env
/// read as unset and the tab said "No cloud project is set" while boxes were being made (Box tab
/// e2e, 2026-12-15). The global layer and server.env count too.
fn configured_keys(home: &std::path::Path, worker: Option<&str>) -> Vec<&'static str> {
    let global = crate::config::parse_env_file(&home.join("amux.env"));
    let server = crate::config::parse_env_file(&home.join("server.env"));
    BOX_KEYS
        .iter()
        .copied()
        .filter(|k| {
            crate::integrations::computer::scoped(home, worker.unwrap_or(""), k).is_some()
                || (worker.is_none()
                    && [global.get(*k), server.get(*k)].into_iter().flatten().any(|v| !v.trim().is_empty()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_box_goes_to_the_place_that_was_chosen_and_never_to_one_that_does_not_exist() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let e = |k: &str, v: &str| vec![(k.to_string(), v.to_string())];
        assert!(place_args(h, &[], &json!({})).is_err(), "nothing says where");
        assert_eq!(place_args(h, &e("AMUX_BOX_PROJECT", "p"), &json!({})), Ok(vec![]), "as before places existed");
        assert_eq!(place_args(h, &e("AMUX_BOX_PLACE", "acme"), &json!({})), Ok(vec![]), "the command reads the setting itself");
        assert!(place_args(h, &e("AMUX_BOX_PROJECT", "p"), &json!({"place": "acme"})).is_err());
        std::fs::create_dir_all(h.join("boxes")).unwrap();
        std::fs::write(h.join("boxes/places.json"), r#"{"acme":{"provider":"aws","title":"Acme (their AWS)","settings":{"AMUX_BOX_AWS_EXTERNAL_ID":"word"}}}"#).unwrap();
        assert_eq!(place_args(h, &[], &json!({"place": "acme"})), Ok(vec!["--place".to_string(), "acme".to_string()]));
        let p = places(&h.join("boxes"));
        assert_eq!(p[0]["title"], "Acme (their AWS)");
        assert!(!p[0].to_string().contains("word"), "a place's settings are not sent to the page");
    }

    #[test]
    fn settings_set_for_everyone_count_when_no_worker_is_chosen() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        assert!(!configured_keys(h, None).contains(&"AMUX_BOX_PROJECT"), "nothing set: not set");
        write(&h.join("amux.env"), "AMUX_BOX_PROJECT=p1\n");
        assert!(configured_keys(h, None).contains(&"AMUX_BOX_PROJECT"), "global amux.env counts for All workers");
        write(&h.join("sessions/w1.env"), "CC_TAGS=ci\n");
        assert!(configured_keys(h, Some("w1")).contains(&"AMUX_BOX_PROJECT"), "and for a worker under it");
    }

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    #[test]
    fn boxes_group_by_their_owners_groups_and_report_time_and_cost() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        write(&h.join("sessions/bench.env"), "CC_TAGS=ci,mongo\n");
        write(&h.join("sessions/other.env"), "CC_TAGS=gtm\n");
        let dir = h.join("boxes");
        let now = now_s();
        write(&dir.join("box-bench-aaaaaa.json"), &json!({"id": "box-bench-aaaaaa", "owner": "bench", "state": "running",
            "created": now - 7200, "expires": now + 3600, "quote": {"usd_hour": 0.5, "measured": true}}).to_string());
        write(&dir.join("box-other-bbbbbb.json"), &json!({"id": "box-other-bbbbbb", "owner": "other", "state": "deleted",
            "created": now - 7200, "expires": now - 3600, "receipt": {"ended": now - 3600}, "quote": {}}).to_string());
        write(&dir.join("box-bench-aaaaaa.goal.txt"), "not a record");
        let all = read_boxes(h, &dir);
        assert_eq!(all.len(), 2, "two records, the goal file is not one");
        let bench = all.iter().find(|b| b["owner"] == "bench").unwrap();
        assert_eq!(bench["groups"], json!(["ci", "mongo"]));
        assert_eq!(bench["live"], json!(true));
        assert!((3590..=3600).contains(&bench["left_s"].as_i64().unwrap()));
        assert_eq!(bench["usd_so_far"], json!(1.0), "two hours at 0.50");
        let other = all.iter().find(|b| b["owner"] == "other").unwrap();
        assert_eq!(other["left_s"], json!(0));
        assert_eq!(other["usd_so_far"], Value::Null, "no price: no number, never 0");
        assert!(all.iter().filter(|b| matches(b, None, Some("mongo"))).all(|b| b["owner"] == "bench"));
        assert_eq!(all.iter().filter(|b| matches(b, Some("other"), None)).count(), 1);
        assert_eq!(all.iter().filter(|b| matches(b, None, Some("nope"))).count(), 0);
    }

    #[test]
    fn health_chips_come_from_the_last_verify_and_name_what_failed() {
        assert_eq!(health_chips(&Value::Null)["measured"], json!(false), "never verified: no chips, said so");
        let v = json!({"ok": false, "at": 5, "checks": [
            {"name": "door ready over the tunnel (/_door/status, the amux.io/start check)", "ok": true, "detail": ""},
            {"name": "no public IP", "ok": true, "detail": ""},
            {"name": "nothing but sshd listens off loopback", "ok": false, "detail": "0.0.0.0:80"},
            {"name": "claude CLI installed", "ok": true, "detail": "installed"},
            {"name": "Claude accounts signed in", "ok": true, "detail": "8 of 8"},
            {"name": "gemini CLI installed", "ok": true, "detail": ""},
            {"name": "gemini signed in as it is here", "ok": false, "detail": "box: no; here: signed in"}],
            "providers": {"claude_accounts": {"signed_on_box": 8, "local": 8}}});
        let h = health_chips(&v);
        let by = |k: &str| h["chips"].as_array().unwrap().iter().find(|c| c["key"] == k).unwrap().clone();
        assert_eq!(by("ready")["ok"], json!(true));
        assert_eq!(by("private")["ok"], json!(false));
        assert!(by("private")["detail"].as_str().unwrap().contains("0.0.0.0:80"));
        assert_eq!(by("claude")["label"], json!("claude 8/8"));
        assert_eq!(by("claude")["ok"], json!(true));
        assert_eq!(by("gemini")["ok"], json!(false));
        assert!(h["chips"].as_array().unwrap().iter().all(|c| c["key"] != "grok"), "grok is never a box chip");
        assert_eq!(by("codex")["ok"], Value::Null, "a provider the verify never checked is unmeasured, not red");
    }

    #[test]
    fn grants_read_as_their_receipt_labels() {
        let g = [json!({"kind": "secret", "secret": "hf", "secret_project": "p2"}), json!({"kind": "github", "repo": "mixpeek/mixpeek", "mode": "push"}),
                 json!({"kind": "bucket", "bucket": "b", "role": "roles/storage.objectAdmin"}), json!({"kind": "role", "role": "roles/viewer"})];
        let l: Vec<String> = g.iter().map(grant_label).collect();
        assert_eq!(l, vec!["secret:hf@p2", "github:mixpeek/mixpeek:push", "bucket:b:objectAdmin", "role:roles/viewer"]);
    }

    #[test]
    fn a_box_id_is_never_a_path_or_a_flag() {
        assert!(valid_id("box-bench-1a2b3c"));
        for bad in ["box-../../etc", "--help", "box-A", "box-x/y", "x-box", &format!("box-{}", "a".repeat(70))] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn receipts_read_newest_first() {
        let d = tempfile::tempdir().unwrap();
        write(&d.path().join("receipts.jsonl"), "{\"id\":\"box-a\",\"usd\":1.0}\n{\"id\":\"box-b\",\"usd\":null}\nnot json\n");
        let r = read_receipts(d.path());
        assert_eq!(r.iter().map(|x| x["id"].as_str().unwrap()).collect::<Vec<_>>(), vec!["box-b", "box-a"]);
    }
}
