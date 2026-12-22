//! Claude Code and Codex sessions amux did not start, shown for usage and
//! audit (`GET /api/usage/outside`).
//!
//! The token ledger already reads every transcript under `~/.claude/projects`
//! and every rollout under `~/.codex/sessions`; a conversation no worker owns
//! lands with an empty or unknown `session` and the Cost view showed it as one
//! "(ad-hoc)" bar. This turns that bucket into a list the owner can read: each
//! conversation with its provider, folder, first and last turn, turns, tokens
//! and list-price cost, marked "outside amux".
//!
//! OPT-IN (pref `outside_sessions`, default off). The owner's own terminal
//! sessions are theirs; listing what they worked on, and where, is shown only
//! after they ask for it. Off, the endpoint answers `measured: false` with the
//! reason, never an empty list that reads as "none".
//!
//! READ-ONLY. Nothing here writes to `~/.claude` or `~/.codex`, and nothing
//! touches `~/.codex/config.toml` (Athena adds an `[otel]` table there; amux
//! does not need one, since the rollouts already carry the usage).

use super::AppState;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

pub const PREF_KEY: &str = "outside_sessions";

pub(crate) fn enabled(conn: &rusqlite::Connection) -> bool {
    conn.query_row("SELECT value FROM prefs WHERE key=?1", [PREF_KEY], |r| r.get::<_, String>(0))
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
}

/// Names of the workers amux runs (`<home>/sessions/<name>.env`).
pub(crate) fn amux_workers(home: &Path) -> BTreeSet<String> {
    std::fs::read_dir(home.join("sessions"))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("env"))
                .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
                .collect()
        })
        .unwrap_or_default()
}

/// One ledger conversation inside the window.
#[derive(Debug, Clone, PartialEq)]
pub struct Conv {
    pub conversation: String,
    pub session: String,
    pub first: i64,
    pub last: i64,
    pub turns: i64,
    pub tokens: i64,
    pub cost: f64,
}

pub fn conversations(conn: &rusqlite::Connection, cutoff: i64) -> anyhow::Result<Vec<Conv>> {
    let mut st = conn.prepare(
        "SELECT conversation, session, MIN(ts), MAX(ts), COUNT(*), \
                COALESCE(SUM(input+cache_read+cache_write+output),0), COALESCE(SUM(cost_usd),0) \
         FROM token_ledger WHERE ts > ?1 GROUP BY conversation, session",
    )?;
    let rows = st.query_map([cutoff], |r| {
        Ok(Conv {
            conversation: r.get(0)?,
            session: r.get(1)?,
            first: r.get(2)?,
            last: r.get(3)?,
            turns: r.get(4)?,
            tokens: r.get(5)?,
            cost: r.get(6)?,
        })
    })?;
    Ok(rows.flatten().collect())
}

fn provider_of(conversation: &str) -> &'static str {
    match conversation.split_once(':').map(|(p, _)| p) {
        Some("codex") => "codex",
        Some("gemini") => "gemini",
        _ => "claude",
    }
}

/// `cwd` from the first records of a Claude transcript.
fn claude_cwd(path: &Path) -> Option<String> {
    let f = std::fs::File::open(path).ok()?;
    for line in BufReader::new(f).lines().take(64).map_while(Result::ok) {
        if let Ok(v) = serde_json::from_str::<Value>(&line) {
            if let Some(c) = v.get("cwd").and_then(|c| c.as_str()).filter(|c| !c.is_empty()) {
                return Some(c.to_string());
            }
        }
    }
    None
}

/// Conversation key -> transcript file, for the two providers on disk.
fn transcript_files(projects: &Path, codex: &Path) -> HashMap<String, PathBuf> {
    let mut out = HashMap::new();
    if let Ok(rd) = std::fs::read_dir(projects) {
        for proj in rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
            let Ok(files) = std::fs::read_dir(&proj) else { continue };
            for f in files.flatten().map(|e| e.path()) {
                if f.extension().and_then(|x| x.to_str()) == Some("jsonl") {
                    if let Some(stem) = f.file_stem().map(|s| s.to_string_lossy().into_owned()) {
                        out.insert(stem, f);
                    }
                }
            }
        }
    }
    for f in crate::runtime_jobs::codex_ledger::rollout_files(codex) {
        out.insert(crate::runtime_jobs::codex_ledger::conversation_key(&f), f);
    }
    out
}

fn folder_of(conversation: &str, path: &Path) -> Option<String> {
    if provider_of(conversation) == "codex" {
        return crate::runtime_jobs::codex_ledger::rollout_identity(path)
            .and_then(|m| m.get("cwd").and_then(|c| c.as_str()).map(str::to_string));
    }
    claude_cwd(path)
}

/// The listing, from ledger rows and the files on disk.
pub fn build(convs: Vec<Conv>, workers: &BTreeSet<String>, projects: &Path, codex: &Path, limit: usize) -> Value {
    // A conversation can carry rows from more than one owner (a claim that
    // arrived mid-conversation); it is outside only if no row is a worker's.
    let mut by_conv: BTreeMap<String, Vec<Conv>> = BTreeMap::new();
    for c in convs {
        by_conv.entry(c.conversation.clone()).or_default().push(c);
    }
    // Conversations, not ledger rows: amux + outside must add up to this.
    let considered = by_conv.len();
    let mut outside: Vec<Conv> = Vec::new();
    let mut amux_n = 0usize;
    for (_, rows) in by_conv {
        if rows.iter().any(|r| workers.contains(&r.session)) {
            amux_n += 1;
            continue;
        }
        let mut agg = rows[0].clone();
        for r in &rows[1..] {
            agg.first = agg.first.min(r.first);
            agg.last = agg.last.max(r.last);
            agg.turns += r.turns;
            agg.tokens += r.tokens;
            agg.cost += r.cost;
        }
        outside.push(agg);
    }
    outside.sort_by(|a, b| b.cost.partial_cmp(&a.cost).unwrap_or(std::cmp::Ordering::Equal).then(b.last.cmp(&a.last)));
    let files = if outside.is_empty() { HashMap::new() } else { transcript_files(projects, codex) };
    let (mut tc, mut tt, mut tturns) = (0.0f64, 0i64, 0i64);
    let mut by_provider: BTreeMap<&'static str, i64> = BTreeMap::new();
    for c in &outside {
        tc += c.cost;
        tt += c.tokens;
        tturns += c.turns;
        *by_provider.entry(provider_of(&c.conversation)).or_default() += 1;
    }
    let mut found = 0usize;
    let rows: Vec<Value> = outside
        .iter()
        .take(limit)
        .map(|c| {
            let file = files.get(&c.conversation);
            let folder = file.and_then(|f| folder_of(&c.conversation, f));
            if file.is_some() {
                found += 1;
            }
            json!({
                "conversation": c.conversation,
                "provider": provider_of(&c.conversation),
                "title": if c.session.is_empty() { Value::Null } else { json!(c.session) },
                "folder": folder,
                "transcript_found": file.is_some(),
                "first": c.first, "last": c.last, "turns": c.turns, "tokens": c.tokens,
                "cost": (c.cost * 10_000.0).round() / 10_000.0,
                "origin": "outside amux",
            })
        })
        .collect();
    json!({
        "enabled": true,
        "measured": true,
        "n_considered": considered,
        "amux_conversations": amux_n,
        "outside_conversations": outside.len(),
        "shown": rows.len(),
        "transcripts_found": found,
        "by_provider": by_provider,
        "total_cost": (tc * 10_000.0).round() / 10_000.0,
        "total_tokens": tt,
        "total_turns": tturns,
        "items": rows,
    })
}

/// `GET /api/usage/outside?days=7`.
pub async fn list(State(state): State<AppState>, RawQuery(q): RawQuery) -> Response {
    let p = super::fs::parse_qs(q.as_deref().unwrap_or(""));
    let days: i64 = super::fs::qs_get(&p, "days").and_then(|v| v.parse().ok()).unwrap_or(7).clamp(1, 365);
    let store = state.store.clone();
    let home = crate::config::amux_home();
    let out = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let conn = store.read()?;
        if !enabled(&conn) {
            return Ok(json!({
                "enabled": false, "measured": false, "n_considered": 0, "pref": PREF_KEY,
                "why_unmeasured": "showing sessions amux did not start is off; turn on \"Outside amux\" in Cost",
            }));
        }
        let cutoff = chrono::Utc::now().timestamp() - days * 86_400;
        let convs = conversations(&conn, cutoff)?;
        drop(conn);
        let mut v = build(
            convs,
            &amux_workers(&home),
            &crate::runtime_jobs::token_ledger::claude_projects_dir(),
            &crate::runtime_jobs::codex_ledger::codex_sessions_dir(),
            200,
        );
        v["days"] = json!(days);
        v["pref"] = json!(PREF_KEY);
        Ok(v)
    })
    .await;
    match out {
        Ok(Ok(v)) => {
            if v["enabled"] == true {
                tracing::info!(verdict = "outside_sessions_listed", measured = true,
                    n_considered = v["n_considered"].as_u64().unwrap_or(0),
                    outside = v["outside_conversations"].as_u64().unwrap_or(0),
                    transcripts_found = v["transcripts_found"].as_u64().unwrap_or(0),
                    "sessions amux did not start, listed for usage and audit");
            }
            Json(v).into_response()
        }
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string(), "measured": false}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string(), "measured": false}))).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conv(c: &str, s: &str, cost: f64) -> Conv {
        Conv { conversation: c.into(), session: s.into(), first: 10, last: 20, turns: 2, tokens: 100, cost }
    }

    #[test]
    fn only_conversations_no_worker_owns_are_listed_with_their_folder() {
        let t = tempfile::tempdir().unwrap();
        let projects = t.path().join("projects");
        let codex = t.path().join("codex");
        std::fs::create_dir_all(projects.join("-Users-me-src-app")).unwrap();
        std::fs::write(projects.join("-Users-me-src-app/aaaa.jsonl"),
            "{\"type\":\"summary\"}\n{\"type\":\"user\",\"cwd\":\"/Users/me/src/app\"}\n").unwrap();
        std::fs::create_dir_all(codex.join("2026/12/20")).unwrap();
        let rollout = codex.join("2026/12/20/rollout-2026-12-20T10-00-00-0199aaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl");
        std::fs::write(&rollout, "{\"type\":\"session_meta\",\"payload\":{\"cwd\":\"/Users/me/other\",\"id\":\"0199aaaa-bbbb-cccc-dddd-eeeeeeeeeeee\"}}\n").unwrap();
        let ckey = crate::runtime_jobs::codex_ledger::conversation_key(&rollout);
        let workers: BTreeSet<String> = ["amux".to_string()].into();
        let v = build(
            vec![
                conv("aaaa", "", 2.0),
                conv(&ckey, "", 1.0),
                conv("bbbb", "amux", 5.0),
                // Titled by the owner, not a worker: still outside.
                conv("cccc", "my-own-title", 0.5),
                // A conversation that has ANY worker row is amux's.
                conv("dddd", "", 0.1),
                conv("dddd", "amux", 0.1),
            ],
            &workers, &projects, &codex, 200,
        );
        assert_eq!(v["n_considered"], 5, "conversations, though dddd has two rows");
        assert_eq!(v["amux_conversations"], 2);
        assert_eq!(v["outside_conversations"], 3);
        let items = v["items"].as_array().unwrap();
        assert_eq!(items[0]["conversation"], "aaaa");
        assert_eq!(items[0]["folder"], "/Users/me/src/app");
        assert_eq!(items[0]["origin"], "outside amux");
        assert_eq!(items[1]["provider"], "codex");
        assert_eq!(items[1]["folder"], "/Users/me/other");
        assert_eq!(items[2]["title"], "my-own-title");
        assert_eq!(items[2]["transcript_found"], false);
        assert_eq!(v["by_provider"]["claude"], 2);
        assert_eq!(v["total_turns"], 6);
    }

    #[test]
    fn the_pref_is_off_until_set() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE prefs (key TEXT PRIMARY KEY, value TEXT)").unwrap();
        assert!(!enabled(&c));
        c.execute("INSERT INTO prefs VALUES ('outside_sessions','1')", []).unwrap();
        assert!(enabled(&c));
    }
}
