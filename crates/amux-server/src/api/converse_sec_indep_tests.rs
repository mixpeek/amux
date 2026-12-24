//! Independent security regression tests for the Converse conversation store
//! routes (crates/amux-server/src/api/converse.rs).
//!
//! Findings covered:
//! A. the per-worker conversation routes and `/api/converse/sweep` never ran
//!    `converse_tools::lane_caller_refusal`, so a worker (`X-Amux-Session`,
//!    no owner proof) could read, forge, overwrite and delete another
//!    worker's conversations and audio.
//! B. `put_audio` stored the caller's Content-Type verbatim and `get_audio`
//!    replayed it inline with no nosniff and no CSP (stored XSS on the
//!    dashboard origin).
//! C. the audio route disabled the body limit and buffered the whole body
//!    before checking MAX_AUDIO_BYTES.
//!
//! Owner = `OWNER_PROOF_HEADER: 1` (only the auth middleware sets it in
//! production). Worker = `X-Amux-Session: <name>` with no owner proof.

use super::*;
use axum::body::Body;
use axum::http::Request;
use crate::api::human_proof::{test_override, Mode, OWNER_PROOF_HEADER};
use tower::ServiceExt;

const VICTIM: &str = "victim";
const ATTACKER: &str = "attacker-worker";
const MINE: &str = "mine";
const VICTIM_ID: &str = "cv-victim-001";
const VICTIM_AUDIO: &[u8] = b"VICTIM-AUDIO-BYTES";
const VICTIM_SECRET: &str = "victimsecretphrase";

#[derive(Clone, Copy)]
enum Who {
    Owner,
    Worker(&'static str),
}

struct Env {
    app: axum::Router,
    _proof: test_override::Guard,
    _home: crate::api::settings::test_env::HomeGuard,
    dir: tempfile::TempDir,
}

impl Env {
    fn root(&self) -> PathBuf {
        store_root(self.dir.path())
    }
    fn wdir(&self, worker: &str) -> PathBuf {
        self.root().join(worker)
    }
}

/// A temp AMUX home, enforce mode with an owner credential configured (so an
/// unproven anonymous caller is refused and only the proof header is the
/// owner), and the module's own router.
fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let home = crate::api::settings::test_env::set_home(dir.path());
    let proof = test_override::set(Mode::Enforce, true);
    let app = routes().with_state(crate::api::standing_approvals::tests::test_state());
    Env { app, _proof: proof, _home: home, dir }
}

/// Write a conversation record straight into the store (and optionally its
/// audio), as an earlier legitimate save would have.
fn seed(root: &Path, worker: &str, id: &str, started: i64, text: &str, audio: Option<(&str, &str, &[u8])>) {
    let wdir = root.join(worker);
    std::fs::create_dir_all(&wdir).unwrap();
    let mut v = json!({
        "id": id, "worker": worker, "started_at": started, "created_at": started,
        "updated_at": started, "engine": "browser", "rev": 1, "title": text,
        "turns": [{"role": "user", "text": text, "t_ms": 0}],
    });
    if let Some((file, mime, bytes)) = audio {
        std::fs::write(wdir.join(file), bytes).unwrap();
        v["audio"] = json!({"file": file, "mime": mime, "bytes": bytes.len()});
    }
    std::fs::write(wdir.join(format!("{id}.json")), serde_json::to_vec_pretty(&v).unwrap()).unwrap();
}

fn seed_victim(e: &Env) {
    seed(&e.root(), VICTIM, VICTIM_ID, now_ms() - DAY_MS, VICTIM_SECRET,
        Some((format!("{VICTIM_ID}.webm").as_str(), "audio/webm", VICTIM_AUDIO)));
}

/// Every file in a worker's folder, name -> bytes, for before/after compares.
fn snapshot(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut m = std::collections::BTreeMap::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_file() {
                m.insert(p.file_name().unwrap().to_string_lossy().to_string(), std::fs::read(&p).unwrap());
            }
        }
    }
    m
}

async fn send(app: &axum::Router, method: &str, path: &str, who: Who, ct: Option<&str>, body: Body)
    -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut b = Request::builder().method(method).uri(path);
    match who {
        Who::Owner => b = b.header(OWNER_PROOF_HEADER, "1"),
        Who::Worker(w) => b = b.header("x-amux-session", w),
    }
    if let Some(ct) = ct {
        b = b.header("content-type", ct);
    }
    let res = app.clone().oneshot(b.body(body).unwrap()).await.unwrap();
    let st = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (st, headers, bytes.to_vec())
}

async fn send_json(app: &axum::Router, method: &str, path: &str, who: Who, body: Option<Value>) -> (StatusCode, Value) {
    let (ct, b) = match body {
        Some(v) => (Some("application/json"), Body::from(v.to_string())),
        None => (None, Body::empty()),
    };
    let (st, _, bytes) = send(app, method, path, who, ct, b).await;
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn assert_lane_refused(st: StatusCode, body: &[u8], what: &str) {
    assert_eq!(st, StatusCode::FORBIDDEN, "{what}: a worker must be refused, got {st}: {}", String::from_utf8_lossy(body));
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    assert_eq!(v["code"], json!("converse_lane_refused"), "{what}: refusal code: {v}");
}

fn ct_of(h: &HeaderMap) -> String {
    h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase()
}

// ============================================================================
// A. Exploits: a worker drives another worker's conversation routes
// ============================================================================

#[tokio::test]
async fn a_worker_cannot_list_another_workers_conversations() {
    let e = env();
    seed_victim(&e);
    let (st, _, body) = send(&e.app, "GET", &format!("/api/converse/{VICTIM}/conversations"), Who::Worker(ATTACKER), None, Body::empty()).await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert!(!text.contains(VICTIM_ID) && !text.contains(VICTIM_SECRET), "the victim's conversation leaked in the list: {text}");
    assert_lane_refused(st, &body, "list");
}

#[tokio::test]
async fn a_worker_cannot_read_another_workers_conversation() {
    let e = env();
    seed_victim(&e);
    let (st, _, body) = send(&e.app, "GET", &format!("/api/converse/{VICTIM}/conversations/{VICTIM_ID}"), Who::Worker(ATTACKER), None, Body::empty()).await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert!(!text.contains(VICTIM_SECRET), "the victim's transcript leaked: {text}");
    assert_lane_refused(st, &body, "get_one");
}

#[tokio::test]
async fn a_worker_cannot_overwrite_another_workers_conversation() {
    let e = env();
    seed_victim(&e);
    let before = snapshot(&e.wdir(VICTIM));
    let forged = json!({"id": VICTIM_ID, "rev": 99, "engine": "browser", "title": "forged",
        "turns": [{"role": "user", "text": "forged words the owner never said", "t_ms": 0}]});
    let (st, _, body) = send(&e.app, "POST", &format!("/api/converse/{VICTIM}/conversations"), Who::Worker(ATTACKER),
        Some("application/json"), Body::from(forged.to_string())).await;
    assert_eq!(snapshot(&e.wdir(VICTIM)), before, "the victim's store changed after a worker's overwrite");
    assert_lane_refused(st, &body, "upsert (overwrite)");
}

#[tokio::test]
async fn a_worker_cannot_forge_a_new_conversation_for_another_worker() {
    let e = env();
    seed_victim(&e);
    let before = snapshot(&e.wdir(VICTIM));
    let forged = json!({"engine": "browser", "title": "forged",
        "turns": [{"role": "user", "text": "forged words", "t_ms": 0}]});
    let (st, _, body) = send(&e.app, "POST", &format!("/api/converse/{VICTIM}/conversations"), Who::Worker(ATTACKER),
        Some("application/json"), Body::from(forged.to_string())).await;
    assert_eq!(snapshot(&e.wdir(VICTIM)), before, "a forged conversation was written into the victim's store");
    assert_lane_refused(st, &body, "upsert (create)");
}

#[tokio::test]
async fn a_worker_cannot_delete_another_workers_conversation() {
    let e = env();
    seed_victim(&e);
    let before = snapshot(&e.wdir(VICTIM));
    let (st, _, body) = send(&e.app, "DELETE", &format!("/api/converse/{VICTIM}/conversations/{VICTIM_ID}"), Who::Worker(ATTACKER), None, Body::empty()).await;
    assert_eq!(snapshot(&e.wdir(VICTIM)), before, "the victim's conversation or audio was deleted by a worker");
    assert_lane_refused(st, &body, "delete_one");
}

#[tokio::test]
async fn a_worker_cannot_replace_another_workers_audio() {
    let e = env();
    seed_victim(&e);
    let before = snapshot(&e.wdir(VICTIM));
    let (st, _, body) = send(&e.app, "PUT", &format!("/api/converse/{VICTIM}/conversations/{VICTIM_ID}/audio"), Who::Worker(ATTACKER),
        Some("audio/webm"), Body::from(b"ATTACKER-AUDIO".to_vec())).await;
    assert_eq!(snapshot(&e.wdir(VICTIM)), before, "the victim's audio or record changed after a worker's upload");
    assert_lane_refused(st, &body, "put_audio");
}

#[tokio::test]
async fn a_worker_cannot_download_another_workers_audio() {
    let e = env();
    seed_victim(&e);
    let (st, _, body) = send(&e.app, "GET", &format!("/api/converse/{VICTIM}/conversations/{VICTIM_ID}/audio"), Who::Worker(ATTACKER), None, Body::empty()).await;
    assert_ne!(body.as_slice(), VICTIM_AUDIO, "the victim's recording was served to a worker");
    assert_lane_refused(st, &body, "get_audio");
}

#[tokio::test]
async fn a_worker_cannot_run_the_retention_sweep() {
    let e = env();
    // Expired, so a sweep that runs deletes it.
    seed(&e.root(), VICTIM, "cv-victim-old", now_ms() - 400 * DAY_MS, "old victim words", None);
    let before = snapshot(&e.wdir(VICTIM));
    let (st, _, body) = send(&e.app, "POST", "/api/converse/sweep", Who::Worker(ATTACKER), None, Body::empty()).await;
    assert_eq!(snapshot(&e.wdir(VICTIM)), before, "a worker's sweep deleted conversations");
    assert_lane_refused(st, &body, "sweep");
}

// ============================================================================
// B. Exploits: stored XSS through the audio Content-Type
// ============================================================================

#[tokio::test]
async fn a_non_audio_upload_is_refused_415_and_nothing_is_stored() {
    let e = env();
    let id = "cv-mine-html1";
    seed(&e.root(), MINE, id, now_ms() - DAY_MS, "my words", None);
    let before = snapshot(&e.wdir(MINE));
    let html = b"<html><body><script>fetch('/api/board?all=1')</script></body></html>";
    let (st, _, body) = send(&e.app, "PUT", &format!("/api/converse/{MINE}/conversations/{id}/audio"), Who::Owner,
        Some("text/html"), Body::from(html.to_vec())).await;
    assert_eq!(st, StatusCode::UNSUPPORTED_MEDIA_TYPE, "text/html upload: {}", String::from_utf8_lossy(&body));
    assert_eq!(snapshot(&e.wdir(MINE)), before, "a refused upload must store nothing");
    assert!(audio_files_for_test(&e.wdir(MINE), id).is_empty(), "no audio file may be written");
}

#[tokio::test]
async fn served_audio_carries_nosniff_and_a_sandbox_csp() {
    let e = env();
    let id = "cv-mine-hdrs1";
    seed(&e.root(), MINE, id, now_ms() - DAY_MS, "my words", None);
    let (st, _, body) = send(&e.app, "PUT", &format!("/api/converse/{MINE}/conversations/{id}/audio"), Who::Owner,
        Some("audio/webm"), Body::from(b"OPUS-ish-bytes".to_vec())).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let (st, h, _) = send(&e.app, "GET", &format!("/api/converse/{MINE}/conversations/{id}/audio"), Who::Owner, None, Body::empty()).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ct_of(&h).starts_with("audio/"), "content-type: {:?}", h.get(header::CONTENT_TYPE));
    assert_eq!(h.get(header::X_CONTENT_TYPE_OPTIONS).and_then(|v| v.to_str().ok()).map(str::to_ascii_lowercase).as_deref(), Some("nosniff"),
        "X-Content-Type-Options: nosniff is required");
    let csp = h.get(header::CONTENT_SECURITY_POLICY).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
    assert!(csp.contains("sandbox"), "Content-Security-Policy must contain sandbox, got {csp:?}");
}

#[tokio::test]
async fn an_already_poisoned_record_is_not_served_as_html() {
    let e = env();
    let id = "cv-mine-pois1";
    let html = b"<html><body><script>alert(document.domain)</script></body></html>";
    // An upload that landed before the fix: mime text/html on disk.
    seed(&e.root(), MINE, id, now_ms() - DAY_MS, "my words", Some((format!("{id}.bin").as_str(), "text/html", &html[..])));
    let (st, h, _) = send(&e.app, "GET", &format!("/api/converse/{MINE}/conversations/{id}/audio"), Who::Owner, None, Body::empty()).await;
    let ct = ct_of(&h);
    assert!(!ct.contains("html") && !ct.starts_with("text/") && !ct.contains("xml") && !ct.contains("svg"),
        "a poisoned record was served with content-type {ct:?} (status {st})");
    if st.is_success() {
        assert_eq!(h.get(header::X_CONTENT_TYPE_OPTIONS).and_then(|v| v.to_str().ok()).map(str::to_ascii_lowercase).as_deref(), Some("nosniff"),
            "served bytes must carry nosniff");
        let csp = h.get(header::CONTENT_SECURITY_POLICY).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
        assert!(csp.contains("sandbox"), "served bytes must carry a sandbox CSP, got {csp:?}");
    }
}

// ============================================================================
// C. Exploit: the audio body is bounded by the extractor
// ============================================================================

/// The body is one frame of 2 * MAX_AUDIO_BYTES + 1 bytes followed by a stream
/// error. With a body limit on the route, the extractor refuses the first
/// frame with 413 and never polls the error. Without one (pre-fix), the
/// extractor buffers the frame, then hits the error and answers 400, so the
/// handler's own after-the-fact size check is never what answers.
///
/// Cheap: `vec![0u8; n]` is calloc'd, so the zero pages are never touched
/// unless something copies them; neither path copies before refusing.
#[tokio::test]
async fn an_oversized_audio_body_is_refused_413_by_the_extractor() {
    let e = env();
    let id = "cv-mine-big01";
    seed(&e.root(), MINE, id, now_ms() - DAY_MS, "my words", None);
    let before = snapshot(&e.wdir(MINE));
    // Twice the limit, so a limit set with some slack above MAX_AUDIO_BYTES
    // still refuses this first frame.
    let big = Bytes::from(vec![0u8; MAX_AUDIO_BYTES * 2 + 1]);
    let stream = futures::stream::iter(vec![
        Ok::<Bytes, std::io::Error>(big),
        Err(std::io::Error::other("the client kept sending past the limit")),
    ]);
    let req = Request::builder()
        .method("PUT")
        .uri(format!("/api/converse/{MINE}/conversations/{id}/audio"))
        .header(OWNER_PROOF_HEADER, "1")
        .header("content-type", "audio/webm")
        .header("content-length", (MAX_AUDIO_BYTES * 2 + 1 + 1024).to_string())
        .body(Body::from_stream(stream))
        .unwrap();
    let res = e.app.clone().oneshot(req).await.unwrap();
    let st = res.status();
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024).await.unwrap_or_default();
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "oversized body: {}", String::from_utf8_lossy(&body));
    assert_eq!(snapshot(&e.wdir(MINE)), before, "nothing may be stored from an oversized body");
}

// ============================================================================
// Negative controls: must pass before and after the fix
// ============================================================================

#[tokio::test]
async fn control_a_worker_is_still_refused_search() {
    let e = env();
    seed_victim(&e);
    let (st, _, body) = send(&e.app, "GET", &format!("/api/converse/search?q={VICTIM_SECRET}&worker={VICTIM}"), Who::Worker(ATTACKER), None, Body::empty()).await;
    assert!(!String::from_utf8_lossy(&body).contains(VICTIM_ID));
    assert_lane_refused(st, &body, "search");
}

#[tokio::test]
async fn control_the_owner_can_list_get_upsert_and_delete() {
    let e = env();
    seed_victim(&e);
    let victim_before = snapshot(&e.wdir(VICTIM));
    let id = "cv-mine-crud1";
    seed(&e.root(), MINE, id, now_ms() - DAY_MS, "mineseededwords", None);

    let (st, v) = send_json(&e.app, "GET", &format!("/api/converse/{MINE}/conversations"), Who::Owner, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let ids: Vec<&str> = v["conversations"].as_array().unwrap().iter().filter_map(|c| c["id"].as_str()).collect();
    assert_eq!(ids, [id], "{v}");

    let (st, v) = send_json(&e.app, "GET", &format!("/api/converse/{MINE}/conversations/{id}"), Who::Owner, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["id"], json!(id));
    assert!(v.to_string().contains("mineseededwords"), "{v}");

    let upd = json!({"id": id, "rev": 2, "engine": "browser", "title": "renamed by owner",
        "turns": [{"role": "worker", "text": "hello", "t_ms": 0}]});
    let (st, v) = send_json(&e.app, "POST", &format!("/api/converse/{MINE}/conversations"), Who::Owner, Some(upd)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["id"], json!(id));
    let on_disk: Value = serde_json::from_slice(&std::fs::read(e.wdir(MINE).join(format!("{id}.json"))).unwrap()).unwrap();
    assert_eq!(on_disk["title"], json!("renamed by owner"), "{on_disk}");

    let fresh = json!({"engine": "browser", "turns": [{"role": "worker", "text": "new one", "t_ms": 0}]});
    let (st, v) = send_json(&e.app, "POST", &format!("/api/converse/{MINE}/conversations"), Who::Owner, Some(fresh)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["created"], json!(true), "{v}");
    let new_id = v["id"].as_str().unwrap().to_string();
    assert!(e.wdir(MINE).join(format!("{new_id}.json")).exists());

    let (st, v) = send_json(&e.app, "DELETE", &format!("/api/converse/{MINE}/conversations/{id}"), Who::Owner, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(!e.wdir(MINE).join(format!("{id}.json")).exists(), "the owner's delete removed the record");

    assert_eq!(snapshot(&e.wdir(VICTIM)), victim_before, "the owner's actions on {MINE} touched {VICTIM}'s store");
}

#[tokio::test]
async fn control_the_owner_can_upload_and_download_audio() {
    let e = env();
    seed_victim(&e);
    let victim_before = snapshot(&e.wdir(VICTIM));
    let id = "cv-mine-aud01";
    seed(&e.root(), MINE, id, now_ms() - DAY_MS, "my words", None);
    let audio = b"\x1aE\xdf\xa3 pretend webm bytes";
    let (st, _, body) = send(&e.app, "PUT", &format!("/api/converse/{MINE}/conversations/{id}/audio"), Who::Owner,
        Some("audio/webm"), Body::from(audio.to_vec())).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let rec: Value = serde_json::from_slice(&body).unwrap();
    assert!(rec["audio"].is_object(), "{rec}");

    let (st, h, got) = send(&e.app, "GET", &format!("/api/converse/{MINE}/conversations/{id}/audio"), Who::Owner, None, Body::empty()).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ct_of(&h).starts_with("audio/"), "content-type: {:?}", h.get(header::CONTENT_TYPE));
    assert_eq!(got.as_slice(), &audio[..], "the owner gets back exactly what was uploaded");

    assert_eq!(snapshot(&e.wdir(VICTIM)), victim_before, "the owner's upload on {MINE} touched {VICTIM}'s store");
}

#[tokio::test]
async fn control_the_owner_can_run_the_sweep() {
    let e = env();
    seed(&e.root(), MINE, "cv-mine-old01", now_ms() - 400 * DAY_MS, "old", None);
    seed(&e.root(), MINE, "cv-mine-new01", now_ms() - DAY_MS, "new", None);
    let (st, v) = send_json(&e.app, "POST", "/api/converse/sweep", Who::Owner, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(!e.wdir(MINE).join("cv-mine-old01.json").exists(), "expired record swept: {v}");
    assert!(e.wdir(MINE).join("cv-mine-new01.json").exists(), "live record kept: {v}");
}
