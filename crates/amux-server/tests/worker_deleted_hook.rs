//! An owner-defined "on delete" hook (simulator-space for the owner,
//! 2026-12-15): a shell schedule with `trigger_on: worker.deleted` runs when a
//! worker is deleted and is handed the folder, repo and branch it held.
//!
//! Through the shipped path end to end: the dashboard's
//! `POST /api/sessions/<name>/delete`, the event ledger, the dispatcher and the
//! scheduler's shell run. The hook writes `$AMUX_EVENT` to a file, so the test
//! proves the script got the facts, not only that it ran.
//!
//! One test function, in its own process, because AMUX_HOME is process-global.
use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::Request;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

async fn call(app: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> (u16, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    if body.is_some() {
        b = b.header("content-type", "application/json");
    }
    let req = b.body(body.map(|v| Body::from(v.to_string())).unwrap_or_else(Body::empty)).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let code = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn lines(p: &Path) -> Vec<Value> {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|_| json!({ "unparsed": l })))
        .collect()
}

async fn wait_lines(p: &Path, n: usize) -> Vec<Value> {
    for _ in 0..200 {
        let got = lines(p);
        if got.len() >= n {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    lines(p)
}

fn git(dir: &Path, args: &[&str]) {
    let o = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
}

fn register(home: &Path, name: &str, dir: &Path) {
    std::fs::write(home.join("sessions").join(format!("{name}.env")), format!("CC_DIR={}\n", dir.display())).unwrap();
}

fn canon(p: &str) -> std::path::PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_worker_runs_the_owners_hook_with_its_folder_repo_and_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::env::set_var("AMUX_HOME", &home);
    std::env::set_var("AMUX_RS_SCHEDULER", "1");
    // The route is human-only; this is its documented automation switch.
    std::env::set_var("AMUX_ALLOW_AGENT_SESSION_DELETE", "1");

    // The owner's repo and a worktree of their own: amux did not cut it, so
    // amux's reclaim must leave it alone and the hook is what removes it.
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "x"]);
    let wt = tmp.path().join("wt-a");
    git(&repo, &["worktree", "add", "-q", "-b", "feat/a", wt.to_str().unwrap()]);
    let pid = std::process::id();
    let (a, b, other) = (format!("zz-hook-a-{pid}"), format!("zz-hook-b-{pid}"), format!("zz-other-{pid}"));
    register(&home, &a, &wt);
    register(&home, &b, tmp.path()); // not a git folder
    register(&home, &other, tmp.path());

    let store = Arc::new(Store::open(&tmp.path().join("amux.db")).unwrap());
    let state = AppState {
        store: store.clone(),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    let app = router(state.clone());

    // The event is in the catalog before any worker was ever deleted.
    let (_, cat) = call(&app, "GET", "/api/subscriptions/catalog", None).await;
    let entry = cat["types"].as_array().unwrap().iter().find(|t| t["type"] == "worker.deleted").cloned();
    assert!(entry.is_some(), "worker.deleted is listed before it first fires: {cat}");

    // The hook, scoped by glob to the zz-hook-* workers.
    let out = tmp.path().join("hook.jsonl");
    let (code, created) = call(
        &app,
        "POST",
        "/api/schedules",
        Some(json!({
            "title": "clean up a deleted worker's folder",
            "kind": "shell",
            "command": format!("printf '%s\\n' \"$AMUX_EVENT\" >> '{}'", out.display()),
            "trigger_on": "worker.deleted",
            "trigger_sessions": "zz-hook-*",
            "trigger_filter": {"field": "dir_exists", "op": "eq", "value": true},
        })),
    )
    .await;
    assert_eq!(code, 201, "a filter on a declared field compiles before the first event: {created}");
    let id = created["id"].as_str().unwrap().to_string();

    // First drain sets the cursor at the head; history does not fire.
    amux_server::runtime_jobs::event_dispatch::drain(&state).await;

    for name in [&a, &b, &other] {
        let (code, v) = call(&app, "POST", &format!("/api/sessions/{name}/delete"), None).await;
        assert_eq!(code, 200, "{name}: {v}");
    }
    let fires = amux_server::runtime_jobs::event_dispatch::drain(&state).await;
    let ran: Vec<&Value> = fires.values().flatten().filter(|f| f["action"] == "schedule" && f["target"] == id.as_str()).collect();
    assert_eq!(ran.len(), 2, "both zz-hook-* deletes fire, a second delete inside the cooldown included, zz-other does not: {fires:?}");

    let got = wait_lines(&out, 2).await;
    assert_eq!(got.len(), 2, "{got:?}");
    let ev_a = got.iter().find(|e| e["worker"] == a.as_str()).unwrap_or_else(|| panic!("{got:?}"));
    assert_eq!(ev_a["type"], "worker.deleted");
    assert_eq!(ev_a["session"], a.as_str());
    assert_eq!(ev_a["branch"], "feat/a");
    assert_eq!(ev_a["linked_worktree"], true);
    assert_eq!(ev_a["git_measured"], true);
    assert_eq!(ev_a["dir_exists"], true, "amux left the owner's own worktree for the hook");
    assert_eq!(canon(ev_a["repo"].as_str().unwrap()), canon(repo.to_str().unwrap()));
    assert_eq!(canon(ev_a["dir"].as_str().unwrap()), canon(wt.to_str().unwrap()));
    assert!(wt.exists(), "the delete itself never removes the owner's folder");

    let ev_b = got.iter().find(|e| e["worker"] == b.as_str()).unwrap_or_else(|| panic!("{got:?}"));
    assert_eq!(ev_b["git_measured"], false, "a folder that is not a repo says so: {ev_b}");
    assert!(ev_b["git_why_unmeasured"].as_str().unwrap().contains("not a git work tree"), "{ev_b}");
    assert_eq!(ev_b["repo"], "");

    // The run is in the schedule's history, sourced from the event.
    let (_, runs) = call(&app, "GET", &format!("/api/schedules/runs?schedule_id={id}"), None).await;
    let runs = runs.as_array().cloned().unwrap_or_default();
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert!(runs.iter().all(|r| r["source"] == "event:worker.deleted"), "{runs:?}");
}
