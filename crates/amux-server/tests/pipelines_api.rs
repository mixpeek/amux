//! `GET /api/pipelines` through the real router, over a real git repository and the files the
//! land path writes (owner, 2026-12-25, MSG-166779).
//!
//! Pinned: a commit on main is a land with its worker, groups, requests, timings and live time;
//! one the builder has not reached is still in flight; a failed land is one row with its tries;
//! the calendar counts the same commits and says which days nothing was recorded; a worker,
//! group, state, place and day filter each narrow it; an isolated worker is hidden from peers
//! and sees only itself; and GitHub, with no App here, reads unmeasured with its reason.
use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use tower::ServiceExt;

const REPO: &str = "acme/widgets";

fn git(dir: &Path, at: i64, args: &[&str]) -> String {
    let when = format!("@{at} +0000");
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Ethan", "-c", "user.email=e@example.com", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
        .args(args)
        .env("GIT_AUTHOR_DATE", &when)
        .env("GIT_COMMITTER_DATE", &when)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn put(home: &Path, p: &str, text: &str) {
    let f = home.join(p);
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(f, text).unwrap();
}

async fn get(app: &axum::Router, uri: &str, who: Option<&str>) -> (StatusCode, Value) {
    let b = Request::builder().uri(uri);
    let b = match who {
        Some(w) => b.header("x-amux-session", w),
        None => b.header(header::AUTHORIZATION, "Bearer owner-tok"),
    };
    let mut req = b.body(Body::empty()).unwrap();
    req.extensions_mut().insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 40000))));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn put_budget(app: &axum::Router, body: &Value, who: Option<&str>) -> (StatusCode, Value) {
    put_to(app, "/api/pipelines/budgets", body, who).await
}

async fn put_to(app: &axum::Router, uri: &str, body: &Value, who: Option<&str>) -> (StatusCode, Value) {
    let b = Request::builder().method("PUT").uri(uri).header(header::CONTENT_TYPE, "application/json").header(header::AUTHORIZATION, "Bearer owner-tok");
    // A worker on the owner's machine can hold the owner's bearer; naming itself is what refuses it.
    let b = match who {
        Some(w) => b.header("x-amux-session", w),
        None => b,
    };
    let mut req = b.body(Body::from(body.to_string())).unwrap();
    req.extensions_mut().insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 40000))));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn subjects(v: &Value) -> Vec<String> {
    v["lands"].as_array().unwrap().iter().map(|r| r["subject"].as_str().unwrap_or("?").to_string()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_land_is_listed_with_who_where_and_when() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::env::set_var("AMUX_HOME", &home);
    // This test writes a record and reads it back, so it waits for each new answer.
    std::env::set_var("AMUX_PIPELINES_WAIT_MS", "60000");
    std::env::set_var("AMUX_PIPELINES_FRESH_MS", "0");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let repo = tmp.path().join("widgets");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, now, &["init", "-q", "-b", "main"]);
    let url = format!("https://github.com/{REPO}.git");
    git(&repo, now, &["remote", "add", "origin", &url]);
    let land = |at: i64, subject: &str, trailers: &str| {
        git(&repo, at, &["commit", "-q", "--allow-empty", "-m", &format!("{subject}\n\nbody\n\n{trailers}")]);
        git(&repo, at, &["rev-parse", "HEAD"])
    };
    let day = 86400;
    let old = land(now - 20 * day, "chore: before workers were named", "Reviewed-by: nobody");
    let a = land(now - 3 * day, "feat: a", "Amux-Session: pw-ops\nAmux-Request: MSG-11, MSG-12");
    let b = land(now - 7200, "fix: b", "Amux-Session: pw-gtm\nAmux-Request: MSG-13");
    let c = land(now - 600, "fix: hidden", "Amux-Session: pw-iso\nAmux-Trace: tr-9");
    git(&repo, now, &["update-ref", "refs/remotes/origin/main", "HEAD"]);

    let dir = repo.display();
    put(&home, "sessions/pw-ops.env", &format!("CC_DIR=\"{dir}\"\nCC_TAGS=ops\n"));
    put(&home, "sessions/pw-gtm.env", &format!("CC_DIR=\"{dir}\"\nCC_TAGS=gtm\n"));
    put(&home, "sessions/pw-iso.env", &format!("CC_DIR=\"{dir}\"\nCC_TAGS=gtm\nCC_ISOLATED=1\n"));
    let key = {
        use sha1::{Digest, Sha1};
        hex::encode(Sha1::digest(format!("{url} main").as_bytes()))[..16].to_string()
    };
    let z = |t: i64| chrono::DateTime::from_timestamp(t, 0).unwrap().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let timeline = |t: i64, outcome: &str, rest: &str| format!("{} pw-gtm verdict=land_timeline outcome={outcome} sha={} {rest} [{key}]\n", z(t), &b[..9]);
    let log = [
        timeline(now - 9000, "failed", "rc=6 gate_s=- total_s=40"),
        timeline(now - 8000, "failed", "rc=6 gate_s=- total_s=44"),
        timeline(now - 7190, "landed", "rc=0 gate_s=100 enqueue_s=10 queued_s=20 lease_wait_s=5 compose_s=3 push_s=11 total_s=149"),
    ];
    put(&home, "logs/land.log", &log.concat());
    let deploys = [
        json!({"sha": old, "at": now - 19 * day, "from_push_s": 60, "kind": "compiled"}),
        json!({"sha": b, "at": now - 7000, "from_push_s": 200, "kind": "compiled"}),
    ];
    put(&home, "deploy-latency.jsonl", &deploys.map(|d| format!("{d}\n")).concat());
    let me = std::process::id();
    put(&home, "locks/land-gate-ci/slot-1/owner", &format!("{me} pw-ops {}\n", now - 90));
    put(&home, &format!("locks/land-gate-ci/wait-{:012}-{me}", now - 30), &format!("{me}\nx\npw-gtm\n"));

    let store = std::sync::Arc::new(Store::open(&home.join("t.db")).unwrap());
    // Reviews of "fix: b": one of an earlier version, two of this one, and one the isolated worker gave.
    let (rev_b, at) = (b.clone(), now as f64);
    // What the owner asked: one a commit cites, one whose turn made a commit, one nobody has acted on.
    store.write(move |c| {
        // The server adds this at boot, which this test does not do.
        c.execute("ALTER TABLE cmd_history ADD COLUMN trace_id TEXT", [])?;
        c.execute("INSERT INTO issues (id,title,desc,status,session,type,creator,owner_type,source,created,updated) VALUES ('W-1','Fix b properly','','doing','pw-gtm','code','command-lifecycle','agent','capture',1,1)", [])?;
        for (id, text, worker, at, trace, card) in [(13, "fix b please", "pw-gtm", now - 7300, "tr-1", "W-1"), (21, "hide it", "pw-iso", now - 700, "tr-9", ""), (22, "start this", "pw-ops", now - 100, "tr-5", "")] {
            c.execute("INSERT INTO cmd_history (id,text,type,session,ts,origin,card_id,trace_id) VALUES (?1,?2,'user',?3,?4,'',NULLIF(?6,''),?5)", rusqlite::params![id, text, worker, at * 1000, trace, card])?;
        }
        c.execute("INSERT INTO review_changes (id,repo,subject,subject_key,author,latest_patch_id,created_at) VALUES (1,?1,'fix: b','fix: b','pw-gtm','new',1)", [REPO])?;
        for (patch, sha) in [("old", "0".repeat(40)), ("new", rev_b.clone())] {
            c.execute("INSERT INTO review_versions (repo,patch_id,change_id,exact_id,commit_sha,subject,proof,version_at) VALUES (?1,?2,1,?2,?3,'fix: b','git',1)", rusqlite::params![REPO, patch, sha])?;
        }
        for (patch, kind, who, verdict, done) in [("old", "worker", "pw-ops", "approved", Some(at - 8000.0)), ("new", "worker", "pw-ops", "changes_requested", Some(at - 7300.0)), ("new", "person", "owner", "requested", None), ("new", "worker", "pw-iso", "approved", Some(at - 7250.0))] {
            c.execute("INSERT INTO reviews (change_id,repo,patch_id,exact_id,commit_sha,author_kind,author,requester_kind,requester,reviewer_kind,reviewer,verdict,current,why,requested_at,decided_at) VALUES (1,?1,?2,?2,?3,'worker','pw-gtm','worker','pw-gtm',?4,?5,?6,?7,'the totals',?8,?9)",
                rusqlite::params![REPO, patch, rev_b, kind, who, verdict, patch == "new", at - 9000.0, done])?;
        }
        Ok(amux_server::db::WriteOutcome { applied: true, events: vec![] })
    }).unwrap();
    let app = router(AppState {
        store,
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: Some("owner-tok".into()),
        reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let q = format!("/api/pipelines?repo={REPO}");

    let (s, v) = get(&app, &q, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["measured"], json!(true), "{}", v["sources"]);
    let row = |v: &Value, sha: &str| {
        v["lands"].as_array().unwrap().iter().find(|r| r["sha"] == json!(sha) && r["state"] != json!("failed")).cloned().unwrap_or(Value::Null)
    };
    let rb = row(&v, &b);
    assert_eq!((rb["state"].as_str(), rb["worker"].as_str()), (Some("live"), Some("pw-gtm")), "{rb}");
    assert_eq!((&rb["groups"], &rb["requests"]), (&json!(["gtm"]), &json!(["MSG-13"])));
    assert_eq!((rb["landed_at"].as_i64(), rb["live_at"].as_i64(), rb["total_s"].as_i64()), (Some(now - 7200), Some(now - 7000), Some(200 + 149)));
    assert_eq!(rb["commit_url"], json!(format!("https://github.com/{REPO}/commit/{b}")));
    let st = |r: &Value, n: &str| r["stages"].as_array().unwrap().iter().find(|s| s["name"] == json!(n)).cloned().unwrap();
    let merge = st(&rb, "push");
    assert_eq!((merge["secs"].as_i64(), merge["wait_s"].as_i64(), merge["work_s"].as_i64()), (Some(39), Some(25), Some(14)), "25 s behind other lands, 14 s of its own");
    assert_eq!(st(&rb, "queued")["state"], json!("unmeasured"), "no gate log says how long it stood in line");
    let build = st(&rb, "build");
    assert_eq!((build["secs"].as_i64(), build["where"].as_str(), build["end"].as_i64()), (Some(200), Some("local"), Some(now - 7000)));
    assert_eq!(st(&rb, "review")["state"], json!("unmeasured"), "no receipt says how long the review took");
    let rc = row(&v, &c);
    assert_eq!((rc["state"].as_str(), rc["stage"].as_str(), &rc["live_at"]), (Some("active"), Some("build"), &Value::Null), "main has it, the server does not");
    assert_eq!(row(&v, &a)["requests"], json!(["MSG-11", "MSG-12"]));
    // The trail: what was asked, the task made from it, the commit, and on to live.
    let reviewed = |r: &Value| r["reviews"].as_array().unwrap().iter().map(|v| format!("{} {} {}", v["reviewer"]["name"].as_str().unwrap(), v["verdict"].as_str().unwrap(), v["current"])).collect::<Vec<_>>();
    assert_eq!(reviewed(&rb), ["pw-ops approved false", "pw-ops changes_requested true", "owner requested true", "pw-iso approved true"], "{rb}");
    assert_eq!((&rb["reviews_recorded"], &rb["reviews"][1]["waited_s"], &rb["reviews"][1]["asked_by"], reviewed(&rc).len()), (&json!(true), &json!(1700), &json!("pw-gtm"), 0));
    let (_, peer) = get(&app, &q, Some("pw-gtm")).await;
    assert!(!reviewed(&row(&peer, &b)).iter().any(|r| r.starts_with("pw-iso")), "a peer does not see what an isolated worker reviewed");
    let trail = |r: &Value| r["trail"].as_array().unwrap().iter().map(|s| format!("{}:{}", s["name"].as_str().unwrap(), s["state"].as_str().unwrap())).collect::<Vec<_>>().join(" ");
    assert_eq!(trail(&rb), "message:done task:done commit:done checks:done review:gap main:done deploy:done live:done", "{rb}");
    assert_eq!((&rb["messages"][0]["how"], &rb["tasks"][0]["title"], &rb["tasks"][0]["kind"], &rb["tasks"][0]["messages"]), (&json!("cited"), &json!("Fix b properly"), &json!("card_amux"), &json!(["MSG-13"])));
    assert_eq!(rc["tasks"], json!([]), "no card and no generated title: a gap, never a guess");
    assert_eq!((&rc["messages"][0]["id"], &rc["messages"][0]["how"]), (&json!("MSG-21"), &json!("turn")), "it cites nothing, and its turn began with this message");
    let (_, m) = get(&app, &format!("{q}&parts=asked"), None).await;
    let said: Vec<(String, String, u64)> = m["asked"]["rows"].as_array().unwrap().iter().map(|r| (r["id"].as_str().unwrap().into(), r["state"].as_str().unwrap().into(), r["n_releases"].as_u64().unwrap())).collect();
    assert_eq!(said, [("MSG-22".into(), "Not started".into(), 0), ("MSG-21".into(), "On its way".into(), 1), ("MSG-13".into(), "Live".into(), 1)], "{m}");
    let (_, m) = get(&app, &format!("{q}&parts=asked"), Some("pw-gtm")).await;
    assert!(!m.to_string().contains("hide it"), "a peer does not read what an isolated worker was asked");
    // A priority is set on the message, and every commit that cites it carries it.
    let prio = |body: Value, who: Option<&'static str>| { let app = app.clone(); async move { put_to(&app, "/api/pipelines/priority", &body, who).await } };
    let (s, p) = prio(json!({"message": "MSG-22", "state": "high", "why": "needed today"}), None).await;
    assert_eq!((s, &p["priority"]["state"], &p["tell"]["worker"]), (StatusCode::OK, &json!("high"), &json!("pw-ops")), "{p}");
    let (_, p) = prio(json!({"message": "MSG-22", "state": "high"}), None).await;
    assert_eq!((&p["changed"], &p["tell"]), (&json!(false), &Value::Null), "said once for each change of setting");
    let (s, p) = prio(json!({"sha": b, "repo": REPO, "state": "first"}), None).await;
    assert_eq!((s, &p["keys"], &p["tell"]), (StatusCode::OK, &json!(["MSG-13"]), &Value::Null), "it has a commit, so nobody is messaged: {p}");
    let (_, again) = get(&app, &q, None).await;
    assert_eq!(row(&again, &b)["priority"]["state"], json!("first"), "the commit carries its message's setting");
    let (_, m) = get(&app, &format!("{q}&parts=asked"), None).await;
    let of = |id: &str| m["asked"]["rows"].as_array().unwrap().iter().find(|r| r["id"] == json!(id)).cloned().unwrap()["priority"]["state"].clone();
    assert_eq!((of("MSG-22"), of("MSG-13"), of("MSG-21")), (json!("high"), json!("first"), Value::Null));
    // A worker may give up its place. It may not take one, for itself or anybody.
    assert_eq!(prio(json!({"message": "MSG-22", "state": "first"}), Some("pw-ops")).await.0, StatusCode::FORBIDDEN);
    assert_eq!(prio(json!({"message": "MSG-22", "state": "low"}), Some("pw-gtm")).await.0, StatusCode::FORBIDDEN, "another worker's");
    assert_eq!(prio(json!({"message": "MSG-22", "state": "low"}), Some("pw-ops")).await.0, StatusCode::OK);
    assert_eq!(prio(json!({"message": "MSG-22", "state": null}), Some("pw-ops")).await.0, StatusCode::FORBIDDEN, "undoing low is raising");
    let (_, log) = get(&app, "/api/pipelines/priority", None).await;
    assert_eq!((&log["set"]["MSG-22"]["state"], &log["changes"][0]["by"], &log["changes"][0]["old"], log["n_considered"].as_u64()), (&json!("low"), &json!("pw-ops"), &json!("high"), Some(2)), "{log}");
    // The land scripts' copy can be edited by anyone here. The server answers from its own record,
    // for an isolated worker's land too, and puts the copy back.
    put(&home, "pipelines/priority.json", &json!({"set": {"MSG-21": {"state": "first", "at": 1.0, "by": "owner"}}}).to_string());
    let (s, said) = get(&app, "/api/pipelines/priority?keys=MSG-21,MSG-22", Some("pw-iso")).await;
    assert_eq!((s, &said["set"]["MSG-21"], &said["set"]["MSG-22"]["state"]), (StatusCode::OK, &Value::Null, &json!("low")), "{said}");
    let copy: Value = serde_json::from_str(&std::fs::read_to_string(home.join("pipelines/priority.json")).unwrap()).unwrap();
    assert_eq!((&copy["set"]["MSG-21"], &copy["set"]["MSG-22"]["at"]), (&Value::Null, &said["set"]["MSG-22"]["at"]), "the same instant on both sides, or no raise would ever be confirmed");
    assert_eq!(prio(json!({"message": "MSG-22", "state": "loud"}), None).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(prio(json!({"message": "MSG-404", "state": "low"}), None).await.0, StatusCode::NOT_FOUND);
    // A try that fell short of a change that has not landed since is that change, stopped.
    let failed: Vec<&Value> = v["lands"].as_array().unwrap().iter().filter(|r| r["state"] == json!("failed")).collect();
    assert_eq!(failed.len(), 0, "both failed tries belong to the change that landed: {failed:?}");
    assert_eq!((rb["tries"].as_u64(), rb["phase"].as_str(), rc["phase"].as_str()), (Some(3), Some("live"), Some("deployed")), "one change, three tries");

    // The overview: every change counted, and who they wait on.
    let (_, o) = get(&app, &format!("{q}&parts=overview&by=worker"), None).await;
    let o = &o["overview"];
    let count = |p: &str| o["phases"].as_array().unwrap().iter().find(|x| x["name"] == json!(p)).cloned().unwrap_or_default()["count"].clone();
    assert_eq!((count("live"), count("deployed"), count("written")), (json!(2), json!(1), Value::Null), "{o}");
    assert_eq!((&o["reviews"]["measured"], &o["reviews"]["n_considered"]), (&json!(true), &json!(4)), "{o}");
    let owed = &o["reviews"]["owed"];
    assert_eq!((owed.as_array().unwrap().len(), &owed[0]["name"], &owed[0]["count"], &owed[0]["reviews"][0]["subject"]), (1, &json!("owner"), &json!(1), &json!("fix: b")), "{owed}");
    let gtm = o["table"].as_array().unwrap().iter().find(|t| t["name"] == json!("pw-gtm")).cloned().unwrap_or_default();
    assert_eq!(gtm["live_7d"], json!(1), "{o}");
    assert_eq!(get(&app, "/api/pipelines?by=moon", None).await.0, StatusCode::BAD_REQUEST);

    // The calendar counts the same commits, and knows what it cannot know.
    let cal = &v["calendar"];
    assert_eq!((&cal["measured"], cal["total"].as_u64()), (&json!(true), Some(4)));
    let days = cal["days"].as_array().unwrap();
    assert_eq!((&days[0]["measured"], &days[0]["landed"]), (&json!(false), &Value::Null), "a day before the first commit is not a day with none");
    assert!(days.iter().any(|d| d["measured"] == json!(true) && d["landed"] == json!(0)));
    let (_, w) = get(&app, &format!("{q}&worker=pw-gtm"), None).await;
    assert_eq!(w["calendar"]["total"], json!(1));
    let measured = |v: &Value| v["calendar"]["days"].as_array().unwrap().iter().filter(|d| d["measured"] == json!(true)).count();
    assert!(measured(&w) < measured(&v), "a worker's days are known only since commits name workers");

    // No App on this server: unmeasured, with the reason.
    let why = v["workflows"]["why_unmeasured"].as_str();
    assert_eq!((&v["workflows"]["measured"], why), (&json!(false), Some("no GitHub App is set up on this server")));
    assert_eq!(v["reconciliation"]["measured"], json!(false));
    let newest = &v["releases"]["rows"][0];
    assert_eq!((&v["releases"]["measured"], &newest["sha"], newest["carried"].as_u64()), (&json!(true), &json!(b), Some(2)));

    // The first screen: small, and the rest on request.
    let (_, small) = get(&app, &format!("{q}&compact=1"), None).await;
    assert!(small.get("calendar").is_none() && small.get("workflows").is_none(), "only what the first screen draws");
    assert_eq!((small["top"]["live"]["sha"].clone(), small["top"]["stuck"].as_u64()), (json!(b), Some(0)));
    assert!(small.to_string().len() * 2 < v.to_string().len(), "{} against {}", small.to_string().len(), v.to_string().len());
    let rs = row(&small, &b);
    assert!(rs.get("receipt").is_none() && rs["stages"].as_array().unwrap().iter().all(|s| s["secs"].as_i64() > Some(0)));
    let (_, one) = get(&app, &format!("{q}&land=commit/{b}"), None).await;
    assert_eq!((one["lands"].as_array().map(Vec::len), one["lands"][0]["stages"].as_array().map(Vec::len)), (Some(1), Some(7)), "one row, whole");
    let (_, page) = get(&app, &format!("{q}&limit=1&offset=1&parts=lands"), None).await;
    assert_eq!((page["lands"].as_array().map(Vec::len), page["truncated"].clone()), (Some(1), json!(true)));
    assert_eq!(get(&app, "/api/pipelines?parts=moon", None).await.0, StatusCode::BAD_REQUEST);

    // Filters.
    let (_, g) = get(&app, &format!("{q}&group=ops&state=live"), None).await;
    assert_eq!(subjects(&g), ["feat: a"]);
    let day_of = |t: i64| chrono::DateTime::from_timestamp(t, 0).unwrap().with_timezone(&chrono::Local).format("%Y-%m-%d").to_string();
    let (_, d) = get(&app, &format!("{q}&day={}", day_of(now - 20 * day)), None).await;
    assert_eq!(subjects(&d), ["chore: before workers were named"], "a day's lands come from git, however old");
    assert_eq!(get(&app, &format!("{q}&where=gke"), None).await.1["lands"], json!([]));
    assert_eq!(get(&app, "/api/pipelines?day=tuesday", None).await.0, StatusCode::BAD_REQUEST);

    // Upcoming releases: nearest to live first, each with its track, its worker and its messages.
    let (_, up) = get(&app, &format!("{q}&state=upcoming&compact=1"), None).await;
    let first = &up["lands"][0];
    assert_eq!((first["sha"].clone(), first["status"].as_str()), (json!(c), Some("Going live")), "{first}");
    assert_eq!(first["track"].as_array().map(Vec::len), Some(6));
    assert_eq!((&first["messages"][0]["id"], &first["messages"][0]["how"]), (&json!("MSG-21"), &json!("turn")), "it cites none, and its turn began with that message");
    assert!(first["estimate"]["why"].is_string(), "no audit here, so no estimate, and it says why");
    let (_, rel) = get(&app, &format!("{q}&state=released&compact=1"), None).await;
    assert!(rel["lands"].as_array().unwrap().iter().all(|r| r["status"] == json!("Released")), "{rel}");
    let (_, page) = get(&app, &format!("{q}&land=commit/{b}"), None).await;
    let detail = &page["lands"][0]["detail"];
    assert_eq!((detail["commit"]["measured"].clone(), detail["commit"]["author"].as_str()), (json!(true), Some("Ethan")), "{detail}");
    assert_eq!(page["lands"][0]["messages"][0]["text"], json!("fix b please"));

    // In flight, where the record names no repository.
    let (_, act) = get(&app, "/api/pipelines?state=queued", None).await;
    let waits: Vec<&str> = act["lands"].as_array().unwrap().iter().filter_map(|r| r["waiting_for"].as_str()).collect();
    assert_eq!(waits, ["a slot in the CI line, place 1 of 1"]);

    // Spend: nothing to read is unmeasured, never 0.
    let (_, none) = get(&app, &format!("{q}&parts=spend"), None).await;
    assert_eq!((&none["spend"]["measured"], none["spend"].get("today")), (&json!(false), None), "{}", none["spend"]);
    let receipt = json!({"patch_id": "a".repeat(40), "head": b, "lane": "pw-gtm", "at": now - 5, "secs": 60, "pass": true, "blocked_by": [], "legs": {"review": {"key": "subject:fix: b", "secs": 30, "cost_usd": 1.25}}});
    put(&home, &format!("land-gate/receipts/{}.json", "a".repeat(40)), &receipt.to_string());

    // A budget is the owner's to set: a worker is refused, by the server.
    let budget = json!({"scope": "worker", "name": "pw-gtm", "day": {"max": 1.0}, "at_max": "hold", "counts": "all"});
    let (s, refused) = put_budget(&app, &budget, Some("pw-ops")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(put_budget(&app, &budget, Some("pw-gtm")).await.0, StatusCode::FORBIDDEN, "not even its own");
    assert_eq!(get(&app, "/api/pipelines/budgets", None).await.1["budgets"], json!([]), "a refused change changed nothing");
    assert_eq!(put_budget(&app, &json!({"scope": "workspace", "day": {"min": 5, "max": 1}}), None).await.0, StatusCode::BAD_REQUEST);
    let (s, set) = put_budget(&app, &budget, None).await;
    assert_eq!((s, &set["change"]["old"], &set["change"]["new"]["day"]["max"]), (StatusCode::OK, &Value::Null, &json!(1.0)), "{set}");
    let mut more = budget.clone();
    more["day"]["max"] = json!(2.0);
    put_budget(&app, &more, None).await;
    let (_, log) = get(&app, "/api/pipelines/budgets", None).await;
    let last = &log["changes"][0];
    assert_eq!((log["changes"].as_array().map(Vec::len), &last["old"]["day"]["max"], &last["new"]["day"]["max"], last["by"].is_string(), last["at"].is_i64()), (Some(2), &json!(1.0), &json!(2.0), true, true), "who, when, old and new");
    put_budget(&app, &budget, None).await;
    let (_, sp) = get(&app, &format!("{q}&parts=spend"), None).await;
    let sp = &sp["spend"];
    assert_eq!((&sp["review"]["today"], &sp["today"]), (&json!(1.25), &json!(0.0)), "a review on a subscription is usage, never money spent: {sp}");
    assert_eq!((&sp["budgets"][0]["periods"][0]["state"], &sp["budgets"][0]["at_max"]), (&json!("over"), &json!("hold")), "this budget asked to count it: 1.25 of 1.00");
    let github = sp["by_location"].as_array().unwrap().iter().find(|l| l["name"] == json!("github")).cloned().unwrap_or_default();
    assert_eq!((&github["usd"], &github["basis"]), (&Value::Null, &json!("cost not recorded")));
    let (_, first) = get(&app, &format!("{q}&compact=1"), None).await;
    assert_eq!(first["top"]["spend"]["review_today"], json!(1.25), "{}", first["top"]);

    // Who sees what follows the worker list.
    let (_, peer) = get(&app, &q, Some("pw-ops")).await;
    let seen = peer.to_string();
    assert!(!seen.contains("pw-iso") && !seen.contains("fix: hidden"), "a peer cannot find an isolated worker here");
    let (_, iso) = get(&app, &q, Some("pw-iso")).await;
    assert_eq!(subjects(&iso), ["fix: hidden"], "an isolated worker sees its own");
    assert_eq!((&iso["workflows"]["measured"], iso["calendar"]["total"].as_u64()), (&json!(false), Some(1)));
}
