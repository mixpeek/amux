//! `/api/doc` over a real server and real sockets (api/doc_api.rs,
//! docs/design/document-edits.md): a worker edits the file a person has open.
//! Its own test binary: it points AMUX_HOME at a temp dir, where the worker's
//! token, the file versions and the rooms live. Every file is seeded there.

use amux_server::api::{router, AppState};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

const OWNER: &str = "owner-secret";
const LANE: &str = "doc-lane";

struct Env {
    home: PathBuf,
    docs: PathBuf,
    token: String,
}

fn env() -> &'static Env {
    static E: OnceLock<Env> = OnceLock::new();
    E.get_or_init(|| {
        let dir = amux_server::test_tempdirs::keep(tempfile::tempdir().unwrap());
        let root = dir.path().canonicalize().unwrap();
        let (home, docs) = (root.join("home"), root.join("docs"));
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::fs::create_dir_all(home.join("trace")).unwrap();
        std::fs::create_dir_all(&docs).unwrap();
        std::env::set_var("AMUX_HOME", &home);
        std::fs::write(home.join("sessions").join(format!("{LANE}.env")), format!("CC_DIR=\"{}\"\n", docs.display())).unwrap();
        // The server writes this when it delivers a message to the worker.
        std::fs::write(home.join("trace").join(format!("{LANE}.on-behalf-of")), "member:ann@x.com\n").unwrap();
        let token = amux_server::api::worker_identity::mint(&home, LANE).expect("a worker token");
        Env { home, docs, token }
    })
}

struct Srv {
    addr: std::net::SocketAddr,
}

/// One store for the process: the edit record's writer keeps the first one.
fn store() -> Arc<amux_server::db::Store> {
    static S: OnceLock<Arc<amux_server::db::Store>> = OnceLock::new();
    S.get_or_init(|| Arc::new(amux_server::db::Store::open(&env().home.join("t.db")).unwrap())).clone()
}

async fn serve() -> Srv {
    let store = store();
    let app = router(AppState {
        store,
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: Some(OWNER.into()),
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap();
    });
    Srv { addr }
}

#[derive(Clone, Copy)]
enum As {
    Owner,
    Worker,
    /// The worker's name with no token: a claim.
    Claim,
}

impl Srv {
    async fn call(&self, who: As, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let c = reqwest::Client::new();
        let mut r = c.request(method.parse().unwrap(), format!("http://{}{path}", self.addr));
        r = match who {
            As::Owner => r.header("authorization", format!("Bearer {OWNER}")),
            As::Worker => r.header("x-amux-session", LANE).header("x-amux-worker-token", &env().token),
            As::Claim => r.header("x-amux-session", LANE),
        };
        if let Some(b) = body {
            r = r.json(&b);
        }
        let res = r.send().await.unwrap();
        (res.status().as_u16(), res.json().await.unwrap_or(Value::Null))
    }

    async fn read(&self, who: As, p: &std::path::Path) -> Value {
        let (code, v) = self.call(who, "GET", &format!("/api/doc?path={}", p.display()), None).await;
        assert_eq!(code, 200, "{v}");
        v
    }

    async fn page(&self) -> Page {
        let mut req = format!("ws://{}/api/rt", self.addr).into_client_request().unwrap();
        req.headers_mut().insert("authorization", format!("Bearer {OWNER}").parse().unwrap());
        let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        Page { ws, doc: yrs::Doc::with_options(yrs::Options { offset_kind: yrs::OffsetKind::Utf16, ..Default::default() }), room: String::new() }
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// An open page: a socket and the Yjs doc the browser would hold.
struct Page {
    ws: Ws,
    doc: yrs::Doc,
    room: String,
}

impl Page {
    async fn until(&mut self, ty: &str) -> Value {
        loop {
            let m = tokio::time::timeout(Duration::from_secs(20), self.ws.next()).await.expect("a message in 20s").unwrap().unwrap();
            let Message::Text(t) = m else { continue };
            let v: Value = serde_json::from_str(t.as_str()).unwrap();
            if let (Some("y" | "y_state"), Some(u)) = (v["type"].as_str(), v["u"].as_str()) {
                self.apply(u);
            }
            if v["type"] == ty {
                return v;
            }
        }
    }
    fn apply(&self, b64: &str) {
        use base64::Engine as _;
        use yrs::{updates::decoder::Decode, Transact};
        let b = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
        self.doc.transact_mut().apply_update(yrs::Update::decode_v1(&b).unwrap()).unwrap();
    }
    async fn say(&mut self, v: Value) {
        self.ws.send(Message::Text(v.to_string())).await.unwrap();
    }
    async fn open(&mut self, p: &std::path::Path) {
        self.room = format!("file:{}", p.display());
        self.say(json!({"t": "join", "room": self.room, "v": 2})).await;
        self.until("y_state").await;
    }
    fn text(&self) -> String {
        use yrs::{GetString, Transact};
        self.doc.get_or_insert_text("content").get_string(&self.doc.transact())
    }
    /// Replace the first `find` with `put`, as typing does.
    async fn change(&mut self, find: &str, put: &str) {
        use base64::Engine as _;
        use yrs::{ReadTxn, Text, Transact};
        let text = self.text();
        let at = text[..text.find(find).unwrap()].encode_utf16().count() as u32;
        let t = self.doc.get_or_insert_text("content");
        let before = self.doc.transact().state_vector();
        {
            let mut txn = self.doc.transact_mut();
            t.remove_range(&mut txn, at, find.encode_utf16().count() as u32);
            t.insert(&mut txn, at, put);
        }
        let u = base64::engine::general_purpose::STANDARD.encode(self.doc.transact().encode_state_as_update_v1(&before));
        self.say(json!({"t": "y", "v": 2, "room": self.room, "u": u})).await;
        self.until("ack").await;
    }
}

fn seed(name: &str, text: &str) -> PathBuf {
    let p = env().docs.join(name);
    std::fs::write(&p, text).unwrap();
    p
}

/// Wait for the file to hold what `ok` wants; the text it held when it did.
async fn on_disk(p: &std::path::Path, ok: impl Fn(&str) -> bool) -> String {
    let mut t = String::new();
    for _ in 0..200 {
        t = std::fs::read_to_string(p).unwrap_or_default();
        if ok(&t) {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the file never got there: {t:?}");
}

/// The owner has the file open and types; a worker edits it from a version
/// it read before that. Both changes are in the page and the file, and the
/// page hears it was the worker, for the person it is working for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_edits_the_document_a_person_has_open() {
    let s = serve().await;
    let p = seed("open.md", "# Plan\n\nline one\nline two\n");
    let mut page = s.page().await;
    page.open(&p).await;
    let was = s.read(As::Worker, &p).await;
    assert_eq!((was["open"].as_bool(), was["content"].as_str()), (Some(true), Some("# Plan\n\nline one\nline two\n")));
    let seen = page.until("presence").await;
    assert_eq!((seen["from"]["actor"].as_str(), seen["data"]["doing"].as_str()), (Some("worker:doc-lane"), Some("reading")));

    page.change("line one", "line one, by the owner").await;
    let (code, r) = s.call(As::Worker, "POST", "/api/doc/edit", Some(json!({"path": p, "version": was["version"],
        "edits": [{"find": "line two", "replace": "line 2"}]}))).await;
    assert_eq!(code, 200, "{r}");
    assert_eq!((r["merged"].as_bool(), r["open"].as_bool()), (Some(true), Some(true)));
    assert_eq!((r["actor"].as_str(), r["proven_by"].as_str(), r["on_behalf_of"].as_str()),
        (Some("worker:doc-lane"), Some("worker_token"), Some("member:ann@x.com")));
    let want = "# Plan\n\nline one, by the owner\nline 2\n";
    // The file is written before the caller is answered.
    assert_eq!(std::fs::read_to_string(&p).unwrap(), want);
    let y = page.until("y").await;
    assert_eq!(page.text(), want);
    assert_eq!((y["from"]["actor"].as_str(), y["from"]["label"].as_str(), y["from"]["on_behalf_of"].as_str()),
        (Some("worker:doc-lane"), Some("doc-lane"), Some("member:ann@x.com")));
    let there = loop {
        let m = page.until("presence").await;
        if m["data"]["doing"] == "editing" { break m; }
    };
    assert_eq!((there["data"]["at"].as_u64(), there["from"]["is_worker"].as_bool()), (Some(want.len() as u64 - 1), Some(true)), "where it is: {there}");
    assert_eq!(s.read(As::Worker, &p).await["version"], r["version"], "the answer's version is the file's");
}

/// The same call on a file nobody has open, and on one that is not markdown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_file_merges_a_stale_edit_and_refuses_one_whose_text_is_gone() {
    let s = serve().await;
    for name in ["closed.md", "notes.txt"] {
        let p = seed(name, "one\ntwo\nthree\n");
        let was = s.read(As::Worker, &p).await;
        assert_eq!(was["open"], false);
        std::fs::write(&p, "zero\none\nTWO\nthree\n").unwrap();
        let edit = |edits: Value| json!({"path": p, "version": was["version"], "edits": edits});
        let (code, r) = s.call(As::Worker, "POST", "/api/doc/edit", Some(edit(json!([{"start": 8, "end": 13, "text": "3"}])))).await;
        assert_eq!((code, r["merged"].as_bool(), r["open"].as_bool()), (200, Some(true), Some(false)), "{r}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "zero\none\nTWO\n3\n");
        // One edit can apply and one cannot: neither does.
        let (code, r) = s.call(As::Worker, "POST", "/api/doc/edit", Some(edit(json!([
            {"find": "one", "replace": "1"}, {"find": "two", "replace": "2"}])))).await;
        assert_eq!((code, r["code"].as_str(), r["edit"].as_u64()), (409, Some("target_gone"), Some(1)), "{r}");
        assert_eq!(r["content"], "zero\none\nTWO\n3\n", "the current text comes back with the refusal");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "zero\none\nTWO\n3\n");
    }
}

/// A name in a header proves nothing: the edit is anonymous and says who it
/// claimed to be. The file routes' own refusals hold here too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identity_is_proven_and_the_file_rules_hold() {
    let s = serve().await;
    let p = seed("who.md", "a\n");
    let edit = |p: &std::path::Path| json!({"path": p, "edits": [{"find": "a", "replace": "a"}], "actor": "owner"});
    let (code, r) = s.call(As::Claim, "POST", "/api/doc/edit", Some(edit(&p))).await;
    assert_eq!((code, r["actor"].as_str(), r["claimed"].as_str()), (200, Some("anonymous"), Some("worker:doc-lane")), "{r}");
    assert!(r["on_behalf_of"].is_null(), "an unproven name acts for nobody: {r}");
    let (_, r) = s.call(As::Owner, "POST", "/api/doc/edit", Some(edit(&p))).await;
    assert_eq!((r["actor"].as_str(), r["proven_by"].as_str()), (Some("owner"), Some("owner_credential")), "{r}");

    let bad = seed("run.command", "a\n");
    assert_eq!(s.call(As::Owner, "POST", "/api/doc/edit", Some(edit(&bad))).await.0, 403, "a file that runs code");
    assert_eq!(s.read(As::Owner, &bad).await["content"], "a\n", "reading it is allowed, as in the file routes");
    let ssh = PathBuf::from(std::env::var("HOME").unwrap()).join(".ssh/config");
    assert_eq!(s.call(As::Owner, "POST", "/api/doc/edit", Some(edit(&ssh))).await.0, 403);
    assert_eq!(s.call(As::Owner, "POST", "/api/doc/edit", Some(edit(&env().docs.join("none.md")))).await.0, 404);
    let bin = env().docs.join("bin.md");
    std::fs::write(&bin, [b'a', 0xff, 0xfe]).unwrap();
    assert_eq!(s.call(As::Owner, "POST", "/api/doc/edit", Some(edit(&bin))).await.0, 415);
    assert_eq!(std::fs::read(&bin).unwrap(), [b'a', 0xff, 0xfe]);
    assert_eq!(s.call(As::Owner, "POST", "/api/doc/edit", Some(json!({"path": p, "edits": []}))).await.0, 400);
}

/// The person typed, the room saved it and they closed the file. A worker then
/// writes the whole file from what it read before that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_whole_file_write_after_the_page_closed_keeps_the_typing() {
    let s = serve().await;
    let read = "# Plan\n\nline one\nline two\n";
    let p = seed("closed-typing.md", read);
    let mut page = s.page().await;
    page.open(&p).await;
    page.change("line one\n", "line one\ntyped by the owner\n").await;
    on_disk(&p, |t| t.contains("typed by the owner")).await;
    let room = page.room.clone();
    page.say(json!({"t": "leave", "room": room})).await;
    page.until("left").await;
    std::fs::write(&p, read.replace("line two", "line two, by a worker")).unwrap();
    let t = on_disk(&p, |t| t.contains("typed by the owner") && t.contains("by a worker")).await;
    assert_eq!(t, "# Plan\n\nline one\ntyped by the owner\nline two, by a worker\n");
}

/// The question the record is for: a worker wrote this and a person changed it
/// to that. Asked of the file, of each actor, and as corrections alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_record_says_a_person_changed_what_a_worker_wrote() {
    let s = serve().await;
    let p = seed("record.md", "# Plan\n\n");
    let mut page = s.page().await;
    page.open(&p).await;
    let (code, r) = s.call(As::Worker, "POST", "/api/doc/edit", Some(json!({"path": p,
        "edits": [{"find": "# Plan\n\n", "replace": "# Plan\n\nWe ship on Friday.\n"}]}))).await;
    assert_eq!(code, 200, "{r}");
    page.until("y").await;
    page.change("Friday", "Monday").await;
    let ask = format!("/api/doc/edits?path={}&corrections=1", p.display());
    let mut got = Value::Null;
    for _ in 0..60 {
        got = s.call(As::Owner, "GET", &ask, None).await.1;
        if got["edits"].as_array().is_some_and(|a| !a.is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let e = &got["edits"][0];
    assert_eq!((got["measured"].as_bool(), got["n_considered"].as_i64()), (Some(true), Some(1)), "{got}");
    assert_eq!((e["person"].as_str(), e["proven_by"].as_str(), e["worker"].as_str(), e["worker_proven_by"].as_str()),
        (Some("owner"), Some("owner_credential"), Some("worker:doc-lane"), Some("worker_token")), "{e}");
    assert_eq!((e["before"].as_str(), e["after"].as_str()), (Some("We ship on Friday."), Some("We ship on Monday.")));

    let (_, all) = s.call(As::Worker, "GET", &format!("/api/doc/edits?path={}", p.display()), None).await;
    assert_eq!(all["n_considered"], 2, "{all}");
    assert_eq!(all["pending"], 0);
    let first = &all["edits"][1];
    assert_eq!((first["actor"].as_str(), first["on_behalf_of"].as_str(), first["via"].as_str()), (Some("worker:doc-lane"), Some("member:ann@x.com"), Some("doc_edit")));
    assert!(first["request_id"].is_string() || first["trace_id"].is_string(), "{first}");
    let (_, mine) = s.call(As::Worker, "GET", "/api/doc/edits?actor=worker:doc-lane", None).await;
    assert!(mine["n_considered"].as_i64() >= Some(1), "{mine}");
    assert_eq!(s.call(As::Worker, "GET", "/api/doc/edits?actor=owner", None).await.0, 403, "a worker may not read what the owner did across every file");
    assert_eq!(s.call(As::Owner, "GET", "/api/doc/edits", None).await.0, 400);
}
