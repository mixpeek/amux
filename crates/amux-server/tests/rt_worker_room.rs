//! A worker's room over real sockets: the shared draft and the pushed screen
//! (docs/design/realtime-rooms.md). The terminal is a real rmux one.

use amux_server::api::{router, AppState};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
use yrs::updates::decoder::Decode;
use yrs::{Doc, GetString, ReadTxn, Text, Transact, Update};

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// One home for the whole file: the environment is the process's.
fn home() -> &'static std::path::Path {
    static H: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    H.get_or_init(|| {
        let d = tempfile::Builder::new().prefix("rtw").tempdir_in("/tmp").unwrap();
        let bin = d.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_amux-server"), bin.join("tmux")).unwrap();
        std::env::set_var("AMUX_HOME", d.path());
        std::env::set_var("RMUX_DIR", d.path().join("t"));
        std::env::set_var("RMUX_PROGRAM", bin.join("tmux"));
        std::env::set_var("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
        d
    })
    .path()
}

fn worker(name: &str) {
    std::fs::create_dir_all(home().join("sessions")).unwrap();
    std::fs::write(home().join(format!("sessions/{name}.env")), "CC_DIR=/tmp\n").unwrap();
}

async fn serve(token: Option<&str>) -> String {
    let store = amux_server::db::Store::open(&home().join(format!("{}.db", ulid::Ulid::new()))).unwrap();
    let app = router(AppState {
        store: std::sync::Arc::new(store),
        started: Instant::now(),
        build_hash: "test".into(),
        auth_token: token.map(str::to_string),
        reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("ws://{addr}/api/rt")
}

async fn open(url: &str, worker: Option<&str>) -> Ws {
    let mut r = url.into_client_request().unwrap();
    if let Some(w) = worker {
        r.headers_mut().insert("x-amux-session", w.parse().unwrap());
    }
    tokio_tungstenite::connect_async(r).await.unwrap().0
}

async fn say(ws: &mut Ws, v: Value) {
    ws.send(Message::Text(v.to_string())).await.unwrap();
}

async fn until(ws: &mut Ws, ty: &str) -> Value {
    let find = async {
        loop {
            if let Message::Text(t) = ws.next().await.expect("open").expect("frame") {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                if v["type"] == ty {
                    return v;
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), find).await.unwrap_or_else(|_| panic!("no {ty} in 20s"))
}

/// Every message type that arrives in `ms`.
async fn heard(ws: &mut Ws, ms: u64) -> Vec<String> {
    let mut out = vec![];
    let end = tokio::time::Instant::now() + Duration::from_millis(ms);
    while let Ok(Some(Ok(m))) = tokio::time::timeout_at(end, ws.next()).await {
        if let Message::Text(t) = m {
            out.push(serde_json::from_str::<Value>(t.as_str()).unwrap()["type"].as_str().unwrap().to_string());
        }
    }
    out
}

fn b64(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(b)
}
fn take(d: &Doc, v: &Value) {
    use base64::Engine as _;
    let b = base64::engine::general_purpose::STANDARD.decode(v["u"].as_str().unwrap()).unwrap();
    d.transact_mut().apply_update(Update::decode_v1(&b).unwrap()).unwrap();
}
fn text(d: &Doc) -> String {
    let t = d.get_or_insert_text("draft");
    let txn = d.transact();
    t.get_string(&txn)
}
fn type_at(d: &Doc, at: u32, s: &str) -> String {
    let t = d.get_or_insert_text("draft");
    let sv = d.transact().state_vector();
    t.insert(&mut d.transact_mut(), at, s);
    let u = d.transact().encode_state_as_update_v1(&sv);
    b64(&u)
}

async fn join(ws: &mut Ws, room: &str) -> (Value, Option<Doc>) {
    say(ws, json!({"t": "join", "room": room, "v": 2})).await;
    let j = until(ws, "joined").await;
    if j["can_write"] != true {
        return (j, None);
    }
    let d = Doc::new();
    take(&d, &until(ws, "y_state").await);
    (j, Some(d))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_people_write_one_draft_and_a_worker_neither_sees_nor_changes_it() {
    let url = serve(None).await;
    worker("draft-w");
    let room = "worker:draft-w";
    let (mut a, mut b, mut w) = (open(&url, None).await, open(&url, None).await, open(&url, Some("some-worker")).await);
    let (da, db) = (join(&mut a, room).await.1.unwrap(), join(&mut b, room).await.1.unwrap());
    let (j, none) = join(&mut w, room).await;
    assert!(none.is_none() && j["can_write"] == false, "{j}");

    // Both type at once, before hearing of each other.
    let (ua, ub) = (type_at(&da, 0, "fix the login"), type_at(&db, 0, "please "));
    say(&mut a, json!({"t": "y", "v": 2, "room": room, "u": ua, "id": 1})).await;
    say(&mut b, json!({"t": "y", "v": 2, "room": room, "u": ub, "id": 1})).await;
    let (to_a, to_b) = (until(&mut a, "y").await, until(&mut b, "y").await);
    take(&da, &to_a);
    take(&db, &to_b);
    assert_eq!(text(&da), text(&db));
    assert!(text(&da).contains("fix the login") && text(&da).contains("please "), "{}", text(&da));

    // The worker heard that people are here, and none of the words.
    say(&mut w, json!({"t": "y_sync", "room": room})).await;
    say(&mut w, json!({"t": "y", "v": 2, "room": room, "u": type_at(&Doc::new(), 0, "and delete it")})).await;
    let got = heard(&mut w, 700).await;
    assert!(!got.iter().any(|t| t == "y" || t == "y_state"), "{got:?}");
    assert_eq!(got.iter().filter(|t| *t == "error").count(), 2, "{got:?}");

    // Everyone leaves; the words are kept, for this account only, and come back.
    let whole = text(&da);
    for ws in [&mut a, &mut b, &mut w] {
        say(ws, json!({"t": "leave", "room": room})).await;
        until(ws, "left").await;
    }
    let file = home().join("rt/drafts/draft-w.txt");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), whole);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(file.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
    let dc = join(&mut a, room).await.1.unwrap();
    assert_eq!(text(&dc), whole);

    // Sent: the box empties everywhere and no file is left.
    let sv = dc.transact().state_vector();
    let t = dc.get_or_insert_text("draft");
    let n = whole.len() as u32;
    t.remove_range(&mut dc.transact_mut(), 0, n);
    let u = b64(&dc.transact().encode_state_as_update_v1(&sv));
    say(&mut a, json!({"t": "y", "v": 2, "room": room, "u": u, "id": 2})).await;
    until(&mut a, "ack").await;
    say(&mut a, json!({"t": "leave", "room": room})).await;
    until(&mut a, "left").await;
    assert!(!file.exists(), "a sent draft leaves nothing behind");
}

fn tmux(args: &[&str]) -> String {
    let o = std::process::Command::new(home().join("bin/tmux")).args(args).output().unwrap();
    assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_screen_reaches_every_viewer_as_it_changes_and_a_quiet_one_costs_nothing() {
    let url = serve(None).await;
    worker("seen");
    tmux(&["new-session", "-d", "-s", "amux-seen", "-x", "100", "-y", "20", "cat"]);
    let room = "worker:seen";
    let mut viewers = vec![];
    for _ in 0..20 {
        let mut ws = open(&url, None).await;
        join(&mut ws, room).await;
        say(&mut ws, json!({"t": "screen", "room": room, "on": true})).await;
        let first = until(&mut ws, "screen").await;
        assert_eq!(first["live"], true, "{first}");
        assert_eq!(first["frame"]["name"], "seen");
        viewers.push(ws);
    }
    // The pushed screen is the polled one, byte for byte and by its tag.
    let http = url.replace("ws://", "http://").replace("/api/rt", "/api/sessions/seen/peek?lines=300&live=1&notrim=1");
    let mut ms = vec![];
    for i in 0..20 {
        let word = format!("word-{i}-end");
        let t = Instant::now();
        tmux(&["send-keys", "-t", "amux-seen", "-l", &word]);
        let sent = t.elapsed();
        for (n, ws) in viewers.iter_mut().enumerate() {
            let s = loop {
                let s = until(ws, "screen").await;
                if s["frame"]["live"].as_str().unwrap().contains(&word) { break s }
            };
            if n == 0 { ms.push((t.elapsed() - sent).as_secs_f64() * 1000.0); }
            if i == 19 && n == 0 {
                let r = reqwest::get(&http).await.unwrap();
                assert_eq!(r.status(), 200);
                assert_eq!(r.headers()["etag"], s["etag"].as_str().unwrap());
                assert_eq!(r.json::<Value>().await.unwrap(), s["frame"]);
            }
        }
        tmux(&["send-keys", "-t", "amux-seen", "Enter"]);
    }
    ms.sort_by(f64::total_cmp);
    println!("typed to shown, 20 viewers: p50 {:.1} ms, max {:.1} ms", ms[10], ms[19]);

    heard(&mut viewers[0], 600).await;
    assert_eq!(heard(&mut viewers[0], 1500).await, Vec::<String>::new(), "nothing changed, nothing is sent");

    // The terminal ends: viewers are told to ask for themselves, and a new one is found.
    tmux(&["kill-session", "-t", "amux-seen"]);
    assert_eq!(until(&mut viewers[0], "screen").await["live"], false);
    tmux(&["new-session", "-d", "-s", "amux-seen", "cat"]);
    let again = until(&mut viewers[0], "screen").await;
    assert_eq!(again["live"], true, "{again}");
    // Looking away stops it.
    say(&mut viewers[0], json!({"t": "screen", "room": room, "on": false})).await;
    heard(&mut viewers[0], 300).await;
    tmux(&["send-keys", "-t", "amux-seen", "-l", "unseen"]);
    assert_eq!(heard(&mut viewers[0], 700).await, Vec::<String>::new());
    tmux(&["kill-session", "-t", "amux-seen"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_that_opened_the_socket_with_its_token_may_write_the_draft() {
    let url = serve(Some("tok123")).await;
    let mut a = open(&format!("{url}?_token=tok123"), None).await;
    worker("proof-w");
    assert!(join(&mut a, "worker:proof-w").await.1.is_some(), "the owner's page proves itself in the address");
    // No worker, no kept draft: a page showing a name the server does not know keeps its own.
    say(&mut a, json!({"t": "join", "room": "worker:nobody-w", "v": 2})).await;
    assert_eq!(until(&mut a, "joined").await["can_write"], true);
    assert!(!heard(&mut a, 500).await.iter().any(|t| t == "y_state"));
    // The owner's token beside a worker's name is the worker.
    let mut w = open(&format!("{url}?_token=tok123"), Some("some-worker")).await;
    assert_eq!(join(&mut w, "worker:proof-w").await.0["can_write"], false);
}
