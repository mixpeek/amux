//! `POST /api/workspace/plan`: the plan New worker and Describe what you want
//! show before anything is created (owner, 2026-12-24: "it should be the same
//! flow ... maps to amux primitives across worker group schedulers etc. and
//! does so in accordance with best practices").
//!
//! The helper model reads the request and `docs/spec/workspace-organization.md`
//! (compiled in, so a change to the spec changes the planner on the next build)
//! and proposes workers (permanent, or Home Work items), groups, schedules,
//! board cards and the steps that wait on the owner. It creates nothing: the
//! dialog applies a plan through the existing endpoints when the person
//! presses Apply.
//!
//! Every name the model gives is checked here against the spec's rules, and
//! each change or warning is reported in `corrections` with its WS rule id
//! (ethos rule 4: a plan the server rewrote must not look like one the model
//! got right). `fresh: true` plans as for a workspace with no workers yet,
//! which is what the eval in `tests/workspace-eval/` uses.

use super::orchestrate::RosterEntry;
use super::outcome_plan::{self, Place};
use super::AppState;
use crate::runtime_jobs::scheduler::{fires_per_day, ScheduleExpr};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/workspace/plan", post(plan))
}

/// The normative spec the planner follows, verbatim.
pub(crate) const SPEC: &str = include_str!("../../../../docs/spec/workspace-organization.md");

const MAX_WORKERS: usize = 8;
const MAX_SCHEDULES: usize = 10;
const MAX_CARDS: usize = 12;
const MAX_GROUPS_PER_WORKER: usize = 2;
const ROSTER_MAX: usize = 300;
const DESC_MAX: usize = 140;
/// Statuses a planned card may start in. `needsyou` only with a boundary ask (WS-19).
const CARD_STATUSES: &[&str] = &["todo", "backlog", "needsyou"];

/// The rule ids the spec defines (`**WS-n.`), so a plan can cite only real ones.
pub(crate) fn spec_rule_ids(spec: &str) -> BTreeSet<String> {
    spec.split("**WS-")
        .skip(1)
        .filter_map(|rest| {
            let n: String = rest.chars().take_while(char::is_ascii_digit).collect();
            (!n.is_empty() && rest[n.len()..].starts_with('.')).then(|| format!("WS-{n}"))
        })
        .collect()
}

pub(crate) fn build_prompt(text: &str, roster: &[RosterEntry], places: &BTreeMap<String, Place>, now: &str) -> String {
    let mut p = String::from(
        "You plan how amux should be set up for a person's request. amux is organized by the spec \
         below: follow it exactly, use only the primitives it names, and cite in \"rules\" every WS id \
         your plan relies on. Decide ONE decision:\n\
         - \"plan\": propose workers, groups, schedules, cards and owner-held steps.\n\
         - \"send\": an existing worker below already owns exactly this lane (WS-5); name it.\n\
         - \"ask\": the request needs the owner first: it spends money (WS-21), or it is too vague to \
         say what outcome is wanted (WS-22). Put one direct question in \"question\" and plan nothing.\n\
         Key rules, in short: one permanent worker per lane of ownership (WS-2); one-off bounded work \
         is a Home Work item, kind \"work\", with no schedules, groups or cards (WS-4); a group only when \
         two or more workers share a domain, open only for intake such as a shared queue (WS-7, WS-8); \
         kind \"shell\" for any schedule that needs no judgment, and a check that should cost nothing \
         unless it fails is shell (WS-10, WS-12); a \"tmux\" schedule firing more than 4 times a day must \
         set \"when\" to a shell command that exits 0 only when there is something to do, and \"when\" is \
         never set on shell (WS-11); a one-time follow-up uses \"once\" (local YYYY-MM-DDTHH:MM) and no \
         schedule_expr, and a temporary check sets \"until\" (a datetime or a delay like \"14d\") or \
         max_runs (WS-13); a schedule fired by an event sets trigger_cooldown in seconds (WS-14); outbound \
         to anyone outside the company is drafted and listed in held_for_owner, never sent (WS-20); a long \
         goal sets goal and goal_check (a shell command that exits 0 when the goal is met) on its worker \
         (WS-23). Cards use the spec's types and start in todo.\n\
         schedule_expr forms: \"every 15m\", \"every 1h\", \"daily at 09:00\", \"every weekday at 08:00\", \
         \"weekly on Monday at 09:00\", \"monthly on 1 at 09:00\", or 5-field cron.\n\
         Reply with ONLY a JSON object:\n\
         {\"decision\":\"plan|send|ask\",\"summary\":\"one plain sentence\",\"question\":\"\",\
         \"send\":{\"worker\":\"\",\"why\":\"\"},\
         \"workers\":[{\"name\":\"two-word-name\",\"kind\":\"worker|work\",\"desc\":\"what it owns, one line\",\
         \"dir\":\"\",\"groups\":[],\"worker_type\":\"chat|coding\",\"prompt\":\"its first instruction\",\
         \"goal\":\"\",\"goal_check\":\"\"}],\
         \"groups\":[{\"name\":\"\",\"purpose\":\"\",\"open\":false}],\
         \"schedules\":[{\"worker\":\"\",\"title\":\"\",\"kind\":\"shell|tmux\",\"schedule_expr\":\"\",\"once\":\"\",\
         \"when\":\"\",\"until\":\"\",\"max_runs\":0,\"trigger_cooldown\":0,\"command\":\"\"}],\
         \"cards\":[{\"worker\":\"\",\"title\":\"\",\"type\":\"\",\"status\":\"todo\"}],\
         \"held_for_owner\":[{\"what\":\"\",\"why\":\"\",\"ask_type\":\"customer_outbound|budget|credential|decision\"}],\
         \"rules\":[\"WS-n\"]}\n\n",
    );
    p.push_str(&format!("NOW: {now} (local time)\n\nSPEC:\n{SPEC}\n\nREQUEST:\n{}\n\n", text.trim()));
    p.push_str("EXISTING WORKERS (send only when one already owns exactly this lane):\n");
    let routable: Vec<&RosterEntry> = roster.iter().filter(|w| !w.isolated).take(ROSTER_MAX).collect();
    if routable.is_empty() {
        p.push_str("(none: this is a new workspace)\n");
    }
    for w in routable {
        let d: String = w.desc.trim().chars().take(100).collect();
        p.push_str(&format!("- {} [{}] {}\n", w.name, w.groups.join(", "), if d.is_empty() { "(no description)" } else { &d }));
    }
    p.push_str("\nDIRECTORIES a coding worker may use (copy one exactly, or leave dir empty):\n");
    for (path, _) in places.iter().take(80) {
        p.push_str(&format!("- {path}\n"));
    }
    p
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn items(v: &Value, k: &str) -> Vec<Value> {
    v.get(k).and_then(Value::as_array).cloned().unwrap_or_default()
}

fn int(v: &Value, k: &str) -> i64 {
    v.get(k).and_then(|x| x.as_i64().or_else(|| x.as_str().and_then(|s| s.trim().parse().ok()))).unwrap_or(0)
}

/// A group name: the same shape as a worker name.
fn clean_group(raw: &str) -> Option<String> {
    outcome_plan::clean_name(raw)
}

/// What the validator changed or flags, each with the rule it applied.
#[derive(Debug, Default)]
pub(crate) struct Corrections(Vec<Value>);

impl Corrections {
    fn add(&mut self, rule: &str, what: impl Into<String>, fixed: bool) {
        self.0.push(json!({"rule": rule, "what": what.into(), "fixed": fixed}));
    }
    pub fn to_json(&self) -> Value {
        json!(self.0)
    }
    #[cfg(test)]
    fn rules(&self) -> Vec<String> {
        self.0.iter().map(|c| s(c, "rule")).collect()
    }
}

/// What the validator needs to know about the host.
pub(crate) struct Host<'a> {
    pub roster: &'a [RosterEntry],
    pub places: &'a BTreeMap<String, Place>,
    pub taken: &'a BTreeSet<String>,
    pub fresh: bool,
    pub when_ok: &'a dyn Fn(&str) -> bool,
}

/// Turn the model's JSON into a plan every name in which exists and every
/// schedule of which keeps the spec's scheduling rules.
pub(crate) fn validate(raw: &Value, text: &str, host: &Host) -> (Value, Corrections) {
    let mut c = Corrections::default();
    let known_rules = spec_rule_ids(SPEC);
    let mut decision = s(raw, "decision").to_lowercase();
    let summary: String = s(raw, "summary").chars().take(300).collect();
    let mut question = s(raw, "question");
    let mut send = Value::Null;

    if decision == "send" {
        let w = raw.get("send").map(|x| s(x, "worker")).unwrap_or_default();
        let why = raw.get("send").map(|x| s(x, "why")).unwrap_or_default();
        match host.roster.iter().find(|e| e.name == w) {
            Some(e) if !e.isolated && !host.fresh => send = json!({"worker": w, "why": why}),
            Some(e) if e.isolated => {
                c.add("WS-25", format!("{w} is isolated, so nothing is routed to it; planned instead"), true);
                decision = "plan".into();
            }
            _ => {
                c.add("WS-5", format!("send named {w:?}, which is not an existing worker; planned instead"), true);
                decision = "plan".into();
            }
        }
    }
    if decision == "ask" && question.is_empty() {
        question = "What outcome do you want, and how will you know it is done?".into();
        c.add("WS-22", "ask had no question; a generic one was put in", true);
    }
    if !["plan", "send", "ask"].contains(&decision.as_str()) {
        c.add("WS-22", format!("unknown decision {decision:?}; read as plan"), true);
        decision = "plan".into();
    }

    // Workers: names cleaned and made unique; a rename table so schedules and
    // cards that name the model's spelling still find their worker.
    let mut taken = host.taken.clone();
    let mut renames: BTreeMap<String, String> = BTreeMap::new();
    let mut workers: Vec<Map<String, Value>> = vec![];
    let planning = decision == "plan";
    let raw_workers = if planning { items(raw, "workers") } else { vec![] };
    if raw_workers.len() > MAX_WORKERS {
        c.add("WS-2", format!("{} workers proposed; kept the first {MAX_WORKERS}", raw_workers.len()), true);
    }
    for w in raw_workers.iter().take(MAX_WORKERS) {
        let asked = s(w, "name");
        let base = outcome_plan::clean_name(&asked).unwrap_or_else(|| outcome_plan::fallback_name(text));
        let name = outcome_plan::unique(&base, &taken);
        taken.insert(name.clone());
        if !asked.is_empty() {
            renames.insert(asked.clone(), name.clone());
        }
        renames.insert(base.clone(), name.clone());
        let kind = if s(w, "kind").eq_ignore_ascii_case("work") { "work" } else { "worker" };
        let dir = s(w, "dir").trim_end_matches('/').to_string();
        let dir = if dir.is_empty() || host.places.contains_key(&dir) {
            dir
        } else {
            c.add("WS-6", format!("{name}: directory {dir} does not exist here; left empty"), true);
            String::new()
        };
        let mut wtype = s(w, "worker_type").to_lowercase();
        if !super::intent::CREATE_TYPES.contains(&wtype.as_str()) {
            wtype = if dir.is_empty() { "chat".into() } else { "coding".into() };
        }
        let mut groups: Vec<String> = vec![];
        for g in items(w, "groups").iter().filter_map(Value::as_str).filter_map(clean_group) {
            if !groups.contains(&g) {
                groups.push(g);
            }
        }
        if kind == "work" && !groups.is_empty() {
            c.add("WS-4", format!("{name} is a Work item, which has no groups; dropped {}", groups.join(", ")), true);
            groups.clear();
        }
        if groups.len() > MAX_GROUPS_PER_WORKER {
            c.add("WS-7", format!("{name} was put in {} groups; kept {MAX_GROUPS_PER_WORKER}", groups.len()), true);
            groups.truncate(MAX_GROUPS_PER_WORKER);
        }
        let mut m = Map::new();
        m.insert("name".into(), json!(name));
        m.insert("kind".into(), json!(kind));
        m.insert("desc".into(), json!(s(w, "desc").chars().take(DESC_MAX).collect::<String>()));
        m.insert("dir".into(), json!(dir));
        m.insert("groups".into(), json!(groups));
        m.insert("worker_type".into(), json!(wtype));
        m.insert("prompt".into(), json!(s(w, "prompt").chars().take(4000).collect::<String>()));
        m.insert("goal".into(), json!(s(w, "goal").chars().take(500).collect::<String>()));
        m.insert("goal_check".into(), json!(s(w, "goal_check")));
        workers.push(m);
    }
    let roster_names: BTreeSet<&str> = host.roster.iter().map(|e| e.name.as_str()).collect();
    let resolve = |asked: &str| -> String { renames.get(asked).cloned().unwrap_or_else(|| asked.to_string()) };

    // Schedules.
    let mut schedules: Vec<Value> = vec![];
    for sc in (if planning { items(raw, "schedules") } else { vec![] }).iter().take(MAX_SCHEDULES) {
        let title = { let t = s(sc, "title"); if t.is_empty() { "Scheduled task".to_string() } else { t.chars().take(80).collect() } };
        let mut kind = s(sc, "kind").to_lowercase();
        if kind != "shell" {
            kind = "tmux".into();
        }
        let mut worker = resolve(&s(sc, "worker"));
        // A schedule on a Work item: the item becomes a permanent worker (WS-16, WS-4).
        if let Some(m) = workers.iter_mut().find(|m| m["name"] == json!(worker) && m["kind"] == json!("work")) {
            m.insert("kind".into(), json!("worker"));
            c.add("WS-16", format!("\"{title}\" runs on {worker}, so {worker} is a permanent worker, not a Work item"), true);
        }
        let planned = workers.iter().any(|m| m["name"] == json!(worker));
        if !planned && !roster_names.contains(worker.as_str()) {
            let perm: Vec<&Map<String, Value>> = workers.iter().filter(|m| m["kind"] == json!("worker")).collect();
            if perm.len() == 1 {
                let to = perm[0]["name"].as_str().unwrap_or("").to_string();
                if !worker.is_empty() {
                    c.add("WS-16", format!("\"{title}\" named {worker:?}, which is not in the plan; it runs on {to}"), true);
                }
                worker = to;
            } else if kind == "tmux" {
                c.add("WS-16", format!("\"{title}\" has no permanent worker to run on; dropped"), true);
                continue;
            } else {
                worker = String::new();
            }
        }
        let mut expr = s(sc, "schedule_expr");
        let once = s(sc, "once");
        if !once.is_empty() && !expr.is_empty() {
            c.add("WS-13", format!("\"{title}\" set once and schedule_expr; kept once"), true);
            expr.clear();
        }
        if once.is_empty() && expr.is_empty() {
            c.add("WS-10", format!("\"{title}\" has no schedule_expr or once; dropped"), true);
            continue;
        }
        let per_day = if expr.is_empty() {
            None
        } else {
            match ScheduleExpr::parse(&expr) {
                Ok(p) => fires_per_day(&p),
                Err(_) => {
                    c.add("WS-10", format!("\"{title}\": {expr:?} is not a schedule expression amux reads; dropped"), true);
                    continue;
                }
            }
        };
        let mut when = s(sc, "when");
        if kind == "shell" && !when.is_empty() {
            c.add("WS-11", format!("\"{title}\" is shell, which tests its own condition; dropped its when"), true);
            when.clear();
        }
        if !when.is_empty() && !(host.when_ok)(&when) {
            c.add("WS-11", format!("\"{title}\": when {when:?} is not valid bash; dropped"), true);
            when.clear();
        }
        let frequent = kind == "tmux" && per_day.is_some_and(|d| d > super::schedules::MODEL_FIRES_ADVICE_PER_DAY);
        if frequent && when.is_empty() {
            c.add("WS-11", format!(
                "\"{title}\" wakes a model ~{:.0} times a day with no when gate: add one, or make it shell",
                per_day.unwrap_or(0.0)), false);
        }
        let max_runs = int(sc, "max_runs");
        let cooldown = int(sc, "trigger_cooldown");
        let mut o = json!({
            "worker": worker, "title": title, "kind": kind, "schedule_expr": expr, "once": once,
            "when": when, "until": s(sc, "until"),
            "command": s(sc, "command").chars().take(2000).collect::<String>(),
            "fires_per_day": per_day.map(|d| (d * 100.0).round() / 100.0),
            "needs_when": frequent && when.is_empty(),
        });
        if max_runs > 0 {
            o["max_runs"] = json!(max_runs);
        }
        if cooldown > 0 {
            o["trigger_cooldown"] = json!(cooldown);
        }
        schedules.push(o);
    }

    // Cards: on a permanent worker, a known type, a status the board accepts.
    let mut cards: Vec<Value> = vec![];
    for cd in (if planning { items(raw, "cards") } else { vec![] }).iter().take(MAX_CARDS) {
        let title: String = s(cd, "title").chars().take(120).collect();
        if title.is_empty() {
            continue;
        }
        let worker = resolve(&s(cd, "worker"));
        let on_work = workers.iter().any(|m| m["name"] == json!(worker) && m["kind"] == json!("work"));
        if on_work {
            c.add("WS-4", format!("card \"{title}\" was on Work item {worker}, which has no board; dropped"), true);
            continue;
        }
        let mut ty = s(cd, "type").to_lowercase();
        if !crate::db::board_store::KNOWN_TYPES.contains(&ty.as_str()) {
            c.add("WS-17", format!("card \"{title}\": type {ty:?} is not a board type; set to chore"), true);
            ty = "chore".into();
        }
        let mut status = s(cd, "status").to_lowercase();
        if !CARD_STATUSES.contains(&status.as_str()) {
            status = "todo".into();
        }
        let ask_type = s(cd, "ask_type").to_lowercase();
        if status == "needsyou" && !crate::db::board_store::ASK_TYPE_HELP.iter().any(|(k, _)| *k == ask_type) {
            c.add("WS-19", format!("card \"{title}\" parked in needsyou with no owner-boundary ask; set to todo"), true);
            status = "todo".into();
        }
        cards.push(json!({"worker": worker, "title": title, "type": ty, "status": status, "ask_type": ask_type}));
    }

    // Groups: every group a worker is in, with the model's purpose and open
    // flag; a group with no member is dropped (WS-7).
    let described: BTreeMap<String, Value> = items(raw, "groups")
        .into_iter()
        .filter_map(|g| clean_group(&s(&g, "name")).map(|n| (n, g)))
        .collect();
    let mut groups: Vec<Value> = vec![];
    let mut seen = BTreeSet::new();
    for m in &workers {
        for g in m["groups"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if seen.insert(g.to_string()) {
                let d = described.get(g);
                groups.push(json!({
                    "name": g,
                    "purpose": d.map(|d| s(d, "purpose")).unwrap_or_default(),
                    "open": d.and_then(|d| d.get("open")).and_then(Value::as_bool).unwrap_or(false),
                    "members": workers.iter().filter(|w| w["groups"].as_array().is_some_and(|a| a.contains(&json!(g)))).count(),
                }));
            }
        }
    }
    for n in described.keys().filter(|n| !seen.contains(*n)) {
        if planning {
            c.add("WS-7", format!("group {n} has no worker in it; dropped"), true);
        }
    }

    let held: Vec<Value> = if decision == "ask" {
        vec![]
    } else {
        items(raw, "held_for_owner")
            .iter()
            .filter(|h| !s(h, "what").is_empty())
            .take(10)
            .map(|h| json!({"what": s(h, "what"), "why": s(h, "why"), "ask_type": s(h, "ask_type").to_lowercase()}))
            .collect()
    };
    let rules: Vec<String> = items(raw, "rules")
        .iter()
        .filter_map(Value::as_str)
        .map(|r| r.trim().to_uppercase())
        .filter(|r| known_rules.contains(r))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if planning && workers.is_empty() && schedules.is_empty() {
        c.add("WS-22", "the plan had nothing in it; read as a question", true);
        decision = "ask".into();
        if question.is_empty() {
            question = "What outcome do you want, and how will you know it is done?".into();
        }
    }
    let plan = json!({
        "decision": decision,
        "summary": summary,
        "question": if decision == "ask" { question } else { String::new() },
        "send": send,
        "workers": if decision == "plan" { json!(workers) } else { json!([]) },
        "groups": if decision == "plan" { json!(groups) } else { json!([]) },
        "schedules": if decision == "plan" { json!(schedules) } else { json!([]) },
        "cards": if decision == "plan" { json!(cards) } else { json!([]) },
        "held_for_owner": held,
        "rules": rules,
    });
    (plan, c)
}

/// The plan when no model answered: one Home Work item on the request's own
/// words, the smallest fit (WS-22), said through `fallback_reason`.
pub(crate) fn fallback_plan(text: &str, taken: &BTreeSet<String>) -> Value {
    let name = outcome_plan::unique(&outcome_plan::fallback_name(text), taken);
    json!({
        "decision": "plan", "summary": "Started as one piece of work, since the planner could not decide.",
        "question": "", "send": null,
        "workers": [{"name": name, "kind": "work", "desc": "", "dir": "", "groups": [], "worker_type": "chat",
            "prompt": text.trim(), "goal": "", "goal_check": ""}],
        "groups": [], "schedules": [], "cards": [], "held_for_owner": [], "rules": ["WS-22"],
    })
}

fn dirs_home() -> std::path::PathBuf {
    std::env::var("HOME").map(std::path::PathBuf::from).unwrap_or_else(|_| std::path::PathBuf::from("/"))
}

pub(crate) async fn plan_workspace(text: &str, fresh: bool) -> Value {
    let started = std::time::Instant::now();
    let home = crate::config::amux_home();
    let roster = if fresh { vec![] } else { super::orchestrate::roster_entries(&home) };
    let places = outcome_plan::candidate_dirs(&home, &dirs_home());
    let taken = outcome_plan::taken_names(&home);
    let now = chrono::Local::now().format("%Y-%m-%dT%H:%M %A").to_string();
    let prompt = build_prompt(text, &roster, &places, &now);
    let model_started = std::time::Instant::now();
    let answered = super::lookup::helper_answer(&prompt).await;
    // Built after the await: Host holds a &dyn Fn, which is not Send, and the
    // route's future must be.
    let when_ok = |w: &str| crate::runtime_jobs::schedule_check::validate(Some(w)).is_ok();
    let host = Host { roster: &roster, places: &places, taken: &taken, fresh, when_ok: &when_ok };
    let (via, mut plan, corrections, fallback_reason) = match answered {
        Ok((via, answer)) => match super::intent::parse_object(&answer) {
            Some(raw) => {
                let (p, c) = validate(&raw, text, &host);
                (via, p, c, None)
            }
            None => (via, fallback_plan(text, &taken), Corrections::default(),
                Some(format!("the planner's answer was not JSON: {}", answer.chars().take(200).collect::<String>()))),
        },
        Err((_, e)) => ("none".to_string(), fallback_plan(text, &taken), Corrections::default(), Some(e)),
    };
    let model_ms = model_started.elapsed().as_millis() as u64;
    let n_corr = corrections.0.len();
    if let Some(why) = &fallback_reason {
        tracing::warn!(error = %why, measured = true, n_considered = roster.len(), verdict = "workspace_plan_fallback",
            "workspace plan: the planner did not decide; one Work item is proposed from the request's words");
    }
    tracing::info!(decision = %plan["decision"].as_str().unwrap_or(""), via = %via, model_ms, corrections = n_corr,
        workers = plan["workers"].as_array().map_or(0, Vec::len), schedules = plan["schedules"].as_array().map_or(0, Vec::len),
        measured = true, n_considered = roster.len(), verdict = "workspace_planned", "workspace plan: planned a request");
    plan["measured"] = json!(true);
    plan["n_considered"] = json!(roster.len());
    plan["fresh"] = json!(fresh);
    plan["via"] = json!(via);
    plan["model_ms"] = json!(model_ms);
    plan["took_ms"] = json!(started.elapsed().as_millis() as u64);
    plan["corrections"] = corrections.to_json();
    plan["fallback_reason"] = json!(fallback_reason);
    plan["spec"] = json!("docs/spec/workspace-organization.md");
    plan
}

async fn plan(State(_state): State<AppState>, Json(body): Json<Value>) -> Response {
    let text = body["text"].as_str().unwrap_or("").trim().to_string();
    if text.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "say what you want first"}))).into_response();
    }
    let fresh = body["fresh"].as_bool().unwrap_or(false);
    let mut v = plan_workspace(&text, fresh).await;
    v["sources"] = json!([{"kind": "request", "text": text}]);
    Json(v).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host<'a>(roster: &'a [RosterEntry], places: &'a BTreeMap<String, Place>, taken: &'a BTreeSet<String>) -> Host<'a> {
        Host { roster, places, taken, fresh: false, when_ok: &|w: &str| !w.contains('(') }
    }

    fn run(raw: Value) -> (Value, Vec<String>) {
        let (r, p, t) = (vec![RosterEntry { name: "ops".into(), ..Default::default() }], BTreeMap::new(), BTreeSet::new());
        let (plan, c) = validate(&raw, "do the thing", &host(&r, &p, &t));
        (plan, c.rules())
    }

    #[test]
    fn the_spec_defines_the_rules_the_planner_cites() {
        let ids = spec_rule_ids(SPEC);
        for id in ["WS-1", "WS-2", "WS-4", "WS-11", "WS-13", "WS-19", "WS-20", "WS-21", "WS-22", "WS-23"] {
            assert!(ids.contains(id), "{id} missing from the spec");
        }
        assert!(!ids.contains("WS-0"));
    }

    #[test]
    fn a_frequent_model_schedule_with_no_when_is_flagged_and_a_gated_one_is_not() {
        let (plan, rules) = run(json!({"decision": "plan", "workers": [{"name": "watch", "kind": "worker"}],
            "schedules": [
                {"worker": "watch", "title": "poll", "kind": "tmux", "schedule_expr": "every 1h"},
                {"worker": "watch", "title": "gated", "kind": "tmux", "schedule_expr": "every 1h", "when": "test -f /tmp/x"},
                {"worker": "watch", "title": "daily", "kind": "tmux", "schedule_expr": "daily at 09:00"}]}));
        assert_eq!(rules.iter().filter(|r| *r == "WS-11").count(), 1, "{rules:?}");
        let s = plan["schedules"].as_array().unwrap();
        assert_eq!((s[0]["needs_when"].clone(), s[1]["needs_when"].clone(), s[2]["needs_when"].clone()),
            (json!(true), json!(false), json!(false)));
    }

    #[test]
    fn when_on_shell_is_dropped_and_once_wins_over_an_expression() {
        let (plan, rules) = run(json!({"decision": "plan", "workers": [{"name": "w1"}],
            "schedules": [{"worker": "w1", "title": "a", "kind": "shell", "schedule_expr": "every 5m", "when": "true"},
                          {"worker": "w1", "title": "b", "kind": "tmux", "schedule_expr": "daily at 09:00", "once": "2026-12-25T15:00"}]}));
        let s = plan["schedules"].as_array().unwrap();
        assert_eq!(s[0]["when"], json!(""));
        assert_eq!((s[1]["once"].clone(), s[1]["schedule_expr"].clone()), (json!("2026-12-25T15:00"), json!("")));
        assert!(rules.contains(&"WS-11".to_string()) && rules.contains(&"WS-13".to_string()), "{rules:?}");
    }

    #[test]
    fn a_schedule_on_a_work_item_makes_it_permanent_and_work_has_no_groups_or_cards() {
        let (plan, rules) = run(json!({"decision": "plan",
            "workers": [{"name": "job", "kind": "work", "groups": ["gtm"]}, {"name": "temp", "kind": "work"}],
            "schedules": [{"worker": "job", "title": "nightly", "kind": "tmux", "schedule_expr": "daily at 02:00"}],
            "cards": [{"worker": "temp", "title": "do it", "type": "code"}]}));
        assert_eq!(plan["workers"][0]["kind"], json!("worker"));
        assert_eq!(plan["workers"][0]["groups"], json!([]));
        assert_eq!(plan["cards"], json!([]));
        for r in ["WS-16", "WS-4"] { assert!(rules.contains(&r.to_string()), "{r}: {rules:?}"); }
    }

    #[test]
    fn groups_are_capped_named_and_counted_and_an_empty_group_is_dropped() {
        let (plan, rules) = run(json!({"decision": "plan",
            "workers": [{"name": "a", "groups": ["Support", "ops", "eng"]}, {"name": "b", "groups": ["support"]}],
            "groups": [{"name": "support", "purpose": "tickets", "open": true}, {"name": "lonely"}]}));
        // Names under two characters are not group names (outcome_plan::clean_name), so the fixture uses real ones.
        assert_eq!(plan["workers"][0]["groups"], json!(["support", "ops"]));
        let g = &plan["groups"][0];
        assert_eq!((g["name"].clone(), g["open"].clone(), g["members"].clone()), (json!("support"), json!(true), json!(2)));
        assert_eq!(rules.iter().filter(|r| *r == "WS-7").count(), 2, "{rules:?}");
    }

    #[test]
    fn cards_get_a_board_type_and_needsyou_only_with_a_boundary_ask() {
        let (plan, rules) = run(json!({"decision": "plan", "workers": [{"name": "w"}],
            "cards": [{"worker": "w", "title": "t1", "type": "feature"},
                      {"worker": "w", "title": "t2", "type": "code", "status": "needsyou"},
                      {"worker": "w", "title": "t3", "type": "decision", "status": "needsyou", "ask_type": "budget"}]}));
        let c = plan["cards"].as_array().unwrap();
        assert_eq!((c[0]["type"].clone(), c[1]["status"].clone(), c[2]["status"].clone()), (json!("chore"), json!("todo"), json!("needsyou")));
        assert!(rules.contains(&"WS-17".to_string()) && rules.contains(&"WS-19".to_string()));
    }

    #[test]
    fn send_reaches_only_a_real_routable_worker_and_ask_plans_nothing() {
        let (plan, _) = run(json!({"decision": "send", "send": {"worker": "ops", "why": "owns prod"}}));
        assert_eq!(plan["send"]["worker"], json!("ops"));
        let (plan, rules) = run(json!({"decision": "send", "send": {"worker": "ghost"}, "workers": [{"name": "w"}]}));
        assert_eq!(plan["decision"], json!("plan"));
        assert!(rules.contains(&"WS-5".to_string()));
        let (plan, _) = run(json!({"decision": "ask", "question": "How much?", "workers": [{"name": "w"}]}));
        assert_eq!((plan["question"].clone(), plan["workers"].clone()), (json!("How much?"), json!([])));
    }

    #[test]
    fn invented_dirs_bad_expressions_and_unknown_rules_are_dropped() {
        let (plan, rules) = run(json!({"decision": "plan", "rules": ["WS-4", "ws-11", "WS-99", "X"],
            "workers": [{"name": "w", "dir": "/nowhere"}],
            "schedules": [{"worker": "w", "title": "bad", "kind": "shell", "schedule_expr": "whenever"}]}));
        assert_eq!(plan["workers"][0]["dir"], json!(""));
        assert_eq!(plan["schedules"], json!([]));
        assert_eq!(plan["rules"], json!(["WS-11", "WS-4"]));
        assert!(rules.contains(&"WS-6".to_string()) && rules.contains(&"WS-10".to_string()));
    }

    #[test]
    fn a_names_collision_renames_and_its_schedules_follow() {
        let (r, p) = (vec![], BTreeMap::new());
        let taken: BTreeSet<String> = ["digest".to_string()].into_iter().collect();
        let raw = json!({"decision": "plan", "workers": [{"name": "digest"}],
            "schedules": [{"worker": "digest", "title": "d", "kind": "tmux", "schedule_expr": "every weekday at 08:00"}]});
        let (plan, _) = validate(&raw, "x", &host(&r, &p, &taken));
        assert_eq!(plan["workers"][0]["name"], json!("digest-2"));
        assert_eq!(plan["schedules"][0]["worker"], json!("digest-2"));
    }

    #[test]
    fn the_prompt_carries_the_spec_and_says_when_the_workspace_is_new() {
        let p = build_prompt("x", &[], &BTreeMap::new(), "2026-12-24T10:00 Thursday");
        assert!(p.contains("**WS-11.") && p.contains("(none: this is a new workspace)") && p.contains("2026-12-24T10:00"));
    }

    /// The eval, through the real planner and the real helper model: plans
    /// every case in tests/workspace-eval/cases.json as a new workspace and
    /// writes them where `node scripts/workspace-eval.mjs --score <file>`
    /// scores them. Ignored because it calls a model; run it with
    /// `WS_EVAL_OUT=<file> ... --lib workspace_plan::tests::eval -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn eval_cases_through_the_real_planner() {
        let cases: Value = serde_json::from_str(
            // Read when it runs: compiled in, every test build needs tests/, which the cloud image does not copy.
            &std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/workspace-eval/cases.json")).unwrap(),
        )
        .unwrap();
        let mut plans = Map::new();
        for c in cases["cases"].as_array().unwrap() {
            let started = std::time::Instant::now();
            let raw = plan_workspace(c["text"].as_str().unwrap(), true).await;
            plans.insert(c["id"].as_str().unwrap().into(),
                json!({"status": 200, "raw": raw, "error": "", "ms": started.elapsed().as_millis() as u64}));
        }
        let out = json!({"endpoint": "workspace", "fresh": true, "via": "cargo test", "roster": [], "plans": plans});
        let path = std::env::var("WS_EVAL_OUT").unwrap_or_else(|_| "/tmp/ws-eval.json".into());
        std::fs::write(&path, serde_json::to_string_pretty(&out).unwrap()).unwrap();
    }
}
