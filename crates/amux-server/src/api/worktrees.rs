//! `GET /api/worktrees`: every worktree and clone of the fleet's repositories,
//! why each is kept or removable, and what the clean-up removed (owner,
//! 2026-12-25, MSG-166849: Pipelines deals with old worktrees by itself).
//!
//! `scripts/worktree-reaper.py` judges and removes; it is embedded here and run
//! by the `worktree-clean` job. This route serves the report it writes, so a
//! page never starts a `git status` over 500 checkouts. The rules, and why a
//! removal is a move, a second look and then a delete, are in the script.
//!
//! `?view=settings` is what the script reads back: the mode
//! (`AMUX_WORKTREE_CLEAN`: off, dry_run, apply; dry_run unless someone chose
//! otherwise) and the unused-days limit with each worker's own
//! (`AMUX_WORKTREE_IDLE_DAYS`, scoped). A limit nobody set is left out: the default
//! is the script's `DEFAULT_IDLE_DAYS` and is written nowhere else.

use crate::api::{measured, session_verbs as sv};
use crate::environment::{resolve, Scope};
use axum::extract::Query;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const REAPER_PY: &str = include_str!("../../../../scripts/worktree-reaper.py");
pub(crate) const MODE_KEY: &str = "AMUX_WORKTREE_CLEAN";
pub(crate) const IDLE_DAYS_KEY: &str = "AMUX_WORKTREE_IDLE_DAYS";
/// Judging gets 300 s, removals and sizes up to 90 and 60 more, and one large
/// removal may run past that. The script ends itself `SELF_END` before this, with
/// its report written; a run killed here is finished by the next one.
const SELF_END: Duration = Duration::from_secs(120);
const RUN_LIMIT: Duration = Duration::from_secs(1500);
const STATE_FILE: &str = "worktree-reaper.json";

/// Only the exact word turns removal on: a typo must not delete anything.
fn mode(value: Option<&str>) -> &'static str {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("apply") => "apply",
        Some("off" | "0") => "off",
        _ => "dry_run",
    }
}

/// A limit nobody can read counts as unset, never as zero days.
fn idle_days(value: Option<&str>) -> Option<f64> {
    value.and_then(|v| v.trim().parse::<f64>().ok()).filter(|d| d.is_finite() && *d >= 0.0)
}

fn settings() -> Value {
    let global = idle_days(resolve(Scope::Global, IDLE_DAYS_KEY).as_deref());
    let lanes = sv::all_lane_names().into_iter().map(|l| {
        let own = idle_days(resolve(Scope::Lane(&l), IDLE_DAYS_KEY).as_deref());
        (l, own)
    });
    settings_from(mode(resolve(Scope::Global, MODE_KEY).as_deref()), global, lanes)
}

/// Only limits someone set are sent, so the script's default applies to the rest.
fn settings_from(mode: &str, global: Option<f64>, lanes: impl Iterator<Item = (String, Option<f64>)>) -> Value {
    let per: Map<String, Value> =
        lanes.filter(|(_, d)| *d != global).filter_map(|(l, d)| d.map(|d| (l, json!(d)))).collect();
    let mut out = json!({"mode": mode, "per_worker": per});
    if let Some(days) = global {
        out["idle_days"] = json!(days);
    }
    out
}

fn state_path(home: &Path) -> PathBuf {
    home.join("state").join(STATE_FILE)
}

/// The report for a page: totals, the clean-up's history and each checkout.
/// `repo` and `worker` narrow the rows, never the totals.
fn report(state: &Value, repo: Option<&str>, worker: Option<&str>) -> Value {
    let sizes = &state["sizes"];
    let mut rows: Vec<Value> = state["entries"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, r)| repo.is_none_or(|x| r["repo"] == x) && worker.is_none_or(|x| r["owner"] == x))
        .map(|(path, r)| {
            let mut r = r.clone();
            let why = state["why"][r["verdict"].as_str().unwrap_or("")].clone();
            if let Some(o) = r.as_object_mut() {
                // null, not 0: a size nobody measured yet is not an empty folder.
                o.insert("size_kb".into(), sizes[path]["size_kb"].clone());
                o.insert("build_kb".into(), sizes[path]["build_kb"].clone());
                o.insert("why".into(), why);
            }
            r
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r["size_kb"].as_u64().unwrap_or(0)));
    let history: Vec<Value> = state["history"].as_array().map(|h| h.iter().rev().cloned().collect()).unwrap_or_default();
    json!({
        "ok": true, "last_run": state["last_run"], "mode": state["mode"],
        "judged_last_run": state["last_judged"], "considered_last_run": state["last_considered"],
        "repos_unreadable": state["repos_unreadable"], "totals": state["totals"],
        // How far the last run got ("complete", "budget", "limit"), what it left for
        // the next, and the drives whose files could not be opened.
        "ended": state["last_ended"], "secs": state["last_secs"], "left_out": state["left_out"],
        "volumes_unreadable": state["volumes_unreadable"],
        // Repositories nothing is removed from until this many more checkouts are judged.
        "repos_unfinished": state["repos_unfinished"],
        "worktrees": rows, "removed": history, "saved": state["saved"],
    })
}

pub async fn worktrees(Query(q): Query<HashMap<String, String>>) -> Response {
    let given = |k: &str| q.get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let (view, repo, worker) = (given("view"), given("repo"), given("name").or_else(|| given("worker")));
    let out = tokio::task::spawn_blocking(move || {
        let settings = settings();
        if view.as_deref() == Some("settings") {
            return json!({"ok": true, "settings": settings});
        }
        let read = std::fs::read(state_path(&crate::config::amux_home())).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        let mut body = match read.filter(|s| s["entries"].is_object()) {
            Some(state) => {
                let n = state["entries"].as_object().map_or(0, |e| e.len());
                measured::measured(report(&state, repo.as_deref(), worker.as_deref()), n)
            }
            None => measured::unmeasured(json!({"ok": true, "worktrees": [], "removed": [], "saved": []}),
                "no worktree has been judged yet; the worktree-clean job writes this report"),
        };
        body["settings"] = settings;
        body
    })
    .await;
    match out {
        Ok(v) => Json(v).into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": e.to_string()}))).into_response(),
    }
}

/// The pid of a run that has held the lock past the limit, from the lock file it
/// writes itself into. A run outlives the server that started it.
fn overdue(lock: &Value, now: f64) -> Option<i32> {
    let (pid, started) = (lock["pid"].as_i64()?, lock["started"].as_f64()?);
    (now - started > RUN_LIMIT.as_secs_f64()).then(|| i32::try_from(pid).ok()).flatten().filter(|p| *p > 1)
}

/// End a run an earlier server left behind (2026-12-26: one blocked on a drive read
/// for 35 minutes, survived a restart, and every later run said already_running).
async fn end_overdue(home: &Path) {
    use crate::runtime_jobs::shell_detached::{kill_group, pid_alive};
    let lock = state_path(home).with_extension("json.lock");
    let Some(pid) = std::fs::read(&lock).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| overdue(&v, crate::config::now_f64())).filter(|p| pid_alive(*p)) else { return };
    // The pid may have been used again since.
    let ps = tokio::process::Command::new("ps").args(["-ww", "-o", "command=", "-p", &pid.to_string()]).output();
    let ours = matches!(tokio::time::timeout(Duration::from_secs(10), ps).await, Ok(Ok(o)) if String::from_utf8_lossy(&o.stdout).contains("worktree-reaper.py"));
    if ours {
        kill_group(pid);
        // Its lock goes with it, and the run about to start asks for that lock.
        for _ in 0..20 {
            if !pid_alive(pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        tracing::warn!(pid, limit_s = RUN_LIMIT.as_secs(), ended = !pid_alive(pid), measured = true, n_considered = 1, verdict = "worktree_clean_overrun_killed",
            "a worktree clean-up from before this server started was past its limit, so it was ended");
    }
}

/// This server's own address, which it publishes at start. Without one the script would ask
/// `amux url`, and a second server (a test's, in its own folder) then judges, and on `apply`
/// removes, the checkouts of the machine's real one.
fn own_url(home: &std::path::Path) -> Option<String> {
    let v: Value = serde_json::from_slice(&std::fs::read(home.join("endpoint.json")).ok()?).ok()?;
    v["canonical_url"].as_str().filter(|u| !u.is_empty()).map(str::to_string)
}

/// One clean-up run. `--apply` asks; the setting the script reads back decides.
pub(crate) async fn clean_tick() {
    let home = crate::config::amux_home();
    let script = home.join("state").join("worktree-reaper.py");
    let tmp = script.with_extension("py.tmp");
    let wrote = std::fs::create_dir_all(home.join("state")).and_then(|()| std::fs::write(&tmp, REAPER_PY)).and_then(|()| std::fs::rename(&tmp, &script));
    if let Err(e) = wrote {
        tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "worktree_clean_not_started", "the worktree clean-up script could not be written");
        return;
    }
    end_overdue(&home).await;
    let Some(url) = own_url(&home) else {
        tracing::info!(measured = false, n_considered = 0, verdict = "worktree_clean_address_unknown",
            "the worktree clean-up waits for its next turn: this server has not published its address yet");
        return;
    };
    let started = tokio::process::Command::new("nice")
        .args(["-n", "15", "python3"])
        .arg(&script)
        .args(["--apply", "--clones", "--quiet", "--budget-s", "300", "--size-budget-s", "60", "--jobs", "2"])
        .args(["--limit-s", &(RUN_LIMIT - SELF_END).as_secs().to_string()])
        .env("AMUX_HOME", &home)
        .env("AMUX_REAPER_URL", url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Its own group, so ending it ends the git or du it waits for.
        .process_group(0)
        .kill_on_drop(true)
        .spawn();
    let (pid, run) = match started {
        Ok(child) => (child.id().and_then(|p| i32::try_from(p).ok()), child.wait_with_output()),
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "worktree_clean_not_started", "the worktree clean-up could not start");
            return;
        }
    };
    tokio::pin!(run);
    let out = match tokio::time::timeout(RUN_LIMIT, &mut run).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "worktree_clean_not_started", "the worktree clean-up could not start");
            return;
        }
        Err(_) => {
            if let Some(pid) = pid {
                crate::runtime_jobs::shell_detached::kill_group(pid);
            }
            tracing::warn!(limit_s = RUN_LIMIT.as_secs(), measured = false, n_considered = 0, verdict = "worktree_clean_timeout",
                "the worktree clean-up ran past its limit; the next run finishes what it left");
            return;
        }
    };
    let text = String::from_utf8_lossy(&out.stdout);
    for l in text.lines().filter(|l| ["verdict=removed ", "verdict=remove_failed ", "verdict=interrupted_", "verdict=volume_unresponsive", "verdict=read_stuck"].iter().any(|v| l.contains(v))) {
        tracing::info!(line = l, measured = true, n_considered = 1, verdict = "worktree_clean_item", "worktree clean-up");
    }
    let last = text.lines().last().unwrap_or("").to_string();
    if last.contains("verdict=already_running") {
        tracing::warn!(summary = %last, measured = false, n_considered = 0, verdict = "worktree_clean_already_running",
            "another worktree clean-up holds the lock, so this one judged nothing");
    } else if text.contains("verdict=run_limit_reached") {
        // It ended itself, by the signal it sent its own group.
        tracing::warn!(summary = %last, measured = true, n_considered = 1, verdict = "worktree_clean_cut",
            "the worktree clean-up reached its limit and ended with its report written; the next run goes on from there");
    } else if out.status.success() {
        tracing::info!(summary = %last, measured = true, n_considered = text.lines().count(), verdict = "worktree_clean_run", "worktree clean-up ran");
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        tracing::warn!(summary = %last, code = ?out.status.code(), error = %err.lines().last().unwrap_or(""), measured = true, n_considered = 1,
            verdict = "worktree_clean_failed", "the worktree clean-up reported a failure");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_word_apply_turns_removal_on() {
        assert_eq!(mode(None), "dry_run", "the first deploy removes nothing");
        assert_eq!(mode(Some(" Apply ")), "apply");
        assert_eq!(mode(Some("off")), "off");
        for v in ["1", "true", "yes", "aply", ""] {
            assert_eq!(mode(Some(v)), "dry_run", "{v:?} must not delete anything");
        }
    }

    #[test]
    fn an_unreadable_limit_is_not_zero_days() {
        assert_eq!(idle_days(Some("7")), Some(7.0));
        for v in ["", "soon", "-1", "NaN", "inf"] {
            assert_eq!(idle_days(Some(v)), None, "{v:?}");
        }
    }

    #[test]
    fn a_limit_nobody_set_is_left_to_the_scripts_default() {
        let lanes = || [("a".to_string(), Some(7.0)), ("b".to_string(), None)].into_iter();
        let unset = settings_from("dry_run", None, lanes());
        assert!(unset.get("idle_days").is_none(), "{unset}");
        assert_eq!(unset["per_worker"], json!({"a": 7.0}));
        let set = settings_from("dry_run", Some(7.0), lanes());
        assert_eq!(set["idle_days"], json!(7.0));
        assert_eq!(set["per_worker"], json!({}), "a worker at the global limit is not listed");
    }

    #[test]
    fn only_a_run_past_its_limit_is_ended() {
        let limit = RUN_LIMIT.as_secs_f64();
        let run = json!({"pid": 4242, "started": 1000.0, "limit_s": 1380});
        assert_eq!(overdue(&run, 1000.0 + limit - 1.0), None, "within its limit");
        assert_eq!(overdue(&run, 1000.0 + limit + 1.0), Some(4242));
        for v in [json!({}), json!({"pid": 1, "started": 0.0}), json!({"pid": 4242}), json!({"pid": -7, "started": 0.0})] {
            assert_eq!(overdue(&v, 1e10), None, "{v}");
        }
    }

    #[test]
    fn a_server_with_no_address_of_its_own_yet_has_none_to_clean_for() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(own_url(d.path()), None, "before it publishes one");
        for (text, want) in [("{", None), ("{}", None), (r#"{"canonical_url":""}"#, None), (r#"{"canonical_url":"https://localhost:1"}"#, Some("https://localhost:1"))] {
            std::fs::write(d.path().join("endpoint.json"), text).unwrap();
            assert_eq!(own_url(d.path()).as_deref(), want, "{text}");
        }
    }

    /// The branch only a server that restarted reaches: a run it did not start, past its limit.
    #[tokio::test]
    async fn a_run_an_earlier_server_left_is_ended_with_what_it_started() {
        use crate::runtime_jobs::shell_detached::{kill_group, pid_alive};
        use std::os::unix::process::CommandExt;
        let d = tempfile::tempdir().unwrap();
        let state = d.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let script = state.join("worktree-reaper.py");
        std::fs::write(&script, "sleep 120 &\necho $! > \"$1\"\nwait\n").unwrap();
        let kid = d.path().join("kid");
        let mut run = std::process::Command::new("sh").arg(&script).arg(&kid).process_group(0).spawn().unwrap();
        let pid = i32::try_from(run.id()).unwrap();
        let mut child = None;
        for _ in 0..100 {
            child = std::fs::read_to_string(&kid).ok().and_then(|t| t.trim().parse::<i32>().ok());
            if child.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let child = child.expect("the run started its own child");
        let hold = |ago: f64| std::fs::write(state.join("worktree-reaper.json.lock"), json!({"pid": pid, "started": crate::config::now_f64() - ago}).to_string()).unwrap();
        hold(60.0);
        end_overdue(d.path()).await;
        assert!(pid_alive(pid), "a run within its limit is left alone");
        hold(RUN_LIMIT.as_secs_f64() + 60.0);
        end_overdue(d.path()).await;
        assert!(!pid_alive(pid), "past it, it is gone before the next run asks for the lock");
        let mut left = pid_alive(child);
        for _ in 0..40 {
            if !left {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            left = pid_alive(child);
        }
        kill_group(pid);
        // Already waited for by `pid_alive`, which finds it is this process's own.
        drop(run.wait());
        assert!(!left, "and so is what it started");
    }

    #[test]
    fn the_report_keeps_whole_totals_and_marks_an_unmeasured_size() {
        let state = json!({
            "entries": {"/w/a": {"path": "/w/a", "repo": "/r", "owner": "x", "verdict": "would_remove"},
                        "/w/b": {"path": "/w/b", "repo": "/r", "owner": "y", "verdict": "keep_dirty"}},
            "sizes": {"/w/a": {"size_kb": 10, "build_kb": 4}}, "why": {"keep_dirty": "uncommitted changes"},
            "totals": {"count": 2}, "history": [{"path": "/w/old"}, {"path": "/w/new"}],
            "last_ended": "limit", "left_out": {"not_judged": 3}, "volumes_unreadable": [{"volume": "/Volumes/Cold", "worktrees": 1}],
        });
        let all = report(&state, None, None);
        assert_eq!(all["worktrees"].as_array().unwrap().len(), 2);
        assert_eq!(all["worktrees"][0]["path"], "/w/a", "largest first");
        assert_eq!(all["removed"][0]["path"], "/w/new", "newest removal first");
        assert_eq!(all["volumes_unreadable"][0]["volume"], "/Volumes/Cold", "a drive that could not be read is named");
        assert_eq!((all["ended"].as_str(), all["left_out"]["not_judged"].as_u64()), (Some("limit"), Some(3)), "a run that was cut says so");
        let one = report(&state, None, Some("y"));
        assert_eq!(one["worktrees"].as_array().unwrap().len(), 1);
        assert!(one["worktrees"][0]["size_kb"].is_null());
        assert_eq!(one["worktrees"][0]["why"], "uncommitted changes");
        assert_eq!(one["totals"]["count"], 2, "a filter narrows rows, not totals");
    }
}
