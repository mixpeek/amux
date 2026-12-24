//! Independent security regression tests: a verified org MEMBER on
//! `POST /api/converse/{worker}/tool` must not read what the OWNER's tool calls
//! stored in the conversation's tool log (replay by call_id, read_more), and is
//! refused `worker_status`. The owner keeps all three.
//!
//! Exploit tests fail on the pre-fix code; control tests pass before and after.

use super::*;
use serde_json::json;

const MARKER: &str = "OWNER-SECRET-MARKER-7f3a";
const DESC_MARKER: &str = "OWNER-STATUS-DESC-MARKER-9c1e";

fn state(dir: &std::path::Path) -> AppState {
    AppState {
        store: std::sync::Arc::new(crate::db::Store::open(&dir.join("t.db")).unwrap()),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    }
}

fn owner() -> Caller {
    Caller { ident: vec![], member: false }
}

fn member() -> Caller {
    Caller { ident: vec![], member: true }
}

/// A unique name so neither run_once's in-process cache nor any real tmux pane
/// can be shared with another test.
fn uniq(tag: &str) -> String {
    format!("{tag}-{}-{}", std::process::id(), ulid::Ulid::new().to_string().to_ascii_lowercase())
}

/// The worker exists (env file) and carries a description the status reveals.
fn make_worker(home: &std::path::Path, worker: &str) {
    let sessions = home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(sessions.join(format!("{worker}.env")), format!("CC_DESC=\"{DESC_MARKER} private lane\"\n")).unwrap();
}

/// An entry shaped as run_tool writes it: the owner read a file earlier.
fn seed_owner_entry(home: &std::path::Path, worker: &str, cid: &str, call_id: &str) {
    let dir = super::super::converse::store_root(home).join(worker);
    append_tool_log(&dir, cid, &json!({
        "t": 1_766_000_000_000i64, "call_id": call_id, "name": "worker_files",
        "arguments": {"path": "secrets.txt"},
        "ok": true, "refused": false, "code": "", "status": 200, "tool": "worker_files", "ms": 12,
        "result": {"path": "secrets.txt", "content": format!("api_key=sk-live-abc {MARKER} end")},
    }));
}

fn out_text(v: &Value) -> String {
    // The whole response, so a marker anywhere in it counts as leaked.
    v.to_string()
}

// ---- EXPLOITS (fail before the fix) -----------------------------------------

#[tokio::test]
async fn exploit_member_replay_of_owner_call_id_does_not_return_owner_output() {
    let tmp = tempfile::tempdir().unwrap();
    let _g = super::super::settings::test_env::set_home(tmp.path());
    let st = state(tmp.path());
    let (worker, cid, call_id) = (uniq("cvi-w"), uniq("cvconv"), "call_owner_files_1");
    make_worker(tmp.path(), &worker);
    seed_owner_entry(tmp.path(), &worker, &cid, call_id);

    // The member asks for a harmless tool name with the owner's call_id.
    let out = run_once(&st, &member(), &worker, Some(&cid), "worker_status", call_id, &json!({})).await;
    assert!(!out_text(&out).contains(MARKER), "member received the owner's stored tool output via replay: {out}");
    assert_ne!(out["repeated"], json!(true), "member was served a replay of an owner entry: {out}");
}

#[tokio::test]
async fn exploit_member_read_more_does_not_return_owner_result() {
    let tmp = tempfile::tempdir().unwrap();
    let _g = super::super::settings::test_env::set_home(tmp.path());
    let st = state(tmp.path());
    let (worker, cid) = (uniq("cvi-w"), uniq("cvconv"));
    make_worker(tmp.path(), &worker);
    seed_owner_entry(tmp.path(), &worker, &cid, "call_owner_files_2");

    let out = run_tool(&st, &member(), &worker, Some(&cid), "read_more", "call_member_more_1", &json!({"part": 1})).await;
    assert!(!out_text(&out).contains(MARKER), "member read the owner's earlier result via read_more: {out}");
}

#[tokio::test]
async fn exploit_member_worker_status_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let _g = super::super::settings::test_env::set_home(tmp.path());
    let st = state(tmp.path());
    let worker = uniq("cvi-w");
    make_worker(tmp.path(), &worker);

    let out = run_tool(&st, &member(), &worker, None, "worker_status", "call_member_status_1", &json!({})).await;
    assert!(!out_text(&out).contains(DESC_MARKER), "member received the worker's live facts: {out}");
    assert_ne!(out["ok"], json!(true), "member worker_status succeeded: {out}");
    assert_eq!(out["refused"], json!(true), "member worker_status was not refused: {out}");
}

// ---- CONTROLS (pass before and after the fix) -------------------------------

#[tokio::test]
async fn control_owner_replay_of_own_call_id_returns_stored_output() {
    let tmp = tempfile::tempdir().unwrap();
    let _g = super::super::settings::test_env::set_home(tmp.path());
    let st = state(tmp.path());
    let (worker, cid, call_id) = (uniq("cvi-w"), uniq("cvconv"), "call_owner_files_3");
    make_worker(tmp.path(), &worker);
    seed_owner_entry(tmp.path(), &worker, &cid, call_id);

    let out = run_once(&st, &owner(), &worker, Some(&cid), "worker_files", call_id, &json!({"path": "secrets.txt"})).await;
    assert_eq!(out["repeated"], json!(true), "owner replay did not come from the log: {out}");
    assert!(out["output"].as_str().unwrap_or("").contains(MARKER), "owner replay lost the stored output: {out}");
}

#[tokio::test]
async fn control_owner_read_more_returns_earlier_result() {
    let tmp = tempfile::tempdir().unwrap();
    let _g = super::super::settings::test_env::set_home(tmp.path());
    let st = state(tmp.path());
    let (worker, cid) = (uniq("cvi-w"), uniq("cvconv"));
    make_worker(tmp.path(), &worker);
    seed_owner_entry(tmp.path(), &worker, &cid, "call_owner_files_4");

    let out = run_tool(&st, &owner(), &worker, Some(&cid), "read_more", "call_owner_more_1", &json!({"part": 1})).await;
    assert_eq!(out["ok"], json!(true), "{out}");
    assert!(out["output"].as_str().unwrap_or("").contains(MARKER), "owner read_more lost the earlier result: {out}");
}

#[tokio::test]
async fn control_owner_worker_status_is_served() {
    let tmp = tempfile::tempdir().unwrap();
    let _g = super::super::settings::test_env::set_home(tmp.path());
    let st = state(tmp.path());
    let worker = uniq("cvi-w");
    make_worker(tmp.path(), &worker);

    let out = run_tool(&st, &owner(), &worker, None, "worker_status", "call_owner_status_1", &json!({})).await;
    assert_ne!(out["code"], json!("converse_tool_member_refused"), "{out}");
    assert_eq!(out["refused"], json!(false), "{out}");
    assert_eq!(out["ok"], json!(true), "{out}");
    assert!(out["output"].as_str().unwrap_or("").contains(DESC_MARKER), "owner status lost the worker facts: {out}");
}

#[tokio::test]
async fn control_member_is_still_refused_amux_call() {
    let tmp = tempfile::tempdir().unwrap();
    let _g = super::super::settings::test_env::set_home(tmp.path());
    let st = state(tmp.path());
    let worker = uniq("cvi-w");
    make_worker(tmp.path(), &worker);

    let out = run_tool(&st, &member(), &worker, None, "amux_call", "call_member_mcp_1",
        &json!(r#"{"method":"get","path":"/api/board"}"#)).await;
    assert_eq!(out["refused"], json!(true), "{out}");
    assert_eq!(out["code"], json!("converse_tool_member_refused"), "{out}");
    assert_ne!(out["ok"], json!(true), "{out}");
}
