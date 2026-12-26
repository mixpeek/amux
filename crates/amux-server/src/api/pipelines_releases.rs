//! Upcoming releases: each change on its way to production, as one row that answers without
//! being opened (owner, 2026-12-25: "a clear way to see the list of the upcoming releases,
//! statuses, stages, time per stage, worker responsible, messages responsible, all in a single
//! view. That's the most important thing"), and the page behind it.
use std::collections::HashMap;

use serde_json::{json, Value};

use super::pipelines_data::{Receipt, Repo};
use super::AppState;

/// The stage track of a row, in the order a change really passes them. Nothing after the step
/// it is in reads as finished, whatever its records say.
pub(crate) fn track(stages: &Value) -> Vec<Value> {
    const STEPS: [(&str, &[&str]); 6] = [
        ("queued", &["queued"]), ("checked", &["gate", "pool"]), ("reviewed", &["review"]), ("merging", &["push"]), ("deploying", &["build"]), ("live", &["live"]),
    ];
    let all: Vec<&Value> = stages.as_array().into_iter().flatten().collect();
    let mut ended = false;
    STEPS.iter().map(|(name, of)| {
        let mine: Vec<&&Value> = all.iter().filter(|s| of.contains(&s["name"].as_str().unwrap_or(""))).collect();
        let has = |st: &str| mine.iter().any(|s| s["state"] == json!(st));
        let state = if ended { "todo" } else if mine.is_empty() { "unmeasured" }
            else if has("failed") { "failed" } else if has("active") { "active" } else if has("done") { "done" }
            else if has("todo") { "todo" } else if mine.iter().all(|s| s["state"] == json!("skipped")) { "skipped" } else { "unmeasured" };
        ended = ended || matches!(state, "failed" | "active");
        let sum = |k: &str| mine.iter().filter_map(|s| s[k].as_i64()).reduce(|a, b| a + b).filter(|_| state != "todo");
        json!({"name": name, "state": state, "secs": sum("secs"), "wait_s": sum("wait_s")})
    }).collect()
}

/// The audit's median for the step a release is in, by the name a person reads.
fn usual(stage: &str) -> Option<(&'static str, &'static str)> {
    match stage {
        "pool" => Some(("run_time", "a check")),
        "gate" => Some(("gate", "a gate")),
        "review" => Some(("leg.review", "a review")),
        "push" => Some(("line_wait.main-lease", "a push")),
        "build" => Some(("main_to_live", "a deploy")),
        _ => None,
    }
}

/// How far past the step's recent median it is, once that is half as long again and more than a
/// minute. Null when it is not, or when the audit has no median.
pub(crate) fn late(row: &Value, audit: &Value, ours: bool) -> Value {
    if row["state"] != json!("active") || !(ours || row["stage"] == json!("push")) {
        return Value::Null;
    }
    let found = usual(row["stage"].as_str().unwrap_or("")).and_then(|(k, what)| {
        // A push has no median of its own; under a minute is what one takes.
        let m = if k == "line_wait.main-lease" { 60 } else { audit["metrics"][k]["p50"].as_f64()? as i64 };
        let by = row["elapsed_s"].as_i64()? - m;
        let mut late = json!({"by_s": by, "usual_s": m, "step": audit["metrics"][k]["what"].as_str().unwrap_or(what)});
        if audit["metrics"][k]["recent"].is_array() {
            late["recent_s"] = audit["metrics"][k]["recent"].clone();
        }
        (by > 60 && by * 2 > m).then_some(late)
    });
    found.unwrap_or(Value::Null)
}

/// The row's status in words, and why where the word alone does not say.
pub(crate) fn status(row: &Value, main_red: bool, idle: bool) -> &'static str {
    match (row["state"].as_str().unwrap_or(""), row["stage"].as_str().unwrap_or("")) {
        ("failed", _) => "Failed",
        ("live" | "landed", _) => "Released",
        (_, "build") if main_red => "Blocked",
        (_, "build") if row["late"].is_null() => "Going live",
        _ if row["waiting_on"]["kind"] == json!("person") => "Blocked",
        _ if idle => "Waiting",
        _ if !row["late"].is_null() => "Running late",
        _ => "On track",
    }
}

/// How near a row is to production: the later its step, the nearer. Failed ones come last.
pub(crate) fn nearness(row: &Value) -> i64 {
    if row["state"] == json!("failed") {
        return 0;
    }
    match row["stage"].as_str().unwrap_or("") { "build" => 6, "push" => 5, "review" => 4, "pool" => 3, "gate" => 2, _ => 1 }
}

/// Seconds to live from the audit's medians of the steps still ahead, or why there is none. It
/// is a median of recent lands, never a promise, and it does not cover a wait nobody measured.
pub(crate) fn estimate(row: &Value, idle: bool, audit: &Value, ours: bool) -> Value {
    if row["state"] != json!("active") {
        return Value::Null;
    }
    // A push has no median of its own; under a minute is what one takes.
    let p50 = |k: &str| if k == "a push" { Some(60.0) } else { audit["metrics"][k]["p50"].as_f64() };
    let stage = row["stage"].as_str().unwrap_or("");
    let no = |why: &str| json!({"secs": Value::Null, "why": why});
    if !ours {
        return no("this server does not record this repository's deploys");
    }
    if idle {
        return no("its wait for a runner or a slot has no reliable rate");
    }
    let ahead: &[&str] = match stage {
        "build" => &["main_to_live"],
        "push" => &["a push", "main_to_live"],
        "review" => &["leg.review", "main_to_live"],
        "pool" => &["run_time", "leg.review", "main_to_live"],
        "gate" => &["gate", "main_to_live"],
        _ => return no("its place in line is all that is known"),
    };
    let Some(total) = ahead.iter().map(|k| p50(k)).sum::<Option<f64>>() else { return no("the CI/CD audit has no median for a step ahead") };
    // The step it is in has used some of its median already.
    let left = total as i64 - row["elapsed_s"].as_i64().unwrap_or(0).min(p50(ahead[0]).unwrap_or(0.0) as i64);
    let over = row["elapsed_s"].as_i64().unwrap_or(0) > (p50(ahead[0]).unwrap_or(0.0) * 1.5) as i64;
    json!({"secs": left.max(0), "basis": format!("medians of the steps ahead over the last {} h{}", audit["window_h"].as_i64().unwrap_or(24), if over { "; this one is already slower than its median" } else { "" })})
}

/// The messages behind these rows, by id, each with its first words; and for a row that cites
/// none, the owner's last message to its worker before the change, marked as inferred.
pub(crate) async fn messages(state: &AppState, rows: &mut [Value], full: bool) {
    let ids: Vec<i64> = rows.iter().flat_map(|r| r["requests"].as_array().cloned().unwrap_or_default())
        .filter_map(|v| v.as_str()?.strip_prefix("MSG-")?.parse().ok()).collect();
    // The latest a message can have caused the change: when it was committed, else when it began.
    let ask: Vec<(usize, String, i64, String)> = rows.iter().enumerate().filter(|(_, r)| r["requests"].as_array().is_none_or(Vec::is_empty))
        .filter_map(|(i, r)| Some((i, r["worker"].as_str()?.to_string(), [&r["committed_at"], &r["started"], &r["since"]].iter().find_map(|v| v.as_i64())?, r["trace"].as_str().unwrap_or("").to_string()))).collect();
    let workers: std::collections::HashSet<String> = rows.iter().filter_map(|r| r["worker"].as_str().map(str::to_string)).collect();
    let words = if full { 20_000 } else { 140 };
    let read = state.store.read_async(move |c| {
        let sender = super::history::sender_sql();
        let row = |r: &rusqlite::Row| -> rusqlite::Result<(i64, Value)> {
            let id: i64 = r.get(0)?;
            Ok((id, json!({"id": format!("MSG-{id}"), "at": r.get::<_, i64>(1)? / 1000, "to": r.get::<_, String>(2)?, "text": r.get::<_, String>(3)?, "from": r.get::<_, Option<String>>(4)?, "card": r.get::<_, Option<String>>(5)?})))
        };
        let cols = format!("SELECT id, COALESCE(ts,0), COALESCE(session,''), substr(COALESCE(text,''),1,{words}), {sender}, card_id FROM cmd_history");
        let mut found: HashMap<i64, Value> = HashMap::new();
        let mut one = c.prepare(&format!("{cols} WHERE id=?1"))?;
        for id in ids {
            if let Some(m) = one.query_map([id], row)?.flatten().next() {
                found.insert(m.0, m.1);
            }
        }
        let human = super::history::HUMAN_TYPES.iter().map(|t| format!("'{t}'")).collect::<Vec<_>>().join(",");
        let mut before = c.prepare(&format!("{cols} WHERE session=?1 AND ts<?2 AND COALESCE(type,'') IN ({human}) AND {sender}='owner' ORDER BY ts DESC LIMIT 1"))?;
        let mut guess: HashMap<usize, Value> = HashMap::new();
        // The turn the commit was made in began with this message: recorded, so it comes first.
        let mut turn = if c.prepare("SELECT trace_id FROM cmd_history LIMIT 0").is_ok() { Some(c.prepare(&format!("{cols} WHERE trace_id=?1 ORDER BY ts LIMIT 1"))?) } else { None };
        for (i, worker, at, trace) in ask {
            if let Some(st) = turn.as_mut().filter(|_| !trace.is_empty()) {
                if let Some((_, mut m)) = st.query_map([&trace], row)?.flatten().next() {
                    m["how"] = json!("turn");
                    guess.insert(i, m);
                    continue;
                }
            }
            if let Some((_, mut m)) = before.query_map(rusqlite::params![worker, at * 1000], row)?.flatten().next() {
                m["inferred"] = json!(true);
                m["how"] = json!("inferred");
                guess.insert(i, m);
            }
        }
        let mut cards: HashMap<String, Value> = HashMap::new();
        let mut card = c.prepare("SELECT COALESCE(title,''), COALESCE(status,''), COALESCE(creator,'') FROM issues WHERE id=?1 AND deleted IS NULL")?;
        for id in found.values().chain(guess.values()).filter_map(|m| m["card"].as_str()).filter(|i| !i.is_empty()) {
            if let Some(t) = card.query_map([id], |r| Ok(super::pipelines_trail::card_task(id, &r.get::<_, String>(0)?, &r.get::<_, String>(1)?, &r.get::<_, String>(2)?)))?.flatten().next() {
                cards.insert(id.to_string(), t);
            }
        }
        // The title amux keeps for a worker is of the newest message it was sent, and no other.
        let mut titles: HashMap<String, Value> = HashMap::new();
        let mut newest = c.prepare(&format!("SELECT id, COALESCE(ts,0)/1000 FROM cmd_history WHERE session=?1 AND COALESCE(type,'') IN ({human}) AND {sender}='owner' ORDER BY ts DESC LIMIT 1"))?;
        for w in workers {
            let Some((id, at)) = newest.query_map([&w], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?.flatten().next() else { continue };
            if let Some(t) = super::pipelines_trail::title_task(&super::session_verbs::load_meta(&w), at, true) {
                titles.insert(format!("MSG-{id}"), t);
            }
        }
        Ok((found, guess, cards, titles))
    }).await;
    let (found, mut guess, cards, titles) = match read {
        Ok(x) => x,
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "pipelines_messages_unread", "the messages behind these releases could not be read");
            for r in rows.iter_mut() {
                r["messages_why"] = json!("the message history could not be read");
            }
            return;
        }
    };
    for (i, r) in rows.iter_mut().enumerate() {
        let cited: Vec<Value> = r["requests"].as_array().into_iter().flatten().map(|v| {
            let id = v.as_str().and_then(|s| s.strip_prefix("MSG-")).and_then(|n| n.parse::<i64>().ok());
            id.and_then(|n| found.get(&n).cloned()).map(|mut m| { m["how"] = json!("cited"); m }).unwrap_or_else(|| json!({"id": v, "text": Value::Null, "why": "this message is no longer in the history"}))
        }).collect();
        let all: Vec<Value> = if cited.is_empty() { guess.remove(&i).into_iter().collect() } else { cited };
        // Each task says which message it was made from. Two messages can share one card.
        let mut tasks: Vec<Value> = Vec::new();
        // A guessed message proves nothing about the task, so it gives none.
        for m in all.iter().filter(|m| m["how"] != json!("inferred")) {
            let Some(t) = m["card"].as_str().and_then(|c| cards.get(c)).or_else(|| titles.get(m["id"].as_str().unwrap_or(""))) else { continue };
            match tasks.iter_mut().find(|x| x["id"] == t["id"] && x["title"] == t["title"]) {
                Some(x) => if let Some(of) = x["messages"].as_array_mut() { of.push(m["id"].clone()) },
                None => tasks.push({ let mut t = t.clone(); t["messages"] = json!([m["id"]]); t }),
            }
        }
        r["tasks"] = json!(tasks);
        r["messages"] = json!(all);
    }
}

/// Everything the page of one release adds to its row.
pub(crate) async fn detail(row: &Value, repo: Option<&Repo>, mut tries: Vec<&Receipt>, related: Value) -> Value {
    // Oldest first, as they happened.
    tries.sort_by_key(|r| r.at);
    let attempts: Vec<Value> = tries.iter().map(|r| json!({
        "at": r.at, "secs": r.secs, "pass": r.pass, "blocked_by": r.blocked_by, "pool_s": r.pool_secs, "review_s": r.review_secs, "run_url": r.run_url,
        "review_usd": r.review_usd, "failing": r.failing, "usage": r.usage.iter().map(|(leg, u)| json!({"leg": leg, "usage": u})).collect::<Vec<_>>(), "version": r.id, "head": r.head, "receipt": format!("~/.amux/land-gate/receipts/{}.json", r.id),
    })).collect();
    let sha = row["sha"].as_str().filter(|s| s.len() >= 7 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    let commit = match (repo, sha) {
        (Some(r), Some(sha)) => {
            let body = crate::fanout_workspace::git(&r.git_dir, &["log", "-1", "--format=%an%x1f%ct%x1f%B", sha]).await;
            let files = crate::fanout_workspace::git(&r.git_dir, &["show", "--numstat", "--format=", sha]).await;
            match (body, files) {
                (Ok(b), Ok(f)) => {
                    let mut p = b.splitn(3, '\u{1f}');
                    let (author, at, text) = (p.next().unwrap_or(""), p.next().and_then(|t| t.parse::<i64>().ok()), p.next().unwrap_or(""));
                    let all: Vec<Value> = f.lines().filter_map(|l| { let mut c = l.splitn(3, '\t'); Some(json!({"added": c.next()?.parse::<i64>().ok(), "removed": c.next()?.parse::<i64>().ok(), "path": c.next()?})) }).collect();
                    json!({"measured": true, "author": author, "at": at, "message": text.chars().take(20_000).collect::<String>(), "n_files": all.len(), "files": all.into_iter().take(200).collect::<Vec<_>>()})
                }
                _ => json!({"measured": false, "why_unmeasured": "this commit is not in the repository's store on this server"}),
            }
        }
        _ => json!({"measured": false, "why_unmeasured": "no commit is recorded for this release yet"}),
    };
    json!({"attempts": attempts, "attempts_why": if !attempts.is_empty() { Value::Null } else if row["state"] == json!("active") && row["landed_at"].is_null() { json!("it is on its first try, and nothing has finished yet") } else { json!("no land gate receipt names this change") }, "commit": commit, "related": related,
        "rollback": Value::Null, "rollback_why": "rollbacks are not recorded for lands", "logs_why": "failing tests are listed; their log text is in the GitHub run"})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(name: &str, state: &str, secs: Option<i64>) -> Value {
        json!({"name": name, "state": state, "secs": secs, "wait_s": null})
    }

    #[test]
    fn the_track_runs_in_order_and_nothing_after_the_running_step_is_finished() {
        let t = track(&json!([stage("queued", "done", Some(35)), stage("gate", "done", Some(60)), stage("pool", "active", Some(100)), stage("review", "done", Some(9)), stage("push", "todo", None), stage("build", "todo", None), stage("live", "todo", None)]));
        let read: Vec<(&str, &str, Option<i64>)> = t.iter().map(|s| (s["name"].as_str().unwrap_or(""), s["state"].as_str().unwrap_or(""), s["secs"].as_i64())).collect();
        assert_eq!(read, [("queued", "done", Some(35)), ("checked", "active", Some(160)), ("reviewed", "todo", None), ("merging", "todo", None), ("deploying", "todo", None), ("live", "todo", None)]);
    }

    #[test]
    fn a_step_far_past_its_median_is_running_late_by_how_much() {
        let audit = json!({"metrics": {"run_time": {"p50": 1500.0}}});
        let row = |s: i64| json!({"state": "active", "stage": "pool", "elapsed_s": s});
        assert_eq!(late(&row(5580), &audit, true), json!({"by_s": 4080, "usual_s": 1500, "step": "a check"}));
        assert_eq!(late(&row(5580), &audit, false), Value::Null, "another repository's checks are not judged by this one's");
        assert_eq!(late(&row(1800), &audit, true), Value::Null, "a fifth over is ordinary");
        assert_eq!(late(&row(5580), &json!({}), true), Value::Null, "no median, no verdict");
        let mut r = row(5580);
        r["late"] = late(&r, &audit, true);
        assert_eq!((status(&r, false, false), status(&r, false, true)), ("Running late", "Waiting"));
    }

    #[test]
    fn a_deploy_is_measured_against_deploys_that_compile() {
        let now = 1_000_000_000;
        let d = |ago: i64, s: i64, kind: &str| super::super::pipelines_data::Deploy { sha: String::new(), at: now - ago, from_push_s: Some(s), kind: kind.into() };
        let mut all: Vec<_> = (0..9).map(|i| d(9000 - i, 70, "restamp")).collect();
        all.extend([d(8 * 86400, 9000, "compiled"), d(800, 480, "compiled"), d(700, 500, "compiled"), d(600, 1440, "compiled")]);
        let usual = super::super::pipelines_data::compiled_usual;
        assert!(usual(&all, now).is_none(), "three in the week are too few to call usual");
        all.extend([d(500, 1980, "compiled"), d(400, 1500, "compiled")]);
        let m = usual(&all, now).unwrap();
        assert_eq!((&m["p50"], &m["n"], &m["recent"]), (&json!(1440), &json!(5), &json!([500, 1980])), "restamps and last week are left out");
        let audit = json!({"metrics": {"main_to_live": m}});
        let row = |s: i64| json!({"state": "active", "stage": "build", "elapsed_s": s});
        assert_eq!(late(&row(805), &audit, true), Value::Null, "13 minutes into a build is not late");
        assert_eq!(late(&row(3000), &audit, true), json!({"by_s": 1560, "usual_s": 1440, "step": "a deploy that compiles", "recent_s": [500, 1980]}));
    }

    #[test]
    fn a_status_is_a_word_a_person_uses() {
        let row = |state: &str, stage: &str| json!({"state": state, "stage": stage});
        assert_eq!(status(&row("active", "build"), false, false), "Going live");
        assert_eq!(status(&row("active", "build"), true, false), "Blocked", "main is red, so nothing deploys");
        assert_eq!(status(&row("active", "pool"), false, true), "Waiting");
        assert_eq!(status(&row("active", "pool"), false, false), "On track");
        assert_eq!(status(&row("failed", "pool"), false, false), "Failed");
        assert!(nearness(&row("active", "build")) > nearness(&row("active", "pool")) && nearness(&row("active", "queued")) > nearness(&row("failed", "build")));
    }

    #[test]
    fn an_estimate_has_a_basis_or_says_there_is_none() {
        let audit = json!({"window_h": 24, "metrics": {"run_time": {"p50": 1600.0}, "leg.review": {"p50": 140.0}, "main_to_live": {"p50": 278.0}}});
        let row = json!({"state": "active", "stage": "pool", "elapsed_s": 600});
        assert_eq!(estimate(&row, false, &audit, true)["secs"], json!(1600 + 140 + 278 - 600));
        assert!(estimate(&row, false, &audit, false)["why"].as_str().is_some_and(|w| w.contains("does not record")), "its deploys are not ours to predict");
        assert_eq!(estimate(&row, true, &audit, true)["secs"], Value::Null, "still waiting for a runner");
        assert_eq!(estimate(&row, false, &json!({}), true)["secs"], Value::Null, "no audit, no estimate");
        let late = estimate(&json!({"state": "active", "stage": "pool", "elapsed_s": 9000}), false, &audit, true);
        assert!(late["secs"] == json!(418) && late["basis"].as_str().is_some_and(|b| b.contains("already slower")), "{late}");
    }
}
