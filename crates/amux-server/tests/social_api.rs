//! /api/social against a local fake of YouTube (AA-42): the real handlers
//! upload through the resumable protocol, record the post, read its results,
//! and store window snapshots, with only the platform's origin swapped.

use amux_server::api::social::{self, SocialCtx};
use amux_server::api::AppState;
use amux_server::db::Store;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

#[derive(Default)]
struct Fake {
    origin: String,
    sent_privacy: Option<String>,
    upload_len: Option<usize>,
    bearer_seen: Vec<String>,
    analytics_rows: bool,
    devto_fail: bool,
    devto_keys: Vec<String>,
    devto_posts: Vec<Value>,
    thumb: Option<(String, String, usize)>,
    captions_body: Option<String>,
    captions_query: Option<String>,
    captions_scope_403: bool,
    /// YouTube refuses the upload session, or the account's token.
    upload_refused: bool,
    token_refused: bool,
}

type Shared = Arc<Mutex<Fake>>;

fn bearer(h: &HeaderMap) -> String {
    h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

async fn channels(State(f): State<Shared>) -> axum::response::Response {
    if f.lock().unwrap().token_refused {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": {"message": "Invalid Credentials"}}))).into_response();
    }
    Json(json!({"items": [{"snippet": {"title": "amux", "customUrl": "@amuxhq"}}]})).into_response()
}

async fn ig_me() -> Json<Value> {
    Json(json!({"id": "1", "username": "someone_else"}))
}

async fn open_session(State(f): State<Shared>, h: HeaderMap, Json(meta): Json<Value>) -> axum::response::Response {
    let mut f = f.lock().unwrap();
    if f.upload_refused {
        return (StatusCode::FORBIDDEN, Json(json!({"error": {"message": "The channel may not upload"}}))).into_response();
    }
    f.bearer_seen.push(bearer(&h));
    f.sent_privacy = meta["status"]["privacyStatus"].as_str().map(String::from);
    let loc = format!("{}/upload/session/1", f.origin);
    (StatusCode::OK, [("location", loc)], "").into_response()
}

async fn send_bytes(State(f): State<Shared>, body: Bytes) -> Json<Value> {
    let mut f = f.lock().unwrap();
    f.upload_len = Some(body.len());
    // An unaudited project: Google applies private whatever was asked.
    Json(json!({"id": "vid123", "status": {"privacyStatus": "private", "uploadStatus": "uploaded"}}))
}

async fn videos(Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    assert_eq!(q.get("id").map(String::as_str), Some("vid123"));
    Json(json!({"items": [{"statistics": {"viewCount": "42", "likeCount": "5", "commentCount": "2"}, "status": {"privacyStatus": "private", "uploadStatus": "processed"},
        "processingDetails": {"processingStatus": "succeeded"}}]}))
}

async fn reports(State(f): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    assert_eq!(q.get("filters").map(String::as_str), Some("video==vid123"));
    if !f.lock().unwrap().analytics_rows {
        return Json(json!({"columnHeaders": [], "rows": []}));
    }
    Json(json!({
        "columnHeaders": [{"name": "views"}, {"name": "likes"}, {"name": "comments"}, {"name": "shares"},
            {"name": "estimatedMinutesWatched"}, {"name": "averageViewDuration"}, {"name": "subscribersGained"}],
        "rows": [[40, 5, 2, 3, 11, 17, 1]],
    }))
}

async fn devto_create(State(f): State<Shared>, h: HeaderMap, Json(b): Json<Value>) -> axum::response::Response {
    // dev.to refuses a request with no User-Agent (403), and so does this fake.
    if !h.get("user-agent").and_then(|v| v.to_str().ok()).is_some_and(|ua| ua.starts_with("amux/")) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "forbidden: no user agent"}))).into_response();
    }
    let mut f = f.lock().unwrap();
    f.devto_keys.push(h.get("api-key").and_then(|v| v.to_str().ok()).unwrap_or("").to_string());
    if f.devto_fail {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "down for maintenance"}))).into_response();
    }
    f.devto_posts.push(b["article"].clone());
    let published = b["article"]["published"].as_bool().unwrap_or(false);
    Json(json!({"id": 555, "url": "https://dev.to/amux/eight-agents-555", "published": published})).into_response()
}

async fn devto_mine(h: HeaderMap) -> axum::response::Response {
    if h.get("user-agent").is_none() {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "forbidden: no user agent"}))).into_response();
    }
    Json(json!([{"id": 554, "page_views_count": 1}, {"id": 555, "page_views_count": 9, "public_reactions_count": 2, "comments_count": 1, "published": false, "url": "https://dev.to/amux/eight-agents-555"}])).into_response()
}

async fn thumbnails_set(State(f): State<Shared>, Query(q): Query<HashMap<String, String>>, h: HeaderMap, body: Bytes) -> Json<Value> {
    let ct = h.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    f.lock().unwrap().thumb = Some((q.get("videoId").cloned().unwrap_or_default(), ct, body.len()));
    Json(json!({"items": [{"default": {"url": "https://i.ytimg.com/x.jpg"}}]}))
}

async fn captions_insert(State(f): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> axum::response::Response {
    let mut f = f.lock().unwrap();
    if f.captions_scope_403 {
        return (StatusCode::FORBIDDEN, Json(json!({"error": {"code": 403, "message": "Request had insufficient authentication scopes.",
            "errors": [{"reason": "insufficientPermissions"}]}}))).into_response();
    }
    let mut keys: Vec<_> = q.iter().map(|(k, v)| format!("{k}={v}")).collect();
    keys.sort();
    f.captions_query = Some(keys.join("&"));
    f.captions_body = Some(String::from_utf8_lossy(&body).into_owned());
    Json(json!({"id": "cap1"})).into_response()
}

async fn fake_youtube() -> (String, Shared) {
    let shared: Shared = Arc::default();
    let app = Router::new()
        .route("/upload/youtube/v3/videos", post(open_session))
        .route("/upload/session/1", put(send_bytes))
        .route("/upload/youtube/v3/thumbnails/set", post(thumbnails_set))
        .route("/upload/youtube/v3/captions", post(captions_insert))
        .route("/youtube/v3/videos", get(videos))
        .route("/youtube/v3/channels", get(channels))
        .route("/instagram/me", get(ig_me))
        .route("/v2/reports", get(reports))
        .route("/devto/api/articles", post(devto_create))
        .route("/devto/api/articles/me/all", get(devto_mine))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    shared.lock().unwrap().origin = origin.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, shared)
}

fn state(dir: &tempfile::TempDir) -> AppState {
    AppState {
        store: Arc::new(Store::open(&dir.path().join("amux-test.db")).unwrap()),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    }
}

async fn call(app: &Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path).header("x-amux-session", "amux-gtm");
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn a_youtube_post_uploads_records_and_reads_back_its_results() {
    let (origin, fake) = fake_youtube().await;
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir);
    let ctx = SocialCtx::fake(&origin, "tok-1", &[("AMUX_SOCIAL_YOUTUBE_ACCOUNT", "hello@amux.io")]);
    let app = Router::new().nest("/api/social", social::routes_with(ctx.clone())).with_state(st.clone());

    let video = dir.path().join("short.mp4");
    std::fs::write(&video, vec![7u8; 4096]).unwrap();
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({
        "platform": "youtube", "file": video.to_str().unwrap(),
        "caption": "8 agents fixed 23 bugs overnight\namux.io", "privacy": "public",
    }))).await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    assert_eq!(v["post_id"], "vid123");
    assert_eq!(v["url"], "https://www.youtube.com/watch?v=vid123");
    assert_eq!(v["privacy_requested"], "public");
    assert_eq!(v["privacy_status"], "private");
    assert_eq!(v["processing_status"], "succeeded", "the record waits for a link that plays: {v}");
    assert!(v["notes"][0].as_str().unwrap().contains("AMUX_SOCIAL_PUBLIC"), "{v}");
    {
        let f = fake.lock().unwrap();
        assert_eq!(f.sent_privacy.as_deref(), Some("private"), "public posting is the owner's switch");
        assert_eq!(f.upload_len, Some(4096), "every byte of the file was sent");
        assert_eq!(f.bearer_seen, ["Bearer tok-1"]);
    }
    let id = v["id"].as_i64().unwrap();

    // The ledger names the post, who posted it, and when each window falls due.
    let (_, list) = call(&app, "GET", "/api/social/posts?platform=youtube", None).await;
    assert_eq!(list["measured"], true);
    let p = &list["posts"][0];
    assert_eq!(p["session"], "amux-gtm");
    assert_eq!(p["account"], "hello@amux.io");
    assert_eq!(p["title"], "8 agents fixed 23 bugs overnight");
    assert_eq!(p["windows"]["24h"]["measured"], false);
    assert_eq!(p["windows"]["24h"]["due_at"], p["posted_at"].as_i64().unwrap() + 86_400);

    // Live read before Analytics has rows: counters are measured, Analytics says it is not.
    let (code, m) = call(&app, "GET", &format!("/api/social/posts/{id}/metrics"), None).await;
    assert_eq!(code, StatusCode::OK, "{m}");
    assert_eq!(m["metrics"]["views"], 42);
    assert_eq!(m["metrics"]["engagement"], 7);
    assert_eq!(m["metrics"]["impressions"], Value::Null);
    assert_eq!(m["metrics"]["sources"]["analytics"]["measured"], false);

    // A post made in the browser, tracked 25 hours later: the pass snapshots its 24h window.
    fake.lock().unwrap().analytics_rows = true;
    let back = chrono::Utc::now().timestamp() - 90_000;
    let (code, t) = call(&app, "POST", "/api/social/posts/track", Some(json!({"platform": "youtube", "post_id": "vid123x", "posted_at": back}))).await;
    assert_eq!(code, StatusCode::CREATED, "{t}");
    // Same video id as the fake serves, so point the tracked row at it.
    st.store
        .write_async(|c| {
            c.execute("DELETE FROM social_posts WHERE origin = 'api'", [])?;
            c.execute("UPDATE social_posts SET post_id = 'vid123' WHERE post_id = 'vid123x'", [])?;
            Ok(amux_server::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await
        .unwrap();
    let pass = social::snapshot_pass(&ctx, &st).await;
    assert_eq!(pass["n_considered"], 1, "{pass}");
    assert_eq!(pass["ok"], 1, "{pass}");
    let tid = t["id"].as_i64().unwrap();
    let (_, one) = call(&app, "GET", &format!("/api/social/posts/{tid}"), None).await;
    let snap = &one["windows"]["24h"];
    assert_eq!(snap["measured"], true, "{one}");
    assert_eq!(snap["metrics"]["shares"], 3);
    assert_eq!(snap["metrics"]["engagement"], 10);
    assert_eq!(snap["metrics"]["watch_minutes"], 11);
    assert_eq!(one["windows"]["72h"]["measured"], false, "72h is not due yet");
    let again = social::snapshot_pass(&ctx, &st).await;
    assert_eq!(again["n_considered"], 0, "a measured window is not read twice");
}

#[tokio::test]
async fn every_listed_platform_is_built_and_bad_input_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = SocialCtx::fake("http://127.0.0.1:9", "t", &[("AMUX_SOCIAL_PUBLIC", "1")]);
    let app = Router::new().nest("/api/social", social::routes_with(ctx)).with_state(state(&dir));
    // TikTok and Threads are browser publishers: a draft that names no
    // account is refused before any browser starts.
    for p in ["tiktok", "threads"] {
        let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": p, "file": "/x.mp4"}))).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{p}: {v}");
    }
    let (code, _) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "myspace", "file": "/x.mp4"}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "youtube", "account": "a@b.c", "file": "/nope.mp4"}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    let img = dir.path().join("card.png");
    std::fs::write(&img, b"png").unwrap();
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "youtube", "account": "a@b.c", "file": img.to_str().unwrap(), "caption": "x"}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(v["error"].as_str().unwrap().contains("videos only"), "{v}");
    let (_, d) = call(&app, "GET", "/api/social", None).await;
    assert_eq!(d["public_posting"], true);
    let platforms = d["platforms"].as_array().unwrap();
    assert_eq!(platforms.len(), 7);
    assert!(platforms.iter().all(|p| p["status"] == "built"), "{d}");
}

async fn queue_row(app: &Router, id: i64) -> Value {
    let (_, q) = call(app, "GET", "/api/social/queue?status=all", None).await;
    q["queue"].as_array().unwrap().iter().find(|r| r["id"] == id).cloned().unwrap_or(Value::Null)
}

async fn force_due(st: &AppState) {
    st.store
        .write_async(|c| {
            c.execute("UPDATE social_queue SET next_attempt_at = 0 WHERE status = 'queued'", [])?;
            Ok(amux_server::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn one_call_queues_a_post_for_several_platforms_and_the_job_publishes_each() {
    use amux_server::api::social_publish;
    let (origin, fake) = fake_youtube().await;
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir);
    let ctx = SocialCtx::fake(&origin, "tok-1", &[("AMUX_SOCIAL_YOUTUBE_ACCOUNT", "hello@amux.io"), ("DEVTO_API_KEY", "dk-1")]);
    let app = Router::new().nest("/api/social", social::routes_with(ctx.clone())).with_state(st.clone());
    let video = dir.path().join("short.mp4");
    std::fs::write(&video, vec![7u8; 2048]).unwrap();

    // A post for later stays queued; nothing is sent before its time.
    let later = chrono::Utc::now().timestamp() + 3600;
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({
        "platforms": ["youtube", "devto"], "scheduled_at": later, "file": video.to_str().unwrap(),
        "title": "Eight agents", "caption": "8 agents fixed 23 bugs overnight",
    }))).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{v}");
    let group = v["group_id"].as_str().unwrap().to_string();
    let rows = v["queued"].as_array().unwrap().clone();
    assert_eq!(rows.len(), 2, "one row per platform: {v}");
    assert!(rows.iter().all(|r| r["group_id"] == group.as_str() && r["status"] == "queued" && r["scheduled_at"] == later), "{v}");
    let pass = social_publish::publish_pass(&ctx, &st).await;
    assert_eq!(pass["n_considered"], 0, "not due yet: {pass}");
    assert!(fake.lock().unwrap().upload_len.is_none(), "nothing was sent early");

    // Moved to now, the job publishes both and records each in the ledger.
    let ids: Vec<i64> = rows.iter().map(|r| r["id"].as_i64().unwrap()).collect();
    for id in &ids {
        let (code, r) = call(&app, "POST", &format!("/api/social/queue/{id}/reschedule"), Some(json!({"scheduled_at": "now"}))).await;
        assert_eq!(code, StatusCode::OK, "{r}");
    }
    let pass = social_publish::publish_pass(&ctx, &st).await;
    assert_eq!((pass["posted"].clone(), pass["failed"].clone()), (json!(2), json!(0)), "{pass}");
    let yt = queue_row(&app, ids[0]).await;
    let dv = queue_row(&app, ids[1]).await;
    assert_eq!((yt["status"].clone(), yt["post_id"].clone()), (json!("posted"), json!("vid123")), "{yt}");
    assert_eq!((dv["status"].clone(), dv["post_id"].clone()), (json!("posted"), json!("555")), "{dv}");
    assert!(dv["notes"].as_str().unwrap_or("").contains("draft"), "the owner switch is off, and the row says so: {dv}");
    assert_eq!(dv["error"], Value::Null, "{dv}");
    {
        let f = fake.lock().unwrap();
        assert_eq!(f.upload_len, Some(2048));
        assert_eq!(f.devto_keys, ["dk-1"], "the dev.to key goes in its api-key header");
        assert_eq!(f.devto_posts[0]["published"], false, "public posting is the owner's switch");
        assert_eq!(f.devto_posts[0]["title"], "Eight agents");
    }
    let (_, list) = call(&app, "GET", "/api/social/posts", None).await;
    assert!(list["posts"].as_array().unwrap().iter().all(|p| p["origin"] == "queue" && p["session"] == "amux-gtm"), "{list}");
    let devto_row = dv["post_row"].as_i64().unwrap();
    let (code, m) = call(&app, "GET", &format!("/api/social/posts/{devto_row}/metrics"), None).await;
    assert_eq!(code, StatusCode::OK, "{m}");
    assert_eq!((m["metrics"]["views"].clone(), m["metrics"]["engagement"].clone()), (json!(9), json!(3)), "{m}");
    let again = social_publish::publish_pass(&ctx, &st).await;
    assert_eq!(again["n_considered"], 0, "a posted row is never published twice: {again}");
}

#[tokio::test]
async fn a_queued_post_retries_then_fails_and_an_unanswered_one_is_never_resent() {
    use amux_server::api::social_publish;
    let (origin, fake) = fake_youtube().await;
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir);
    let ctx = SocialCtx::fake(&origin, "t", &[("DEVTO_API_KEY", "dk-1")]);
    let app = Router::new().nest("/api/social", social::routes_with(ctx.clone())).with_state(st.clone());

    // Refused when queued, not when due: nothing is half-queued.
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({"platforms": ["devto", "youtube"], "scheduled_at": "now", "caption": "x", "title": "T"}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "youtube has no account or file: {v}");
    assert_eq!(v["platform"], "youtube");
    let (code, _) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "devto", "scheduled_at": 1000, "caption": "x", "title": "T"}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "a time in the past is refused");
    let (_, q) = call(&app, "GET", "/api/social/queue?status=all", None).await;
    assert_eq!(q["n_considered"], 0, "{q}");

    // A platform that is down: retried with a backoff, then failed with its error.
    fake.lock().unwrap().devto_fail = true;
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "devto", "scheduled_at": "now", "caption": "body", "title": "T"}))).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{v}");
    let id = v["queued"][0]["id"].as_i64().unwrap();
    let pass = social_publish::publish_pass(&ctx, &st).await;
    assert_eq!(pass["retried"], 1, "{pass}");
    let r = queue_row(&app, id).await;
    assert_eq!((r["status"].clone(), r["attempts"].clone()), (json!("queued"), json!(1)), "{r}");
    assert!(r["next_attempt_at"].as_i64().unwrap() > chrono::Utc::now().timestamp(), "backs off: {r}");
    assert!(r["error"].as_str().unwrap().contains("maintenance"), "{r}");
    for _ in 0..2 {
        force_due(&st).await;
        social_publish::publish_pass(&ctx, &st).await;
    }
    let r = queue_row(&app, id).await;
    assert_eq!((r["status"].clone(), r["attempts"].clone()), (json!("failed"), json!(3)), "{r}");
    assert_eq!(fake.lock().unwrap().devto_keys.len(), 3, "three tries in all");

    // A failed post can be retried by rescheduling it; a cancelled one cannot.
    fake.lock().unwrap().devto_fail = false;
    let (code, _) = call(&app, "POST", &format!("/api/social/queue/{id}/cancel"), None).await;
    assert_eq!(code, StatusCode::OK);
    let (code, v) = call(&app, "POST", &format!("/api/social/queue/{id}/cancel"), None).await;
    assert_eq!(code, StatusCode::CONFLICT, "{v}");
    let (code, _) = call(&app, "POST", &format!("/api/social/queue/{id}/reschedule"), Some(json!({"scheduled_at": "now"}))).await;
    assert_eq!(code, StatusCode::CONFLICT, "a cancelled post stays cancelled");
    let (code, _) = call(&app, "POST", "/api/social/queue/99999/cancel", None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);

    // A row a stopped server left mid-publish may be live: marked uncertain,
    // never re-sent on its own, and re-sent only with force.
    let (_, v) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "devto", "scheduled_at": "now", "caption": "body", "title": "T2"}))).await;
    let id = v["queued"][0]["id"].as_i64().unwrap();
    st.store
        .write_async(move |c| {
            c.execute("UPDATE social_queue SET status = 'publishing', claimed_by = 'a-dead-process' WHERE id = ?1", [id])?;
            Ok(amux_server::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await
        .unwrap();
    let sent_before = fake.lock().unwrap().devto_keys.len();
    let pass = social_publish::publish_pass(&ctx, &st).await;
    assert_eq!(pass["n_considered"], 0, "{pass}");
    let r = queue_row(&app, id).await;
    assert_eq!(r["status"], "uncertain", "{r}");
    assert_eq!(fake.lock().unwrap().devto_keys.len(), sent_before, "not re-sent");
    let (code, v) = call(&app, "POST", &format!("/api/social/queue/{id}/reschedule"), Some(json!({"scheduled_at": "now"}))).await;
    assert_eq!(code, StatusCode::CONFLICT, "{v}");
    assert!(v["error"].as_str().unwrap().contains("force"), "{v}");
    let (code, _) = call(&app, "POST", &format!("/api/social/queue/{id}/reschedule"), Some(json!({"scheduled_at": "now", "force": true}))).await;
    assert_eq!(code, StatusCode::OK);
    let pass = social_publish::publish_pass(&ctx, &st).await;
    assert_eq!(pass["posted"], 1, "{pass}");

    // A publish THIS process started and never finished is reported
    // uncertain after 30 minutes instead of staying `publishing` forever
    // (implicit state machines inventory, #17). The claim is taken by a real
    // pass, then aged, so the row carries this process's own claim id.
    let (_, v) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "devto", "scheduled_at": "now", "caption": "body", "title": "T3"}))).await;
    let id = v["queued"][0]["id"].as_i64().unwrap();
    let me: String = {
        // The dead-process row above was swept, so the posted row's claim is ours.
        let c = st.store.read().unwrap();
        c.query_row("SELECT claimed_by FROM social_queue WHERE status = 'posted' ORDER BY id DESC LIMIT 1", [], |r| r.get(0)).unwrap()
    };
    st.store
        .write_async(move |c| {
            c.execute("UPDATE social_queue SET status = 'publishing', claimed_by = ?2, claimed_at = ?3 WHERE id = ?1",
                rusqlite::params![id, me, chrono::Utc::now().timestamp() - 3600])?;
            Ok(amux_server::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await
        .unwrap();
    let sent_before = fake.lock().unwrap().devto_keys.len();
    social_publish::publish_pass(&ctx, &st).await;
    let r = queue_row(&app, id).await;
    assert_eq!(r["status"], "uncertain", "a hung publish of this process is reported: {r}");
    assert!(r["error"].as_str().unwrap_or("").contains("30 minutes"), "{r}");
    assert_eq!(fake.lock().unwrap().devto_keys.len(), sent_before, "not re-sent");
}

#[test]
fn publish_times_parse_in_every_form_the_cli_sends() {
    use amux_server::api::social_publish::parse_when;
    assert_eq!(parse_when(&json!(1_800_000_000)), Ok(1_800_000_000));
    assert_eq!(parse_when(&json!("1800000000")), Ok(1_800_000_000));
    assert_eq!(parse_when(&json!("2027-01-15T15:00:00Z")), Ok(1_800_025_200));
    assert!(parse_when(&json!("2027-01-15T15:00")).is_ok());
    assert!(parse_when(&json!("next tuesday")).is_err());
}

#[tokio::test]
async fn next_puts_each_post_in_its_accounts_next_free_slot() {
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir);
    let ctx = SocialCtx::fake("http://127.0.0.1:9", "t", &[("DEVTO_API_KEY", "dk-1"), ("AMUX_SOCIAL_DEVTO_ACCOUNT", "amux")]);
    let app = Router::new().nest("/api/social", social::routes_with(ctx)).with_state(st.clone());

    // No slots: refused clearly, and nothing is queued.
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "devto", "scheduled_at": "next", "caption": "x", "title": "T"}))).await;
    assert_eq!(code, StatusCode::CONFLICT, "{v}");
    assert!(v["error"].as_str().unwrap().contains("no posting slots"), "{v}");
    assert!(v["error"].as_str().unwrap().contains("PUT /api/social/slots/devto/amux"), "{v}");
    let (_, q) = call(&app, "GET", "/api/social/queue?status=all", None).await;
    assert_eq!(q["n_considered"], 0, "{q}");

    // Bad slot text and an unknown zone are refused.
    let (code, _) = call(&app, "PUT", "/api/social/slots/devto/amux", Some(json!({"times": ["someday 09:00"]}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, _) = call(&app, "PUT", "/api/social/slots/devto/amux", Some(json!({"times": ["mon 09:00"], "tz": "Mars/Base"}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, _) = call(&app, "PUT", "/api/social/slots/myspace/amux", Some(json!({"times": ["mon 09:00"]}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "only platforms with a publisher take slots");

    let (code, s) = call(&app, "PUT", "/api/social/slots/devto/amux", Some(json!({"days": ["daily"], "times": ["09:00", "13:00"], "tz": "UTC"}))).await;
    assert_eq!(code, StatusCode::OK, "{s}");
    assert_eq!(s["times"].as_array().unwrap().len(), 14, "{s}");
    assert_eq!(s["tz_effective"], "UTC");
    let first_free = s["next_free"].as_i64().unwrap();
    let (_, all) = call(&app, "GET", "/api/social/slots", None).await;
    assert_eq!(all["n_considered"], 1, "{all}");

    // Two posts in a row take two different slots, the earliest free first.
    let (code, a) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "devto", "scheduled_at": "next", "caption": "one", "title": "T1"}))).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{a}");
    assert_eq!(a["slots"][0]["scheduled_at"], first_free, "{a}");
    assert_eq!(a["queued"][0]["scheduled_at"], first_free, "{a}");
    assert!(a["slots"][0]["local"].as_str().unwrap().contains("UTC"), "{a}");
    let (code, b) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "devto", "slot": true, "caption": "two", "title": "T2"}))).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{b}");
    let second = b["slots"][0]["scheduled_at"].as_i64().unwrap();
    assert!(second > first_free, "the taken slot is skipped: {a} {b}");
    assert!(second - first_free <= 86_400, "09:00 and 13:00 daily leave no more than a day between: {b}");

    // Cancelling the first frees its slot for the next post.
    let id = a["queued"][0]["id"].as_i64().unwrap();
    let (code, _) = call(&app, "POST", &format!("/api/social/queue/{id}/cancel"), None).await;
    assert_eq!(code, StatusCode::OK);
    let (_, c) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "devto", "scheduled_at": "next", "caption": "three", "title": "T3"}))).await;
    assert_eq!(c["slots"][0]["scheduled_at"], first_free, "{c}");

    // slot with an explicit time is a contradiction.
    let (code, _) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "devto", "slot": true, "scheduled_at": "now", "caption": "x", "title": "T"}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);

    // The queue's since filter keeps old rows out of the dashboard's window.
    let (_, q) = call(&app, "GET", &format!("/api/social/queue?status=all&since={}", first_free + 1), None).await;
    assert!(q["queue"].as_array().unwrap().iter().all(|r| r["scheduled_at"].as_i64().unwrap() > first_free), "{q}");

    // Clearing the slots refuses the next slotted post again.
    let (code, _) = call(&app, "PUT", "/api/social/slots/devto/amux", Some(json!({"times": []}))).await;
    assert_eq!(code, StatusCode::OK);
    let (code, _) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "devto", "scheduled_at": "next", "caption": "x", "title": "T"}))).await;
    assert_eq!(code, StatusCode::CONFLICT);
}

#[tokio::test]
async fn analytics_route_sums_stored_windows_per_account() {
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir);
    let ctx = SocialCtx::fake("http://127.0.0.1:9", "t", &[]);
    let app = Router::new().nest("/api/social", social::routes_with(ctx)).with_state(st.clone());
    let now = chrono::Utc::now().timestamp();
    st.store
        .write_async(move |c| {
            c.execute("INSERT INTO social_posts (id, platform, account, post_id, caption, posted_at) VALUES (1, 'x', 'amux', 't1', 'hello', ?1)", [now - 86_400 * 3])?;
            c.execute("INSERT INTO social_posts (id, platform, account, post_id, caption, posted_at) VALUES (2, 'x', 'amux', 't2', 'again', ?1)", [now - 86_400 * 2])?;
            c.execute("INSERT INTO social_post_metrics (post_row, win, fetched_at, metrics, measured, attempts) VALUES (1, '72h', 1, '{\"impressions\": 300, \"likes\": 4, \"replies\": 1, \"retweets\": 2, \"bookmarks\": 1}', 1, 1)", [])?;
            c.execute("INSERT INTO social_post_metrics (post_row, win, fetched_at, metrics, measured, attempts) VALUES (2, '24h', 1, '{\"impressions\": 100, \"likes\": 1, \"replies\": 0, \"retweets\": 0}', 1, 1)", [])?;
            Ok(amux_server::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await
        .unwrap();
    let (code, v) = call(&app, "GET", "/api/social/analytics?platform=x&days=30", None).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["measured"], true);
    assert_eq!(v["n_considered"], 2);
    let a = &v["accounts"][0];
    assert_eq!((a["account"].clone(), a["posts"].clone()), (json!("amux"), json!(2)), "{v}");
    assert_eq!(a["totals"], json!({"impressions": 400, "likes": 5, "comments": 1, "shares": 2, "saves": 1}), "{v}");
    let (_, none) = call(&app, "GET", "/api/social/analytics?platform=instagram", None).await;
    assert_eq!((none["measured"].clone(), none["n_considered"].clone()), (json!(true), json!(0)), "an empty answer still says it measured");
}

/// Owner, 2026-12-13 (MSG-149283, MSG-149291): a worker's post needs no
/// approval; it goes into the schedule queue. A post held before that change
/// is released to its own time on the next pass, unless its time has already
/// passed: released then it would publish at once, days late.
#[tokio::test]
async fn a_workers_public_post_is_queued_and_a_held_one_still_ahead_is_released() {
    use amux_server::api::social_publish;
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir);
    let ctx = SocialCtx::fake("http://127.0.0.1:9", "t", &[("AMUX_SOCIAL_PUBLIC", "1"), ("DEVTO_API_KEY", "dk-1")]);
    let app = Router::new().nest("/api/social", social::routes_with(ctx.clone())).with_state(st.clone());
    let later = chrono::Utc::now().timestamp() + 3600;
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({
        "platforms": ["devto"], "scheduled_at": later, "title": "t", "caption": "a worker's public post",
    }))).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["held_for_owner"], false, "{v}");
    assert_eq!(v["queued"][0]["status"], "queued", "{v}");

    // Two posts held under the old rule: one still ahead, one whose time passed.
    let now = chrono::Utc::now().timestamp();
    st.store
        .write_async(move |c| {
            for (id, at) in [(901_i64, now + 7200), (902, now - 3 * 86400)] {
                c.execute(
                    "INSERT INTO social_queue (id, group_id, platform, account, draft, scheduled_at, next_attempt_at, session, created_at, updated_at, status)
                     VALUES (?1, 'g', 'devto', '', '{}', ?2, ?2, 'gtm', ?3, ?3, 'held')",
                    rusqlite::params![id, at, now],
                )?;
            }
            Ok(amux_server::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await
        .unwrap();
    social_publish::publish_pass(&ctx, &st).await;
    let ahead = queue_row(&app, 901).await;
    let late = queue_row(&app, 902).await;
    assert_eq!((ahead["status"].clone(), ahead["scheduled_at"].clone()), (json!("queued"), json!(now + 7200)), "released to its own time: {ahead}");
    assert_eq!(late["status"], "held", "a post past its time is not published days late: {late}");
}

#[tokio::test]
async fn a_youtube_post_sets_its_thumbnail_and_captions_and_reports_a_missing_scope() {
    let (origin, fake) = fake_youtube().await;
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir);
    let ctx = SocialCtx::fake(&origin, "tok-1", &[("AMUX_SOCIAL_YOUTUBE_ACCOUNT", "hello@amux.io")]);
    let app = Router::new().nest("/api/social", social::routes_with(ctx.clone())).with_state(st.clone());
    let video = dir.path().join("short.mp4");
    std::fs::write(&video, vec![7u8; 4096]).unwrap();
    let thumb = dir.path().join("youtube-1280x720.jpg");
    std::fs::write(&thumb, vec![9u8; 2048]).unwrap();
    let srt = dir.path().join("short.srt");
    std::fs::write(&srt, "1\n00:00:00,000 --> 00:00:02,000\nhello amux\n").unwrap();

    let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({
        "platform": "youtube", "file": video.to_str().unwrap(), "caption": "a title", "privacy": "private",
        "thumbnail": thumb.to_str().unwrap(), "captions": srt.to_str().unwrap(), "captions_language": "en-US",
    }))).await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    assert_eq!(v["thumbnail"]["status"], "ok", "{v}");
    assert_eq!(v["captions"]["status"], "ok", "{v}");
    {
        let f = fake.lock().unwrap();
        assert_eq!(f.thumb, Some(("vid123".to_string(), "image/jpeg".to_string(), 2048)), "thumbnails.set got the video id and every byte");
        assert_eq!(f.captions_query.as_deref(), Some("part=snippet&uploadType=multipart"));
        let body = f.captions_body.clone().unwrap();
        assert!(body.contains("\"videoId\":\"vid123\"") && body.contains("\"language\":\"en-US\""), "{body}");
        assert!(body.contains("hello amux"), "the .srt is the second part: {body}");
    }

    // A grant without youtube.force-ssl: the video and thumbnail still land, the
    // captions step says what is missing, and the post is not failed.
    fake.lock().unwrap().captions_scope_403 = true;
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({
        "platform": "youtube", "file": video.to_str().unwrap(), "caption": "again", "privacy": "private",
        "captions": srt.to_str().unwrap(),
    }))).await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    assert_eq!(v["captions"]["status"], "failed");
    assert!(v["captions"]["error"].as_str().unwrap().contains("lacks youtube.force-ssl"), "{v}");
    assert!(v.get("thumbnail").is_none() || v["thumbnail"].is_null(), "no thumbnail asked for: {v}");

    // Bad inputs are refused before anything is uploaded.
    let txt = dir.path().join("thumb.gif");
    std::fs::write(&txt, b"GIF").unwrap();
    for (extra, want) in [
        (json!({"thumbnail": txt.to_str().unwrap()}), ".jpg, .jpeg or .png"),
        (json!({"thumbnail": "/nope.jpg"}), "no such thumbnail"),
        (json!({"captions": thumb.to_str().unwrap()}), ".srt"),
    ] {
        let mut b = json!({"platform": "youtube", "file": video.to_str().unwrap(), "caption": "x", "privacy": "private"});
        for (k, val) in extra.as_object().unwrap() { b[k] = val.clone(); }
        let (code, v) = call(&app, "POST", "/api/social/posts", Some(b)).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
        assert!(v.to_string().contains(want), "{want}: {v}");
    }
    let big = dir.path().join("big.png");
    std::fs::write(&big, vec![0u8; 2 * 1024 * 1024 + 1]).unwrap();
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "youtube", "file": video.to_str().unwrap(), "caption": "x", "thumbnail": big.to_str().unwrap()}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "over 2 MB: {v}");
    // Not a YouTube post at all.
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "devto", "caption": "x", "title": "T", "thumbnail": thumb.to_str().unwrap()}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("YouTube only"), "{v}");
}

/// A request from the dashboard: no worker header.
async fn call_owner(app: &Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path);
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    let res = app.clone().oneshot(req.body(body.map_or(Body::empty(), |b| Body::from(b.to_string()))).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn sql(st: &AppState, q: &'static str) {
    st.store
        .write_async(move |c| {
            c.execute(q, [])?;
            Ok(amux_server::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await
        .unwrap();
}

fn account<'a>(list: &'a Value, platform: &str, name: &str) -> &'a Value {
    list["accounts"].as_array().unwrap().iter().find(|a| a["platform"] == platform && a["account"] == name)
        .unwrap_or_else(|| panic!("{platform}/{name} is not listed: {list}"))
}

/// Queue row 159 (LinkedIn as amux, 2026-12-21 08:30) failed and its worker
/// was never told: a failure only emitted an event nobody subscribed to.
#[tokio::test]
async fn a_failed_post_tells_its_responsible_worker_once() {
    use amux_server::api::social_publish;
    let (origin, fake) = fake_youtube().await;
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir);
    let ctx = SocialCtx::fake(&origin, "t", &[("AMUX_SOCIAL_YOUTUBE_ACCOUNT", "hello@amux.io")]);
    let app = Router::new().nest("/api/social", social::routes_with(ctx.clone())).with_state(st.clone());
    let sent = || ctx.notified.lock().unwrap().clone();

    // Row 159 as it was stored.
    sql(&st, "INSERT INTO social_queue (id, group_id, platform, account, draft, scheduled_at, next_attempt_at, session, created_at, updated_at, status, error)
        VALUES (159, 'sg-1', 'linkedin', 'amux', '{\"platform\":\"linkedin\",\"account\":\"amux\"}', 1, 1, 'amux-social-media', 1, strftime('%s','now'), 'failed',
        'LinkedIn showed no composer for the amux company page')").await;
    social_publish::publish_pass(&ctx, &st).await;
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, "amux-social-media");
    for part in ["159", "LinkedIn", "as amux", "showed no composer"] {
        assert!(got[0].1.contains(part), "the message names {part}: {}", got[0].1);
    }
    let r = queue_row(&app, 159).await;
    assert!(r["notify_note"].as_str().unwrap().starts_with("told amux-social-media"), "{r}");
    social_publish::publish_pass(&ctx, &st).await;
    assert_eq!(sent().len(), 1, "told once");

    // The same through a real failing publish.
    fake.lock().unwrap().upload_refused = true;
    let video = dir.path().join("a.mp4");
    std::fs::write(&video, vec![7u8; 64]).unwrap();
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(json!({"platform": "youtube", "scheduled_at": "now", "file": video.to_str().unwrap(), "caption": "x"}))).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{v}");
    let id = v["queued"][0]["id"].as_i64().unwrap();
    let pass = social_publish::publish_pass(&ctx, &st).await;
    assert_eq!(pass["failed"], 1, "{pass}");
    let got = sent();
    assert_eq!((got.len(), got[1].0.as_str()), (2, "amux-gtm"), "{got:?}");
    assert!(got[1].1.contains(&id.to_string()) && got[1].1.contains("may not upload"), "{}", got[1].1);
    // Rescheduled and failed again: that is a new failure, and it is told.
    let (code, _) = call(&app, "POST", &format!("/api/social/queue/{id}/reschedule"), Some(json!({"scheduled_at": "now"}))).await;
    assert_eq!(code, StatusCode::OK);
    force_due(&st).await;
    social_publish::publish_pass(&ctx, &st).await;
    assert_eq!(sent().len(), 3, "a second failure after a reschedule is told too");

    // A refused delivery says so on the row, and is tried again later.
    sql(&st, "UPDATE social_queue SET session = 'gone', notified_at = NULL, notify_note = NULL WHERE id = 159").await;
    social_publish::publish_pass(&ctx, &st).await;
    let r = queue_row(&app, 159).await;
    assert!(r["notify_note"].as_str().unwrap().starts_with("not delivered to gone"), "{r}");
    social_publish::publish_pass(&ctx, &st).await;
    assert_eq!(sent().len(), 4, "not hammered on every pass");
    sql(&st, "UPDATE social_queue SET notified_at = notified_at - 700 WHERE id = 159").await;
    social_publish::publish_pass(&ctx, &st).await;
    assert_eq!(sent().len(), 5, "tried again after ten minutes");

    // A server stopped between claiming the row and telling the worker.
    sql(&st, "UPDATE social_queue SET session = 'amux-gtm', notified_at = strftime('%s','now') - 700, notify_note = NULL WHERE id = 159").await;
    social_publish::publish_pass(&ctx, &st).await;
    social_publish::publish_pass(&ctx, &st).await;
    assert_eq!(sent().len(), 6, "an interrupted notice is sent once more, not dropped");
}

#[tokio::test]
async fn the_owner_reassigns_a_post_and_the_new_worker_answers_for_it() {
    use amux_server::api::social_publish;
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir);
    let ctx = SocialCtx::fake("http://127.0.0.1:9", "t", &[]);
    let app = Router::new().nest("/api/social", social::routes_with(ctx.clone())).with_state(st.clone());
    sql(&st, "INSERT INTO social_queue (id, group_id, platform, account, draft, scheduled_at, next_attempt_at, session, created_at, updated_at, status, error, notified_at)
        VALUES (7, 'g', 'x', 'amux', '{}', 1, 1, 'amux-gtm', 1, strftime('%s','now'), 'failed', 'boom', 5)").await;
    let path = "/api/social/queue/7/assign";
    let (code, v) = call(&app, "POST", path, Some(json!({"session": "amux-social-media"}))).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "a worker does not reassign posts: {v}");
    let (code, v) = call_owner(&app, "POST", path, Some(json!({"session": "ghost"}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    let (code, v) = call_owner(&app, "POST", "/api/social/queue/99/assign", Some(json!({"session": "amux-social-media"}))).await;
    assert_eq!(code, StatusCode::NOT_FOUND, "{v}");
    let (code, v) = call_owner(&app, "POST", path, Some(json!({"session": "amux-social-media", "reason": "owns the page"}))).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!((v["from"].clone(), v["row"]["session"].clone()), (json!("amux-gtm"), json!("amux-social-media")), "{v}");
    assert!(v["row"]["reassigned_by"].as_str().is_some_and(|b| !b.is_empty()), "who did it is kept: {v}");
    let n: i64 = st.store.read().unwrap()
        .query_row("SELECT COUNT(*) FROM social_queue_assignments WHERE queue_id = 7 AND from_session = 'amux-gtm' AND to_session = 'amux-social-media' AND reason = 'owns the page'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1);
    // The owner names one on a new post too; a worker's post is its own.
    let post = json!({"platform": "linkedin", "account": "amux", "caption": "hi", "privacy": "draft", "scheduled_at": chrono::Utc::now().timestamp() + 3600, "responsible": "amux-social-media"});
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(post.clone())).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{v}");
    let (code, v) = call_owner(&app, "POST", "/api/social/posts", Some(post.clone())).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{v}");
    let r = queue_row(&app, v["queued"][0]["id"].as_i64().unwrap()).await;
    assert_eq!(r["session"], "amux-social-media", "{r}");
    let mut ghost = post;
    ghost["responsible"] = json!("ghost");
    let (code, v) = call_owner(&app, "POST", "/api/social/posts", Some(ghost)).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    let (_, q) = call(&app, "GET", "/api/social/queue?status=all&session=amux-social-media", None).await;
    assert_eq!(q["queue"].as_array().unwrap().len(), 2, "{q}");
    let (_, q) = call(&app, "GET", "/api/social/queue?status=all&session=amux-gtm", None).await;
    assert_eq!(q["queue"].as_array().unwrap().len(), 0, "{q}");
    social_publish::publish_pass(&ctx, &st).await;
    let sent = ctx.notified.lock().unwrap().clone();
    assert_eq!((sent.len(), sent[0].0.as_str()), (1, "amux-social-media"), "the new worker hears about the failure: {sent:?}");
}

#[tokio::test]
async fn an_added_account_posts_and_an_unknown_or_signed_out_one_is_refused_when_queued() {
    let (origin, fake) = fake_youtube().await;
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir);
    let ctx = SocialCtx::fake(&origin, "t", &[
        ("AMUX_SOCIAL_YOUTUBE_ACCOUNT", "hello@amux.io"), ("AMUX_THREADS_PROFILE_AMUXHQ", "amux-th"),
        ("AMUX_SOCIAL_LINKEDIN_PAGE_MIXPEEK", "88001262|Mixpeek"), ("INSTAGRAM_ACCESS_TOKEN_MIXPEEK", "SECRET-VALUE"), ("AMUX_SOCIAL_PUBLIC", "1"),
    ]);
    let app = Router::new().nest("/api/social", social::routes_with(ctx.clone())).with_state(st.clone());

    // Everything server.env names is listed, unchecked and saying so.
    let (code, list) = call(&app, "GET", "/api/social/accounts", None).await;
    assert_eq!(code, StatusCode::OK, "{list}");
    assert_eq!(account(&list, "threads", "amuxhq")["profile"], "amux-th");
    assert_eq!(account(&list, "linkedin", "mixpeek")["page"], "88001262|Mixpeek");
    account(&list, "instagram", "mixpeek");
    let yt = account(&list, "youtube", "hello@amux.io");
    assert_eq!((yt["signin"]["state"].clone(), yt["signin"]["measured"].clone()), (json!("unchecked"), json!(false)), "{yt}");
    assert!(!list.to_string().contains("SECRET-VALUE"), "a token never leaves the server");

    // An account amux does not know is refused when queued, naming the fix.
    let later = chrono::Utc::now().timestamp() + 3600;
    let post = |platform: &str, account: &str| json!({"platform": platform, "account": account, "caption": "hi", "privacy": "draft", "scheduled_at": later});
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(post("threads", "acme"))).await;
    assert!(code.is_client_error() && v["error"].as_str().unwrap().contains("Social tab"), "{code} {v}");
    let video = dir.path().join("a.mp4");
    std::fs::write(&video, vec![7u8; 64]).unwrap();
    let yt_post = |account: &str| json!({"platform": "youtube", "account": account, "file": video.to_str().unwrap(), "caption": "hi", "privacy": "private", "scheduled_at": later});
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(yt_post("nobody@example.com"))).await;
    assert_eq!((code, v["refusal"].clone()), (StatusCode::BAD_REQUEST, json!("unknown_account")), "{v}");

    // Adding one is the owner's; then it posts with no server.env edit.
    let acme = json!({"platform": "threads", "account": "Acme", "handle": "@AcmeHQ", "profile": "acme-th"});
    let (code, v) = call(&app, "POST", "/api/social/accounts", Some(acme.clone())).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{v}");
    let (code, v) = call_owner(&app, "POST", "/api/social/accounts", Some(json!({"platform": "threads", "account": "acme", "handle": "acmehq"}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "a Threads account needs a profile: {v}");
    let (code, v) = call_owner(&app, "POST", "/api/social/accounts", Some(acme)).await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    let (_, list) = call(&app, "GET", "/api/social/accounts", None).await;
    let a = account(&list, "threads", "acme");
    assert_eq!((a["handle"].clone(), a["added"].clone()), (json!("acmehq"), json!(true)), "{a}");
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(post("threads", "acme"))).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{v}");
    for (body, name) in [
        (json!({"platform": "x", "account": "acme", "handle": "acmehq", "profile": "acme-x"}), "x"),
        (json!({"platform": "linkedin", "account": "acme", "page": "555|Acme"}), "linkedin"),
    ] {
        let (code, v) = call(&app, "POST", "/api/social/posts", Some(post(name, "acme"))).await;
        assert!(code.is_client_error(), "{name} before it is added: {v}");
        let (code, v) = call_owner(&app, "POST", "/api/social/accounts", Some(body)).await;
        assert_eq!(code, StatusCode::CREATED, "{v}");
        let (code, v) = call(&app, "POST", "/api/social/posts", Some(post(name, "acme"))).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{name} after it is added: {v}");
    }

    // Checked: signed in, then its token refused, then a post is refused.
    let check = |platform: &str, account: &str| json!({"platform": platform, "account": account});
    let (_, v) = call(&app, "POST", "/api/social/accounts/check", Some(check("youtube", "hello@amux.io"))).await;
    assert_eq!((v["signin"]["state"].clone(), v["signin"]["seen"].clone()), (json!("signed_in"), json!("@amuxhq")), "{v}");
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(yt_post("hello@amux.io"))).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{v}");
    fake.lock().unwrap().token_refused = true;
    let (_, v) = call(&app, "POST", "/api/social/accounts/check", Some(check("youtube", "hello@amux.io"))).await;
    assert_eq!(v["signin"]["state"], "signed_out", "{v}");
    let (code, v) = call(&app, "POST", "/api/social/posts", Some(yt_post("hello@amux.io"))).await;
    assert_eq!((code, v["refusal"].clone()), (StatusCode::CONFLICT, json!("signed_out")), "{v}");
    assert!(v["error"].as_str().unwrap().contains("press Check"), "{v}");
    // Signed in as someone else is not signed in as this account.
    let (_, v) = call(&app, "POST", "/api/social/accounts/check", Some(check("instagram", "mixpeek"))).await;
    assert_eq!((v["signin"]["state"].clone(), v["signin"]["seen"].clone()), (json!("signed_in"), json!("someone_else")), "no handle is set, so none is compared: {v}");
    let (code, v) = call_owner(&app, "POST", "/api/social/accounts", Some(json!({"platform": "instagram", "account": "mixpeek", "handle": "mixpeek_ai", "connector": "instagram"}))).await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    let (_, list) = call(&app, "GET", "/api/social/accounts", None).await;
    assert_eq!(account(&list, "instagram", "mixpeek")["signin"]["state"], "unchecked", "a changed account's old check is dropped");
    let (_, v) = call(&app, "POST", "/api/social/accounts/check", Some(check("instagram", "mixpeek"))).await;
    assert_eq!((v["signin"]["state"].clone(), v["signin"]["seen"].clone()), (json!("signed_out"), json!("someone_else")), "{v}");
    // A post that goes out proves the login, so an old sign-out is cleared.
    fake.lock().unwrap().token_refused = false;
    force_due(&st).await;
    sql(&st, "UPDATE social_queue SET scheduled_at = 1 WHERE platform = 'youtube'").await;
    sql(&st, "UPDATE social_queue SET status = 'cancelled' WHERE platform != 'youtube'").await;
    let pass = amux_server::api::social_publish::publish_pass(&ctx, &st).await;
    assert_eq!(pass["posted"], 1, "{pass}");
    let (_, list) = call(&app, "GET", "/api/social/accounts", None).await;
    assert_eq!(account(&list, "youtube", "hello@amux.io")["signin"]["state"], "signed_in", "{list}");

    let (code, v) = call_owner(&app, "DELETE", "/api/social/accounts/threads/acme", None).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    let (code, _) = call_owner(&app, "DELETE", "/api/social/accounts/threads/amuxhq", None).await;
    assert_eq!(code, StatusCode::NOT_FOUND, "a server.env account is changed in server.env");
}
