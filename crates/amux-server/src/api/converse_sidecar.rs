//! Converse's `worker_sidecar` tool: the worker's own sidecars (sidecars.rs), by voice.
//!
//! Owner, 2026-12-18: "converse in worker is still buggy ... it can access everything a worker can
//! it can open sidecar review peek outputs everything". The voice had no tool for them, so asked to
//! open one or read what one said it could only guess a route. It runs as the owner, through the
//! same routes the Sidecars tab uses, on this worker only.
//!
//! Verdict: converse_sidecar_used.

use super::converse::urlencode;
use super::AppState;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub(crate) const ACTIONS: &[&str] = &["list", "open", "read", "send", "keys", "stop", "start"];
/// Opening waits this long for the sidecar's CLI to draw its prompt before typing into it.
const READY_WAIT: Duration = Duration::from_secs(60);

pub(crate) fn tool() -> Value {
    json!({
        "type": "function",
        "name": "worker_sidecar",
        "description": "The worker's sidecars, agents in named terminals beside it: list, open one (text starts it on a task), read its output, send it text, press keys, stop or start it. list and read only read.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ACTIONS},
                "name": {"type": "string", "description": "The sidecar's name or id; for open, the new name. May be left out when there is only one."},
                "text": {"type": "string", "description": "open, send: what to tell it"},
                "keys": {"type": "string", "description": "keys: space separated, such as Escape or C-c or Down Enter"},
                "lines": {"type": "number", "description": "read: how many lines, 20 to 400 (default 120)"},
            },
            "required": ["action"],
        },
    })
}

/// What a call asks for, checked before anything is sent.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Ask {
    pub action: String,
    pub name: String,
    pub text: String,
    pub keys: Vec<String>,
    pub lines: usize,
}

pub(crate) fn parse(args: &Value) -> Result<Ask, String> {
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let ask = Ask {
        action: s("action"),
        name: s("name"),
        text: s("text"),
        keys: s("keys").split_whitespace().map(str::to_string).collect(),
        lines: args.get("lines").and_then(Value::as_f64).unwrap_or(120.0).clamp(20.0, 400.0) as usize,
    };
    if !ACTIONS.contains(&ask.action.as_str()) {
        return Err(format!("worker_sidecar has no action {:?}: {}", ask.action, ACTIONS.join(", ")));
    }
    if ask.action == "send" && ask.text.is_empty() {
        return Err("worker_sidecar send needs the text".into());
    }
    if ask.action == "keys" && ask.keys.is_empty() {
        return Err("worker_sidecar keys needs the keys to press".into());
    }
    Ok(ask)
}

/// The sidecar a spoken name means: its id, its exact name, or the one name holding it.
/// A name that fits none or several is answered with the choices, never a guess.
pub(crate) fn pick<'a>(list: &'a [Value], said: &str) -> Result<&'a Value, String> {
    let said = said.to_lowercase();
    let name = |v: &Value| v["name"].as_str().unwrap_or("").to_lowercase();
    let choices = |of: &[&Value]| of.iter().map(|v| format!("{} ({})", v["name"].as_str().unwrap_or(""), v["id"].as_str().unwrap_or(""))).collect::<Vec<_>>().join(", ");
    let all: Vec<&Value> = list.iter().collect();
    if all.is_empty() {
        return Err("this worker has no sidecars; open one first".into());
    }
    if said.is_empty() {
        return if let [one] = all[..] { Ok(one) } else { Err(format!("say which sidecar: {}", choices(&all))) };
    }
    if let Some(v) = all.iter().find(|v| v["id"].as_str() == Some(said.as_str())) {
        return Ok(v);
    }
    let exact: Vec<&Value> = all.iter().copied().filter(|v| name(v) == said).collect();
    let hits = if exact.is_empty() { all.iter().copied().filter(|v| name(v).contains(&said)).collect() } else { exact };
    match hits[..] {
        [one] => Ok(one),
        [] => Err(format!("no sidecar named {said:?}; there are: {}", choices(&all))),
        _ => Err(format!("{} sidecars fit {said:?}, so use an id: {}", hits.len(), choices(&hits))),
    }
}

type Out = (bool, String, u16, Value);

fn refused(code: &str, why: String) -> Out {
    (false, code.to_string(), 0, json!({"error": why, "code": code}))
}

/// The last `lines` lines of a captured screen as words, blank rows at the end left out.
pub(crate) fn tail(raw: &str, lines: usize) -> String {
    let text = super::sidecars::plain(raw);
    let rows: Vec<&str> = text.trim_end().lines().map(str::trim_end).collect();
    rows[rows.len().saturating_sub(lines)..].join("\n")
}

/// Wait until the sidecar's terminal has drawn something and stopped changing.
async fn ready(ident: &[(String, String)], path: &str) -> Result<(), String> {
    let until = Instant::now() + READY_WAIT;
    let mut last = String::new();
    while Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(900)).await;
        let (_, r) = super::discover::local(ident, "GET", &format!("{path}/peek"), None).await;
        let now = tail(r["output"].as_str().unwrap_or(""), 60);
        if r["running"] == true && !now.trim().is_empty() && now == last {
            return Ok(());
        }
        last = now;
    }
    Err(format!("it did not come up within {} seconds", READY_WAIT.as_secs()))
}

pub(crate) async fn run(_state: &AppState, ident: &[(String, String)], worker: &str, ask: &Ask, conversation: Option<&str>) -> Out {
    let out = act(ident, worker, ask, conversation).await;
    tracing::info!(worker, action = %ask.action, ok = out.0, code = %out.1, measured = true, n_considered = 1,
        verdict = "converse_sidecar_used", "[converse] the voice used one of the worker's sidecars");
    out
}

async fn act(ident: &[(String, String)], worker: &str, ask: &Ask, conversation: Option<&str>) -> Out {
    use super::discover::local;
    let base = format!("/api/sessions/{}/sidecars", urlencode(worker));
    let done = |(status, r): (u16, Value), yes: Value| -> Out {
        if (200..300).contains(&status) { (true, String::new(), status, yes) }
        else { (false, r["code"].as_str().unwrap_or("").to_string(), status, json!({"status": status, "error": r["error"], "body": r})) }
    };
    if ask.action == "open" {
        let (status, r) = local(ident, "POST", &base, Some(json!({"name": ask.name, "conversation": conversation}))).await;
        if !(200..300).contains(&status) {
            return done((status, r), Value::Null);
        }
        let (id, name) = (r["sidecar"]["id"].as_str().unwrap_or("").to_string(), r["sidecar"]["name"].clone());
        if ask.text.is_empty() {
            return (true, String::new(), status, json!({"opened": name, "id": id, "starting": true}));
        }
        let path = format!("{base}/{id}");
        if let Err(why) = ready(ident, &path).await {
            return (false, "converse_sidecar_not_ready".into(), status,
                json!({"opened": name, "id": id, "sent": false, "error": format!("the sidecar is open but {why}, so the text was not typed"), "code": "converse_sidecar_not_ready"}));
        }
        return done(local(ident, "POST", &format!("{path}/send"), Some(json!({"text": ask.text}))).await,
            json!({"opened": name, "id": id, "sent": true, "next": "read it later for the answer"}));
    }
    let (status, r) = local(ident, "GET", &base, None).await;
    if !(200..300).contains(&status) {
        return done((status, r), Value::Null);
    }
    let list = r["sidecars"].as_array().cloned().unwrap_or_default();
    if ask.action == "list" {
        let rows: Vec<Value> = list.iter().map(|s| json!({"name": s["name"], "id": s["id"], "error": s["error"],
            "state": if s["starting"] == true { "starting" } else if s["running"] == true { "running" } else { "stopped" }})).collect();
        return (true, String::new(), status, json!({"sidecars": rows}));
    }
    let one = match pick(&list, &ask.name) {
        Ok(v) => v.clone(),
        Err(why) => return refused("converse_sidecar_unclear", why),
    };
    let path = format!("{base}/{}", one["id"].as_str().unwrap_or(""));
    match ask.action.as_str() {
        "read" => {
            let (status, r) = local(ident, "GET", &format!("{path}/peek"), None).await;
            let yes = json!({"sidecar": one["name"], "running": r["running"], "from": r["from"],
                "terminal": tail(r["output"].as_str().unwrap_or(""), ask.lines)});
            done((status, r), yes)
        }
        "send" => done(local(ident, "POST", &format!("{path}/send"), Some(json!({"text": ask.text}))).await, json!({"sidecar": one["name"], "sent": true})),
        "keys" => done(local(ident, "POST", &format!("{path}/keys"), Some(json!({"keys": ask.keys}))).await, json!({"sidecar": one["name"], "pressed": ask.keys})),
        a => done(local(ident, "POST", &format!("{path}/{a}"), Some(json!({"conversation": conversation}))).await, json!({"sidecar": one["name"], "action": a, "done": true})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spoken_name_finds_one_sidecar_or_says_the_choices() {
        let list = [json!({"id": "aaaaaa", "name": "Review"}), json!({"id": "bbbbbb", "name": "Review PR 42"}), json!({"id": "cccccc", "name": "Docs"})];
        let id = |s: &str| pick(&list, s).map(|v| v["id"].as_str().unwrap().to_string());
        assert_eq!(id("review"), Ok("aaaaaa".into()), "an exact name wins over a longer one holding it");
        assert_eq!(id("pr 42"), Ok("bbbbbb".into()));
        assert_eq!(id("cccccc"), Ok("cccccc".into()));
        let many = id("re").unwrap_err();
        assert!(many.contains("aaaaaa") && many.contains("bbbbbb") && !many.contains("cccccc"), "{many}");
        assert!(id("nope").unwrap_err().contains("Docs (cccccc)"));
        assert!(id("").unwrap_err().starts_with("say which"));
        assert_eq!(pick(&list[2..], "").unwrap()["id"], "cccccc", "the only one needs no name");
        assert!(pick(&[], "x").unwrap_err().contains("open one first"));
    }

    #[test]
    fn a_call_is_checked_before_anything_is_sent() {
        assert!(parse(&json!({"action": "explode"})).unwrap_err().contains("list, open, read"));
        assert!(parse(&json!({"action": "send", "name": "x"})).is_err());
        assert!(parse(&json!({"action": "keys", "name": "x"})).is_err());
        assert_eq!(parse(&json!({"action": "keys", "keys": "Down Enter"})).unwrap().keys, ["Down", "Enter"]);
        assert_eq!(parse(&json!({"action": "read", "lines": 9000})).unwrap().lines, 400);
    }

    #[test]
    fn a_screen_is_read_from_its_newest_line_without_colour_codes() {
        let raw = format!("{}\u{1b}[32mlast\u{1b}[0m   \n\n\n", (0..50).map(|i| format!("row {i}\n")).collect::<String>());
        assert_eq!(tail(&raw, 2), "row 49\nlast");
    }
}
