//! `/api/reviews` through the composed router, with real worker tokens, real
//! git repositories and the real send path (docs/design/reviews.md).

use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

const OWNER: &str = "reviews-test-owner";

/// One home for the file: its workers, and a token for each. They are per-run
/// tokens: the owner's answer starts a stopped worker, as any owner message
/// does, and a start replaces the worker's own token while another test is
/// still using it.
struct Fleet {
    tokens: std::collections::HashMap<&'static str, amux_server::api::worker_identity::RunToken>,
}

fn fleet() -> &'static Fleet {
    static FLEET: OnceLock<Fleet> = OnceLock::new();
    FLEET.get_or_init(|| {
        let dir = amux_server::test_tempdirs::keep(tempfile::tempdir().unwrap());
        std::fs::create_dir_all(dir.path().join("sessions")).unwrap();
        std::env::set_var("AMUX_HOME", dir.path());
        let mut tokens = std::collections::HashMap::new();
        for (name, extra) in [
            ("rv-ann", "CC_TAGS=alpha"),
            ("rv-sec", "CC_TAGS=alpha"),
            ("rv-bob", "CC_TAGS=alpha"),
            ("rv-far", "CC_TAGS=beta"),
            ("rv-iso", "CC_TAGS=alpha\nCC_ISOLATED=1"),
        ] {
            std::fs::write(
                dir.path().join(format!("sessions/{name}.env")),
                format!("CC_DIR=/tmp\nCC_AUTO_START=0\nAMUX_BOARD_DELEGATION=0\n{extra}\n"),
            )
            .unwrap();
            tokens.insert(name, amux_server::api::worker_identity::mint_run(dir.path(), name).expect("a token is minted"));
        }
        Fleet { tokens }
    })
}

fn app() -> (axum::Router, Arc<Store>) {
    fleet();
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("t.db")).unwrap());
    amux_server::test_tempdirs::keep(dir);
    let state = AppState {
        store: store.clone(),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: Some(OWNER.into()),
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    (router(state), store)
}

type Who = Vec<(&'static str, String)>;

/// Headers of a worker, as its own CLI sends them.
fn as_worker(name: &str) -> Who {
    vec![
        ("x-amux-session", name.into()),
        ("x-amux-worker-token", fleet().tokens[name].value.clone()),
        ("authorization", format!("Bearer {OWNER}")),
    ]
}

fn as_owner() -> Who {
    vec![("authorization", format!("Bearer {OWNER}"))]
}

async fn call(app: &axum::Router, who: &Who, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "127.0.0.1:8824")
        .header(header::CONTENT_TYPE, "application/json");
    for (k, v) in who {
        req = req.header(*k, v);
    }
    let body = if method == "GET" { Body::empty() } else { Body::from(body.to_string()) };
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=dev@acme.test", "-c", "commit.gpgsign=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

const TILL: &str = "def total(xs):\n    n = 0\n    for x in xs:\n        n += x\n";

/// A repository with one commit by `rv-ann` on top of a first one.
fn repo() -> (PathBuf, String) {
    let dir = amux_server::test_tempdirs::keep(tempfile::tempdir().unwrap()).path().to_path_buf();
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["config", "core.hooksPath", "/dev/null"]);
    git(&dir, &["remote", "add", "origin", "git@github.com:acme/shop.git"]);
    std::fs::write(dir.join("till.py"), format!("{TILL}    return n\n")).unwrap();
    commit(&dir, "start", "rv-ann");
    std::fs::write(dir.join("till.py"), format!("{TILL}        audit(n)\n    return n\n")).unwrap();
    let c = commit(&dir, "fix: audit the till", "rv-ann");
    (dir, c)
}

fn commit(dir: &Path, subject: &str, by: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--no-verify", "-m", &format!("{subject}\n\nAmux-Session: {by}")]);
    git(dir, &["rev-parse", "HEAD"])
}

fn ask(dir: &Path, commit: &str, reviewer: &str) -> Value {
    json!({"dir": dir, "commit": commit, "reviewer": reviewer, "why": "is the audit in the right place?"})
}

fn id_of(v: &Value) -> String {
    v["review"]["id"].as_str().unwrap_or_else(|| panic!("no review in {v}")).to_string()
}

#[tokio::test]
async fn a_worker_asks_another_and_only_that_worker_can_answer() {
    let (app, _) = app();
    let (dir, c) = repo();
    let (st, v) = call(&app, &as_worker("rv-ann"), "POST", "/api/reviews", ask(&dir, &c, "rv-sec")).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let r = &v["review"];
    assert_eq!(r["repo"], json!("acme/shop"), "{v}");
    assert_eq!(r["commit"], json!(c), "{v}");
    assert_eq!(r["state"], json!("requested"), "{v}");
    assert_eq!(r["version_proof"], json!("git"), "{v}");
    assert_eq!(r["author"], json!({"kind": "worker", "name": "rv-ann"}), "{v}");
    assert!(matches!(r["delivery"].as_str(), Some("sent" | "queued")), "the request went out as a message: {v}");
    let id = id_of(&v);
    let decide = format!("/api/reviews/{id}/decide");
    let yes = json!({"verdict": "approved", "reason": "the audit runs per item", "reviewer": "rv-sec", "by": "rv-sec"});

    // Every way of being somebody else.
    let mut forged = as_worker("rv-bob");
    forged[0].1 = "rv-sec".into();
    let named_owner = vec![("x-amux-session", "rv-sec".to_string()), ("authorization", format!("Bearer {OWNER}"))];
    for (what, who, code) in [
        ("rv-sec's name with rv-bob's token", forged, "worker_unproven"),
        ("rv-sec's name with the owner's credential", named_owner, "worker_unproven"),
        ("rv-bob, naming rv-sec in the body", as_worker("rv-bob"), "not_the_reviewer"),
        ("the author", as_worker("rv-ann"), "not_the_reviewer"),
        ("the owner, for rv-sec", as_owner(), "not_the_reviewer"),
    ] {
        let (st, v) = call(&app, &who, "POST", &decide, yes.clone()).await;
        assert_eq!((st, v["code"].as_str()), (StatusCode::FORBIDDEN, Some(code)), "{what}: {v}");
    }
    let (st, v) = call(&app, &as_worker("rv-sec"), "POST", &decide, yes.clone()).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["review"]["state"], json!("approved"), "{v}");
    assert_eq!(v["review"]["counts"], json!(true), "{v}");
    assert_eq!(v["review"]["proof"], json!("worker_token"), "{v}");
    let (_, again) = call(&app, &as_worker("rv-sec"), "POST", &decide, yes).await;
    assert_eq!(again["changed"], json!(false), "saying it twice is one answer: {again}");

    let (_, one) = call(&app, &as_owner(), "GET", &format!("/api/reviews/{id}"), Value::Null).await;
    let steps: Vec<&str> = one["history"].as_array().unwrap().iter().filter_map(|h| h["step"].as_str()).collect();
    assert_eq!(steps, ["requested", "delivered", "approved"], "{one}");
}

#[tokio::test]
async fn nobody_reviews_their_own_change_and_asking_twice_sends_once() {
    let (app, store) = app();
    let (dir, c) = repo();
    for (who, reviewer, code) in [
        ("rv-ann", "rv-ann", "own_change"),
        ("rv-bob", "rv-ann", "own_change"),
        ("rv-bob", "rv-bob", "own_request"),
    ] {
        let (st, v) = call(&app, &as_worker(who), "POST", "/api/reviews", ask(&dir, &c, reviewer)).await;
        assert_eq!((st, v["code"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some(code)), "{who} asking {reviewer}: {v}");
    }
    let (st, first) = call(&app, &as_worker("rv-ann"), "POST", "/api/reviews", ask(&dir, &c, "rv-sec")).await;
    assert_eq!(st, StatusCode::CREATED, "{first}");
    let (st, second) = call(&app, &as_worker("rv-ann"), "POST", "/api/reviews", ask(&dir, &c, "rv-sec")).await;
    assert_eq!(st, StatusCode::OK, "{second}");
    assert_eq!(second["already_requested"], json!(true), "{second}");
    assert_eq!(second["delivered_now"], json!(false), "{second}");
    assert_eq!(id_of(&first), id_of(&second));
    let n: i64 = store
        .read()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM review_events WHERE step='delivered'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn an_approval_holds_through_a_real_rebase_and_ends_with_a_real_edit() {
    let (app, _) = app();
    let (dir, c) = repo();
    let yes = json!({"verdict": "approved", "reason": "read it"});
    let (_, v) = call(&app, &as_worker("rv-ann"), "POST", "/api/reviews", ask(&dir, &c, "rv-sec")).await;
    let id = id_of(&v);
    let decide = format!("/api/reviews/{id}/decide");
    let (st, v) = call(&app, &as_worker("rv-sec"), "POST", &decide, yes.clone()).await;
    assert_eq!(st, StatusCode::OK, "{v}");

    // Another file lands first; the change is rebased over it.
    git(&dir, &["checkout", "-q", "-b", "other", "HEAD~1"]);
    std::fs::write(dir.join("README"), "shop\n").unwrap();
    commit(&dir, "docs: readme", "rv-bob");
    git(&dir, &["cherry-pick", &c]);
    let rebased = git(&dir, &["rev-parse", "HEAD"]);
    assert_ne!(rebased, c);
    let (st, v) = call(&app, &as_worker("rv-ann"), "POST", "/api/reviews", ask(&dir, &rebased, "rv-sec")).await;
    assert_eq!((st, id_of(&v)), (StatusCode::OK, id.clone()), "{v}");
    assert_eq!(v["review"]["state"], json!("approved"), "{v}");
    let (_, found) = call(&app, &as_owner(), "GET", &format!("/api/reviews?commit={rebased}"), Value::Null).await;
    assert_eq!(found["reviews"][0]["id"], json!(id), "found by its new commit: {found}");

    // The same lines, one of them indented less: another program, one patch-id.
    std::fs::write(dir.join("till.py"), format!("{TILL}    audit(n)\n    return n\n")).unwrap();
    git(&dir, &["commit", "-q", "-a", "--no-verify", "--amend", "--no-edit"]);
    let edited = git(&dir, &["rev-parse", "HEAD"]);
    let (st, v) = call(&app, &as_worker("rv-ann"), "POST", "/api/reviews", ask(&dir, &edited, "rv-sec")).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["review"]["state"], json!("requested"), "{v}");
    let (_, old) = call(&app, &as_owner(), "GET", &format!("/api/reviews/{id}"), Value::Null).await;
    assert_eq!((&old["state"], &old["counts"]), (&json!("out_of_date"), &json!(false)), "{old}");
    assert_eq!(old["change"], v["review"]["change"], "{old}");
    assert_eq!(old["patch_id"], v["review"]["patch_id"], "git's stable patch-id cannot tell these apart, so exact_id must");
    let (st, v) = call(&app, &as_worker("rv-sec"), "POST", &decide, json!({"verdict": "approved", "reason": "still fine"})).await;
    assert_eq!((st, v["code"].as_str()), (StatusCode::CONFLICT, Some("out_of_date")), "{v}");
}

#[tokio::test]
async fn a_person_is_asked_and_no_worker_answers_for_them() {
    let (app, _) = app();
    let (dir, c) = repo();
    let (st, v) = call(&app, &as_worker("rv-iso"), "POST", "/api/reviews", ask(&dir, &c, "owner")).await;
    assert_eq!(st, StatusCode::CREATED, "an isolated worker may ask a person: {v}");
    assert_eq!(v["review"]["delivery"], json!("listed"), "{v}");
    let decide = format!("/api/reviews/{}/decide", id_of(&v));
    let said = json!({"verdict": "approved", "reason": "the owner said yes in chat"});
    let (st, v) = call(&app, &as_worker("rv-sec"), "POST", &decide, said.clone()).await;
    assert_eq!((st, v["code"].as_str()), (StatusCode::FORBIDDEN, Some("worker_as_person")), "{v}");
    let (st, _) = call(&app, &vec![], "POST", &decide, said).await;
    assert!(st == StatusCode::FORBIDDEN || st == StatusCode::UNAUTHORIZED, "no credential: {st}");
    let (st, v) = call(&app, &as_owner(), "POST", &decide, json!({"verdict": "approved", "reason": "read it"})).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["review"]["reviewer"], json!({"kind": "person", "name": "owner"}), "{v}");
}

#[tokio::test]
async fn message_rules_decide_who_can_be_asked_and_a_refusal_records_nothing() {
    let (app, store) = app();
    let (dir, c) = repo();
    for (from, to) in [("rv-ann", "rv-far"), ("rv-bob", "rv-iso"), ("rv-iso", "rv-sec")] {
        let (st, v) = call(&app, &as_worker(from), "POST", "/api/reviews", ask(&dir, &c, to)).await;
        assert_eq!((st, v["code"].as_str()), (StatusCode::FORBIDDEN, Some("cannot_message_reviewer")), "{from} asking {to}: {v}");
    }
    let n: i64 = store
        .read()
        .unwrap()
        .query_row("SELECT (SELECT COUNT(*) FROM reviews) + (SELECT COUNT(*) FROM review_versions)", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);

    // An isolated worker reads its own reviews and no others; others do not read its.
    call(&app, &as_worker("rv-ann"), "POST", "/api/reviews", ask(&dir, &c, "rv-sec")).await;
    std::fs::write(dir.join("x"), "x").unwrap();
    let own = commit(&dir, "feat: x", "rv-iso");
    let (st, v) = call(&app, &as_worker("rv-iso"), "POST", "/api/reviews", ask(&dir, &own, "owner")).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let hidden = id_of(&v);
    for (who, author) in [("rv-iso", "rv-iso"), ("rv-bob", "rv-ann")] {
        let (_, v) = call(&app, &as_worker(who), "GET", "/api/reviews", Value::Null).await;
        let got: Vec<&str> = v["reviews"].as_array().unwrap().iter().filter_map(|r| r["author"]["name"].as_str()).collect();
        assert_eq!(got, [author], "{who}: {v}");
        assert_eq!(v["n_considered"], json!(1), "{who}: the count gives nothing away: {v}");
    }
    let (st, _) = call(&app, &as_worker("rv-bob"), "GET", &format!("/api/reviews/{hidden}"), Value::Null).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

/// Every worker here can read the owner's credential. One that uses it and
/// leaves its own name off is caught by the process it runs in.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_leaves_its_name_off_is_not_the_owner() {
    let (app, _) = app();
    let (dir, c) = repo();
    let (_, v) = call(&app, &as_worker("rv-ann"), "POST", "/api/reviews", ask(&dir, &c, "owner")).await;
    let id = id_of(&v);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/reviews/{id}/decide", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await
    });
    // An isolated worker's launch names it in another variable.
    let (ann, iso) = (Some(("AMUX_SESSION", "rv-ann")), Some(("AMUX_ISOLATED_WORKER", "rv-iso")));
    for (worker, relayed) in [(ann, false), (ann, true), (iso, false), (None, false)] {
        // A shell in between that drops the name from curl's own environment.
        let mut c = tokio::process::Command::new("sh");
        c.args(["-c", r#"env -u AMUX_SESSION -u AMUX_ISOLATED_WORKER curl "$@"; exit $?"#, "sh"]);
        for v in ["AMUX_WORKER", "AMUX_ISOLATED_WORKER", "AMUX_STATUS_WORKER"] {
            c.env_remove(v);
        }
        c.args(["-s", "--max-time", "30", "-X", "POST", "-H", "Content-Type: application/json", "-H"])
            .arg(format!("Authorization: Bearer {OWNER}"))
            .args(["-d", r#"{"verdict":"approved","reason":"ok"}"#])
            .env_remove("AMUX_SESSION");
        if relayed {
            c.args(["-H", "X-Forwarded-For: 100.64.0.9"]);
        }
        if let Some((k, w)) = worker {
            c.env(k, w);
        }
        let o = c.arg(&url).output().await.unwrap();
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("{o:?}"));
        if worker.is_some() {
            assert_eq!(v["code"], json!("worker_as_person"), "relayed={relayed}: {v}");
        } else {
            assert_eq!(v["review"]["state"], json!("approved"), "the owner's own terminal: {v}");
        }
    }
}

#[tokio::test]
async fn automatic_reviews_come_from_receipts_once() {
    let (_, store) = app();
    let (dir, c) = repo();
    // A home of its own: this one has receipts in it.
    let h = tempfile::tempdir().unwrap();
    for d in ["sessions", "land-gate/receipts", "vision-review/shop"] {
        std::fs::create_dir_all(h.path().join(d)).unwrap();
    }
    std::fs::write(h.path().join("sessions/rv-ann.env"), format!("CC_DIR={}\n", dir.display())).unwrap();
    // The patch-id the way scripts/land_gate.py commit_patch_ids computes it.
    let show = Command::new("sh")
        .arg("-c")
        .arg(format!("git -C '{}' show --format= {c} | git patch-id --stable", dir.display()))
        .output()
        .unwrap();
    let patch = String::from_utf8_lossy(&show.stdout).split(' ').next().unwrap().to_string();
    let base = git(&dir, &["rev-parse", "HEAD~1"]);
    let write = |verdict: &str, at: f64| {
        let r = json!({
            "patch_id": "whole", "commit_patch_ids": [patch], "head": c, "base": base, "lane": "rv-ann", "at": at, "secs": 90,
            "legs": {"review": {"verdict": verdict, "blocking": [{"title": "audit runs twice"}], "summaries": ["fine"]}},
        });
        std::fs::write(h.path().join("land-gate/receipts/one.json"), r.to_string()).unwrap();
    };
    write("review_blocking", 1_790_000_000.0);
    let line = |inv: &str, v: &str| {
        json!({"commit": &c[..12], "invariant": inv, "verdict": v, "reason": "because", "repo": "shop", "ts": "2026-12-20T10:00:00-0500"}).to_string()
    };
    std::fs::write(
        h.path().join("vision-review/shop/verdicts.jsonl"),
        format!("{}\n{}\n", line("A4", "pass"), line("A10", "violation")),
    )
    .unwrap();

    let import = amux_server::api::reviews_import::run;
    assert_eq!(import(&store, h.path()).await, 2);
    assert_eq!(import(&store, h.path()).await, 0, "read once");
    let verdicts = |store: &Store| -> Vec<String> {
        let conn = store.read().unwrap();
        let mut st = conn
            .prepare("SELECT reviewer || ' ' || verdict || ' ' || author || ' ' || patch_id FROM reviews WHERE reviewer_kind='automatic' ORDER BY reviewer")
            .unwrap();
        let v = st.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        v
    };
    assert_eq!(
        verdicts(&store),
        [format!("land-review changes_requested rv-ann {patch}"), format!("vision-review changes_requested rv-ann {patch}")]
    );
    // The next round on the same version passes: one review, two steps.
    std::thread::sleep(std::time::Duration::from_millis(20));
    write("review_pass", 1_790_000_900.0);
    assert_eq!(import(&store, h.path()).await, 1);
    assert_eq!(verdicts(&store)[0], format!("land-review approved rv-ann {patch}"));
}
