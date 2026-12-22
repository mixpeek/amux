//! A call that belongs to a worker, followed while it is under way
//! (api/calls_live.rs, docs/design/phone-calls.md).
//!
//! The stand-in bridge has live state and never pushes anything, which is how
//! amux's own bridge behaves: everything amux knows here it learned by asking.
//! Its state is set by the test, step by step.
//!
//! One test function: AMUX_HOME is process-wide.

use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Default)]
struct Bridge {
    placed: Arc<Mutex<Vec<Value>>>,
    controls: Arc<Mutex<Vec<Value>>>,
    snap: Arc<Mutex<Value>>,
}

impl Bridge {
    fn set(&self, v: Value) {
        let mut s = self.snap.lock().unwrap();
        let rev = s["rev"].as_i64().unwrap_or(0) + 1;
        *s = v;
        s["rev"] = json!(rev);
    }
}

async fn place(State(b): State<Bridge>, Json(body): Json<Value>) -> Json<Value> {
    b.placed.lock().unwrap().push(body);
    b.set(json!({"phase": "dialing", "transcript": [], "question": null, "result": null}));
    Json(json!({"provider_sid": "CA-live"}))
}

async fn read(State(b): State<Bridge>, Path(_id): Path<String>) -> Json<Value> {
    tokio::time::sleep(Duration::from_millis(40)).await;
    Json(b.snap.lock().unwrap().clone())
}

async fn control(State(b): State<Bridge>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    b.controls.lock().unwrap().push(body.clone());
    if body["qid"] == "stale" {
        return (StatusCode::CONFLICT, Json(json!({"error": "the call is not waiting on that question any more"})));
    }
    (StatusCode::OK, Json(json!({"ok": true})))
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap();
    });
    format!("http://{addr}")
}

struct Amux {
    url: String,
    http: reqwest::Client,
}

impl Amux {
    async fn post(&self, path: &str, worker: Option<&str>, body: Value) -> (u16, Value) {
        let mut r = self.http.post(format!("{}{path}", self.url)).json(&body);
        if let Some(w) = worker {
            // A worker proves its lane with its own token; its name alone is nobody.
            let home = std::path::PathBuf::from(std::env::var("AMUX_HOME").unwrap());
            let tok = amux_server::api::worker_identity::mint(&home, w).expect("token minted");
            r = r.header("X-Amux-Session", w).header("x-amux-worker-token", tok.as_str());
        }
        let r = r.send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }

    async fn until(&self, id: &str, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
        let mut c = Value::Null;
        for _ in 0..100 {
            c = self.http.get(format!("{}/api/calls/{id}", self.url)).send().await.unwrap().json().await.unwrap();
            if ok(&c) {
                return c;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{what}: {c}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workers_call_is_followed_questioned_and_controlled() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::write(home.join("sessions/dinner.env"), "CC_DIR=/tmp\n").unwrap();
    std::fs::write(home.join("sessions/other.env"), "CC_DIR=/tmp\n").unwrap();
    std::env::set_var("AMUX_HOME", &home);
    let b = Bridge::default();
    let bridge = serve(
        Router::new()
            .route("/calls", post(place))
            .route("/calls/{id}", get(read))
            .route("/calls/{id}/control", post(control))
            .with_state(b.clone()),
    )
    .await;
    std::fs::write(
        home.join("server.env"),
        format!("AMUX_CALL_BRIDGE_URL={bridge}\nAMUX_CALL_TRANSFER_TO=+12125550111\nAMUX_CALL_ALLOWLIST=\n"),
    )
    .unwrap();
    let store = Arc::new(Store::open(&dir.path().join("calls.db")).unwrap());
    let state = AppState {
        store,
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    let amux = Amux { url: serve(router(state)).await, http: reqwest::Client::new() };

    // Every call belongs to a worker, and to one that exists.
    let ask = |worker: &str| json!({"to": "+1 212 555 0100", "goal": "Book a table", "context": "Two people, Friday", "worker": worker});
    let (code, r) = amux.post("/api/calls", None, ask("")).await;
    assert_eq!(code, 400, "{r}");
    assert!(r["error"].as_str().unwrap().contains("which worker"), "{r}");
    assert_eq!(amux.post("/api/calls", None, ask("nobody")).await.0, 404);
    let (code, r) = amux.post("/api/calls", None, json!({"to": "+1 900 555 0100", "goal": "x", "worker": "dinner"})).await;
    assert_eq!(code, 400, "a premium-rate number is refused: {r}");

    // The owner's own call is not held, and the bridge is told whose it is.
    let (code, r) = amux.post("/api/calls", None, ask("dinner")).await;
    assert_eq!(code, 201, "{r}");
    assert_eq!(r["call"]["worker"], "dinner");
    let id = r["id"].as_str().unwrap().to_string();
    let sent = b.placed.lock().unwrap()[0].clone();
    assert_eq!(sent["worker"], "dinner");
    assert_eq!(sent["transfer_to"], "+12125550111");

    // A worker cannot dress its call up as another worker's.
    let (code, r) = amux.post("/api/calls", Some("other"), ask("dinner")).await;
    assert_eq!((code, r["call"]["worker"].as_str()), (202, Some("other")), "{r}");

    // The call is answered and asks for a decision.
    let talk = json!([
        {"who": "agent", "text": "Hi, I'm an AI assistant.", "t": 0.5},
        {"who": "action", "action": "pressed", "text": "1", "t": 2.0},
        {"who": "action", "action": "asked", "text": "Is 8:30 ok?", "qid": "q1", "to": "owner", "t": 9.0}
    ]);
    let q = json!({"id": "q1", "text": "Is 8:30 ok?", "to": "owner"});
    b.set(json!({"phase": "in_progress", "transcript": talk, "question": q, "result": null}));
    let c = amux.until(&id, "the live transcript arrives", |c| c["question"].is_object()).await;
    assert_eq!((c["status"].as_str(), c["question"]["text"].as_str()), (Some("in_progress"), Some("Is 8:30 ok?")), "{c}");
    assert!(c["started_at"].as_f64().is_some());
    let list: Value = amux.http.get(format!("{}/api/calls?worker=dinner", amux.url)).send().await.unwrap().json().await.unwrap();
    assert_eq!(list["calls"][0]["question"]["id"], "q1", "the list shows it too: {list}");

    // Who may do what: the owner decides, the worker may help its own call.
    let path = format!("/api/calls/{id}/control");
    let answer = json!({"action": "answer", "qid": "q1", "text": "Yes"});
    assert_eq!(amux.post(&path, Some("dinner"), answer.clone()).await.0, 403, "a worker cannot decide for the owner");
    assert_eq!(amux.post(&path, Some("other"), json!({"action": "hangup"})).await.0, 403, "nor touch another worker's call");
    assert_eq!(amux.post(&path, None, json!({"action": "explode"})).await.0, 400);
    let named = amux.http.post(format!("{}{path}", amux.url)).header("X-Amux-Session", "dinner")
        .json(&json!({"action": "hangup"})).send().await.unwrap();
    assert_eq!(named.status().as_u16(), 403, "a name with no token steers nothing");
    assert!(b.controls.lock().unwrap().is_empty(), "nothing refused reaches the bridge");
    assert_eq!(amux.post(&path, Some("dinner"), json!({"action": "context", "text": "One is vegetarian"})).await.0, 200);
    let (code, r) = amux.post(&path, None, json!({"action": "answer", "qid": "stale", "text": "Yes"})).await;
    assert_eq!((code, r["ok"].as_bool()), (409, Some(false)), "the bridge's refusal comes through: {r}");
    assert_eq!(amux.post(&path, None, answer).await.0, 200);
    assert_eq!(b.controls.lock().unwrap().last().unwrap()["text"], "Yes");

    // A lookup goes to the worker. This home has no model to run one, so the
    // call is told so instead of being left waiting.
    let mut talk2 = talk.clone();
    talk2.as_array_mut().unwrap().extend([
        json!({"who": "action", "action": "replied", "text": "Yes", "qid": "q1", "result": "answered", "t": 12.0}),
        json!({"who": "action", "action": "asked", "text": "Which name?", "qid": "q2", "to": "worker", "t": 14.0}),
    ]);
    b.set(json!({"phase": "in_progress", "transcript": talk2,
        "question": {"id": "q2", "text": "Which name?", "to": "worker"}, "result": null}));
    for i in 0.. {
        let last = b.controls.lock().unwrap().last().unwrap().clone();
        if last["qid"] == "q2" {
            assert!(last["text"].as_str().unwrap().contains("could not be found"), "{last}");
            break;
        }
        assert!(i < 200, "the lookup was never answered: {last}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // It ends, and amux hears of it by asking.
    b.set(json!({"phase": "ended", "transcript": talk2, "question": null, "result":
        {"status": "completed", "outcome": "Booked 8:30", "summary": "", "duration_s": 42, "transcript": talk2}}));
    let c = amux.until(&id, "the result is read", |c| c["status"] == "completed").await;
    assert_eq!((c["outcome"].as_str(), c["duration_s"].as_i64()), (Some("Booked 8:30"), Some(42)));
    assert!(c["question"].is_null(), "an ended call asks nothing");
    let md = std::fs::read_to_string(home.join(format!("calls/{id}.md"))).unwrap();
    assert!(md.contains("**pressed** [2s]: 1") && md.contains("**asked** [9s]: Is 8:30 ok?"), "{md}");
    assert_eq!(amux.post(&path, None, json!({"action": "hangup"})).await.0, 409);
}
