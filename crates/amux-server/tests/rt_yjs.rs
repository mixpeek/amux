//! Yjs over realtime rooms over a REAL socket (api/rt_y.rs, docs/design/realtime-rooms.md "Yjs").
//! Its own test binary: it points AMUX_HOME at a temp dir, where `doc:` rooms are saved.
//!
//! The unit tests in api/rt.rs drive the hub directly. This file drives the
//! shipped router through `GET /api/rt` with a WebSocket client, so the
//! upgrade, the per-client writer task and TCP backpressure are all real: a
//! receiver that stops reading fills its socket, its writer blocks, and the
//! queue behind it must coalesce rather than grow or lose the newest state.

use amux_server::api::{router, AppState};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

async fn serve() -> (String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = amux_server::db::Store::open(&dir.path().join("rt.db")).unwrap();
    let app = router(AppState {
        store: std::sync::Arc::new(store),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("ws://{addr}/api/rt"), dir)
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn next_json(ws: &mut Ws) -> Value {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(20), ws.next())
            .await
            .expect("a message within 20s")
            .expect("stream open")
            .expect("frame ok");
        if let Message::Text(t) = m {
            return serde_json::from_str(t.as_str()).unwrap();
        }
    }
}

async fn until(ws: &mut Ws, ty: &str) -> Value {
    loop {
        let v = next_json(ws).await;
        if v["type"] == ty {
            return v;
        }
    }
}

/// The answer to the edit sent with this `id`. The next ack may answer an earlier
/// edit: when two clients edit at once, ours can still be on its way after the
/// other's edit has arrived. Taking that one for ours read the room before our
/// last edit was in it (red on main 2026-12-24, rust.yml run 51656006671).
async fn acked(ws: &mut Ws, id: &str) {
    while until(ws, "ack").await["id"] != id {}
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::Text(v.to_string())).await.unwrap();
}

// ── Yjs over rooms (api/rt_y.rs): the server holds and merges the doc ──

fn ydoc() -> yrs::Doc {
    yrs::Doc::with_options(yrs::Options { offset_kind: yrs::OffsetKind::Utf16, ..Default::default() })
}
fn yedit(d: &yrs::Doc, at: u32, s: &str) -> String {
    use base64::Engine as _;
    use yrs::{ReadTxn, Text, Transact};
    let t = d.get_or_insert_text("content");
    let before = d.transact().state_vector();
    {
        let mut txn = d.transact_mut();
        t.insert(&mut txn, at, s);
    }
    base64::engine::general_purpose::STANDARD.encode(d.transact().encode_state_as_update_v1(&before))
}
fn yapply(d: &yrs::Doc, b64: &str) {
    use base64::Engine as _;
    use yrs::updates::decoder::Decode;
    use yrs::Transact;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
    d.transact_mut().apply_update(yrs::Update::decode_v1(&bytes).unwrap()).unwrap();
}
fn ytext(d: &yrs::Doc) -> String {
    use yrs::{GetString, Transact};
    d.get_or_insert_text("content").get_string(&d.transact())
}

/// Owner, 2026-12-14: two clients edit one doc at the same moment and both
/// converge on the server's merged copy; a client that drops, edits offline
/// and reconnects gets what it missed and gives what it made, and nothing is
/// lost or doubled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn yjs_concurrent_edits_and_a_reconnect_converge_over_a_real_socket() {
    use base64::Engine as _;
    use yrs::updates::decoder::Decode;
    use yrs::updates::encoder::Encode;
    use yrs::{ReadTxn, Transact};
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("AMUX_HOME", home.path());
    let (url, _dir) = serve().await;
    let room = format!("doc:test:notes-{}", std::process::id());
    let (mut a, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let (mut b, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    until(&mut a, "hello").await;
    until(&mut b, "hello").await;
    let (da, db) = (ydoc(), ydoc());
    send(&mut a, json!({"t": "join", "room": room})).await;
    let st = until(&mut a, "y_state").await;
    assert!(st["sv"].is_string(), "a doc room sends its state on join: {st}");
    send(&mut a, json!({"t": "y", "room": room, "id": "first", "u": yedit(&da, 0, "hello world")})).await;
    acked(&mut a, "first").await;
    send(&mut b, json!({"t": "join", "room": room})).await;
    let st = until(&mut b, "y_state").await;
    yapply(&db, st["u"].as_str().unwrap());
    assert_eq!(ytext(&db), "hello world", "a late joiner syncs from the server");

    // Both edit at once, neither having seen the other.
    send(&mut a, json!({"t": "y", "room": room, "u": yedit(&da, 5, ", dear")})).await;
    send(&mut b, json!({"t": "y", "room": room, "u": yedit(&db, 11, "!")})).await;
    let from_b = until(&mut a, "y").await;
    yapply(&da, from_b["u"].as_str().unwrap());
    let from_a = until(&mut b, "y").await;
    yapply(&db, from_a["u"].as_str().unwrap());
    assert_eq!(ytext(&da), "hello, dear world!");
    assert_eq!(ytext(&da), ytext(&db), "both clients converge");
    assert!(from_a["from"]["actor"].as_str().is_some(), "the server stamps who sent it");

    // b drops. a keeps editing; b edits its own copy offline.
    drop(b);
    send(&mut a, json!({"t": "y", "room": room, "id": "after-b-left", "u": yedit(&da, 0, "> ")})).await;
    acked(&mut a, "after-b-left").await;
    let offline = yedit(&db, ytext(&db).encode_utf16().count() as u32, " (offline)");
    let _ = offline; // never sent: b was disconnected

    // b reconnects: the server's state brings a's edit; b sends what the server lacks.
    let (mut b2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    until(&mut b2, "hello").await;
    send(&mut b2, json!({"t": "join", "room": room})).await;
    let st = until(&mut b2, "y_state").await;
    yapply(&db, st["u"].as_str().unwrap());
    let server_sv = yrs::StateVector::decode_v1(&base64::engine::general_purpose::STANDARD.decode(st["sv"].as_str().unwrap()).unwrap()).unwrap();
    let missing = base64::engine::general_purpose::STANDARD.encode(db.transact().encode_state_as_update_v1(&server_sv));
    send(&mut b2, json!({"t": "y", "room": room, "u": missing})).await;
    let to_a = until(&mut a, "y").await;
    yapply(&da, to_a["u"].as_str().unwrap());
    assert_eq!(ytext(&da), "> hello, dear world! (offline)", "the offline edit reached a, after a's own");
    assert_eq!(ytext(&da), ytext(&db));

    // The server's copy is the same doc, and asking again changes nothing.
    send(&mut a, json!({"t": "y_sync", "room": room, "sv": base64::engine::general_purpose::STANDARD.encode(da.transact().state_vector().encode_v1())})).await;
    let diff = until(&mut a, "y_state").await;
    let before = ytext(&da);
    yapply(&da, diff["u"].as_str().unwrap());
    assert_eq!(ytext(&da), before, "nothing was missing and nothing doubled");

    // A malformed update is refused and changes nothing.
    send(&mut a, json!({"t": "y", "room": room, "u": "!!!not-base64"})).await;
    let e = until(&mut a, "error").await;
    assert_eq!(e["code"], "bad_update");

    // Everyone leaves: the doc is saved, and a new join loads it from disk.
    send(&mut a, json!({"t": "leave", "room": room})).await;
    until(&mut a, "left").await;
    drop(b2);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let saved = home.path().join("rt").join("docs");
    assert!(std::fs::read_dir(&saved).map(|d| d.count()).unwrap_or(0) > 0, "the doc was saved to {}", saved.display());
    let (mut c, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    until(&mut c, "hello").await;
    send(&mut c, json!({"t": "join", "room": room})).await;
    let st = until(&mut c, "y_state").await;
    let dc = ydoc();
    yapply(&dc, st["u"].as_str().unwrap());
    assert_eq!(ytext(&dc), "> hello, dear world! (offline)", "reloaded from the saved doc");
}

// ── worker:<name> rooms (owner, 2026-12-14: the typing indicator on the one
// multiplayer layer): who has a worker open, and the typing list the server
// mirrors from POST /api/sessions/<name>/typing into the room as presence.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_room_lists_who_is_there_and_carries_typing_presence() {
    let (url, _dir) = serve().await;
    let http = url.replace("ws://", "http://").replace("/api/rt", "");
    let (mut a, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let (mut b, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    until(&mut a, "hello").await;
    until(&mut b, "hello").await;
    send(&mut a, json!({"t": "join", "room": "worker:lane-x"})).await;
    until(&mut a, "joined").await;
    send(&mut b, json!({"t": "join", "room": "worker:lane-x"})).await;
    until(&mut b, "joined").await;
    let members = loop {
        let m = until(&mut a, "members").await;
        if m["members"].as_array().map(|v| v.len()) == Some(2) { break m; }
    };
    assert_eq!(members["room"], "worker:lane-x");

    // Someone types to the worker: both viewers get the list as presence.
    let r = reqwest::Client::new()
        .post(format!("{http}/api/sessions/lane-x/typing"))
        .header("x-amux-session", "peer-lane")
        .json(&json!({"active": true}))
        .send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    for ws in [&mut a, &mut b] {
        let p = until(ws, "presence").await;
        assert_eq!(p["room"], "worker:lane-x");
        assert_eq!(p["from"]["actor"], "server");
        assert_eq!(p["data"]["typing"][0]["actor"], "peer-lane", "{p}");
    }
    // A room name that is not a worker name is refused.
    send(&mut a, json!({"t": "join", "room": "worker:bad name"})).await;
    let e = until(&mut a, "error").await;
    assert!(e.to_string().contains("worker rooms"), "{e}");
}
