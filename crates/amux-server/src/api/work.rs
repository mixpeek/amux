//! Work: a raw terminal for one piece of work (Home, the Work side).
//!
//! Owner, 2026-12-22: "spin up the terminal, do the work then never think about
//! it again and it doesnt use any resources ... no schedulers, directories tied
//! to it, descriptions, board, no coordination. but i can export it + context to
//! a worker (or promote it to a worker anytime)".
//!
//! No new primitive (A1): it is an isolated worker (the raw CLI, A9) carrying
//! `CC_WORK=1`. It runs in a scratch folder of its own, is left out of the
//! Workers list, and is archived once it has sat idle at a prompt
//! (`board_drive::retire_intent_workers`), which ends its processes and keeps
//! its conversation. The owner's next send wakes it (`session_verbs::send_post`).
//!
//! - `POST /api/work {text?, yolo?}`: start one.
//! - `POST /api/work/{name}/promote`: make it an ordinary worker.
//! - `POST /api/work/{name}/export {worker?, note?}`: write its conversation to
//!   a file and, when a worker is named, send that worker the file.

use super::{outcome_plan, session_verbs as sv, AppState};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

pub(crate) const WORK_KEY: &str = "CC_WORK";
pub(crate) const TITLE_KEY: &str = "CC_WORK_TITLE";
/// Minutes a Work terminal sits idle before it shuts down; scoped, 0 keeps it up.
pub(crate) const IDLE_MINUTES_KEY: &str = "AMUX_WORK_IDLE_MINUTES";
pub(crate) const IDLE_MINUTES_DEFAULT: f64 = 10.0;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/work", post(start))
        .route("/api/work/{name}/promote", post(promote))
        .route("/api/work/{name}/export", post(export))
}

fn refuse(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({"ok": false, "error": msg.into()}))).into_response()
}

pub(crate) fn is_work(name: &str) -> bool {
    sv::env_flag_on(sv::parse_env(name).get(WORK_KEY))
}

fn title_of(text: &str) -> String {
    if text.trim().is_empty() {
        return BLANK_TITLE.into();
    }
    super::intent::fallback_title(text).replace(['"', '\\', '$', '`'], "'")
}

const BLANK_TITLE: &str = "Terminal";

/// The first message into a blank terminal is what it is about.
pub(crate) fn title_if_blank(name: &str, text: &str) {
    if is_work(name) && sv::parse_env(name).get(TITLE_KEY) == Some(BLANK_TITLE) {
        sv::set_work_title(name, &title_of(text));
    }
}

fn create_body(name: &str, title: &str, text: &str, yolo: bool, dir: &str) -> Value {
    json!({"name": name, "dir": dir, "prompt": text, "isolated": true, "chat": false, "tags": [],
        "yolo": yolo, "worktree": false, "retire_when_done": true, "work_title": title})
}

fn scratch_dir(name: &str) -> std::path::PathBuf {
    crate::config::amux_home().join("work").join(name)
}

async fn start(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if headers.contains_key("x-amux-session") {
        return refuse(StatusCode::FORBIDDEN, "a Work terminal is started by a person; a worker has its own subagents");
    }
    let text = body["text"].as_str().unwrap_or("").trim().to_string();
    let taken = outcome_plan::taken_names(&crate::config::amux_home());
    let base = if text.is_empty() { "terminal".to_string() } else { outcome_plan::fallback_name(&text) };
    let name = outcome_plan::unique(&base, &taken);
    let title = title_of(&text);
    let dir = scratch_dir(&name).to_string_lossy().into_owned();
    let made = super::sessions_legacy::create_session_legacy(State(state), headers,
        Some(Json(create_body(&name, &title, &text, body["yolo"].as_bool().unwrap_or(false), &dir)))).await;
    if !made.status().is_success() {
        return made;
    }
    tracing::info!(session = %name, measured = true, n_considered = 1, verdict = "work_started", "a Work terminal was started");
    (StatusCode::CREATED, Json(json!({"ok": true, "name": name, "title": title}))).into_response()
}

/// Make it an ordinary worker. Its conversation is kept: isolation is cleared
/// through the worker's own config route, which records the live conversation.
async fn promote(State(state): State<AppState>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    if headers.contains_key("x-amux-session") {
        return refuse(StatusCode::FORBIDDEN, "promoting a Work terminal is the owner's call");
    }
    if !is_work(&name) {
        return refuse(StatusCode::NOT_FOUND, format!("{name} is not a Work terminal"));
    }
    let cleared = sv::config_patch(&state, &name, &json!({"isolated": false})).await;
    if !cleared.status().is_success() {
        return cleared;
    }
    if let Err(e) = sv::work_to_worker(&name) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    let applied = sv::apply_promotion(&state, &name).await;
    tracing::info!(session = %name, applied, measured = true, n_considered = 1, verdict = "work_promoted",
        "a Work terminal became a worker");
    Json(json!({"ok": true, "name": name, "applied": applied, "message": match applied {
        "after_turn" => format!("{name} is a worker now. It is mid-turn, so it joins the others when you restart it."),
        "failed" => format!("{name} is a worker now, but it did not start. Start it from Workers."),
        _ => format!("{name} is a worker now."),
    }})).into_response()
}

async fn export(State(state): State<AppState>, headers: HeaderMap, Path(name): Path<String>, Json(body): Json<Value>) -> Response {
    if headers.contains_key("x-amux-session") {
        return refuse(StatusCode::FORBIDDEN, "exporting a Work terminal is the owner's call");
    }
    if !is_work(&name) {
        return refuse(StatusCode::NOT_FOUND, format!("{name} is not a Work terminal"));
    }
    let text = sv::plain_transcript(&name).await;
    if text.trim().is_empty() {
        return refuse(StatusCode::CONFLICT, "there is no conversation to export yet");
    }
    let title = sv::parse_env(&name).get(TITLE_KEY).unwrap_or("Terminal").to_string();
    let dir = scratch_dir(&name);
    let path = dir.join(format!("{name}-context.md"));
    if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, format!("# {title}\n\n{text}\n"))) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("could not write {}: {e}", path.display()));
    }
    let shown = path.to_string_lossy().into_owned();
    let to = body["worker"].as_str().unwrap_or("").trim();
    if !to.is_empty() {
        if let Err(e) = super::conversations::owner_send_direct(&state, to, &export_message(&title, &shown, body["note"].as_str().unwrap_or(""))).await {
            return refuse(StatusCode::BAD_GATEWAY, format!("saved to {shown}, but {to} did not get it: {e}"));
        }
    }
    tracing::info!(session = %name, to, bytes = text.len(), measured = true, n_considered = 1, verdict = "work_exported",
        "a Work terminal's conversation was exported");
    Json(json!({"ok": true, "path": shown, "sent_to": to})).into_response()
}

fn export_message(title: &str, path: &str, note: &str) -> String {
    let note = note.trim();
    let ask = if note.is_empty() { "Take it from here." } else { note };
    format!("{ask}\n\nI started this in a terminal (\"{title}\"). The whole conversation is in @{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_work_terminal_is_a_raw_isolated_cli_with_nothing_tied_to_it() {
        let b = create_body("fix-nav", "Fix nav", "fix the nav", true, "/h/work/fix-nav");
        assert_eq!(b["isolated"], true, "no harness, no coordination");
        assert_eq!(b["tags"], json!([]), "no groups");
        assert_eq!(b["retire_when_done"], true, "it ends by itself");
        assert_eq!(b["prompt"], "fix the nav", "what was typed, unchanged");
        assert!(b.get("desc").is_none(), "no description");
    }

    #[test]
    fn a_title_is_safe_in_an_env_file_and_a_blank_terminal_has_one() {
        assert_eq!(title_of("  "), "Terminal");
        let t = title_of("say \"hi\" to $USER\nsecond line");
        assert_eq!(t, "say 'hi' to 'USER");
    }

    #[test]
    fn the_first_message_names_a_blank_terminal_and_only_that() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("b.env"), "CC_WORK=\"1\"\nCC_WORK_TITLE=\"Terminal\"\n").unwrap();
        title_if_blank("b", "convert the video");
        assert_eq!(sv::parse_env("b").get(TITLE_KEY), Some("convert the video"));
        title_if_blank("b", "now something else");
        assert_eq!(sv::parse_env("b").get(TITLE_KEY), Some("convert the video"));
    }

    #[test]
    fn an_export_leads_with_the_owners_note_and_names_the_file() {
        let m = export_message("Fix nav", "/h/x.md", "Land this");
        assert!(m.starts_with("Land this\n"), "{m}");
        assert!(m.contains("@/h/x.md"), "{m}");
        assert!(export_message("Fix nav", "/h/x.md", " ").starts_with("Take it from here."));
    }

    #[tokio::test]
    async fn starting_work_writes_an_isolated_flagged_worker_and_promoting_clears_it() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let st = super::super::standing_approvals::tests::test_state();
        let r = start(State(st.clone()), HeaderMap::new(), Json(json!({"text": "rename the photos"}))).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        let name = v["name"].as_str().unwrap().to_string();
        assert!(is_work(&name) && sv::session_is_isolated(&name));
        assert_eq!(sv::parse_env(&name).get(TITLE_KEY), Some("rename the photos"));
        assert_eq!(sv::parse_env(&name).get("CC_TAGS"), None);

        let mut peer = HeaderMap::new();
        peer.insert("x-amux-session", "someone".parse().unwrap());
        let r = promote(State(st.clone()), peer, Path(name.clone())).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert!(is_work(&name));

        let r = promote(State(st), HeaderMap::new(), Path(name.clone())).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(!is_work(&name) && !sv::session_is_isolated(&name));
        let env = sv::parse_env(&name);
        assert_eq!(env.get(crate::runtime_jobs::board_drive::RETIRE_WHEN_DONE_KEY), None, "a worker is not shut down on idle");
        assert_eq!(env.get("CC_DESC"), Some("rename the photos"), "routing can tell what it is for");
    }

    #[tokio::test]
    async fn shutting_down_keeps_it_wakeable_and_an_empty_one_exports_nothing() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let wd = home.path().join("work/zz-w");
        std::fs::create_dir_all(&wd).unwrap();
        std::fs::write(sessions.join("zz-w.env"), format!(
            "CC_DIR=\"{}\"\nCC_ISOLATED=\"1\"\nCC_WORK=\"1\"\nCC_WORK_TITLE=\"Fix nav\"\n",
            wd.display())).unwrap();
        let st = super::super::standing_approvals::tests::test_state();
        let (ok, why) = sv::archive_session(&st, "zz-w").await;
        assert!(ok, "{why}");
        assert_eq!(sv::parse_env("zz-w").get("CC_ARCHIVED"), Some("1"));
        assert!(is_work("zz-w"), "still a Work terminal, so the next send wakes it");
        let r = export(State(st), HeaderMap::new(), Path("zz-w".into()), Json(json!({}))).await;
        assert_eq!(r.status(), StatusCode::CONFLICT, "nothing was said, so there is nothing to export");
    }
}
