use super::*;
use crate::api::settings::test_env;
use axum::http::HeaderValue;

fn opp(id: &str) -> Value {
    json!({"id": id, "kind": "slow_test", "repository": "o/r", "title": "draw-tab.spec.ts takes 5 min", "evidence": ["one\nfact"], "links": [],
        "population": {"n": 30, "what": "checks"}, "saving": {"seconds_per_land": 12.0, "usd_per_month": null, "usd_why": "not recorded", "how": "half"},
        "risk": {"level": "low"}, "confidence": "medium", "goal": "Make it faster.", "files": ["e2e/draw-tab.spec.ts"], "subjects": ["draw-tab.spec.ts"], "protected": false,
        "measure": {"name": "spec_seconds", "args": {"specs": ["draw-tab.spec.ts"]}, "unit": "test seconds a land", "value": 100.0, "n": 30}, "still_true": true, "rank": 1})
}

fn lane(name: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("x-amux-session", HeaderValue::from_str(name).unwrap());
    h
}

fn git(dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git").arg("-C").arg(dir).args(["-c", "user.email=t@t.invalid", "-c", "user.name=t", "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
    assert!(ok.status.success(), "{args:?}: {}", String::from_utf8_lossy(&ok.stderr));
}

/// A home with a repository, an ordinary worker, an isolated one, and `opps` found.
fn home(opps: Vec<Value>) -> (tempfile::TempDir, AppState, test_env::HomeGuard) {
    let tmp = tempfile::tempdir().unwrap();
    let guard = test_env::set_home(tmp.path());
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
    let sessions = tmp.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(sessions.join("coder.env"), "CC_DIR=\"/tmp\"\n").unwrap();
    std::fs::write(sessions.join("alone.env"), "CC_DIR=\"/tmp\"\nCC_ISOLATED=\"1\"\n").unwrap();
    let opps: Vec<Value> = opps.into_iter().map(|mut o| { if o["checkout"].is_null() { o["checkout"] = json!(repo.to_string_lossy()); } o }).collect();
    write_found(tmp.path(), json!({"measured": true, "n_considered": 30, "at": 5, "opportunities": opps, "detectors": [], "after": {}}));
    (tmp, crate::api::standing_approvals::tests::test_state(), guard)
}

fn write_found(home: &Path, v: Value) {
    write_file(&dir(home).join("opportunities.json"), &v.to_string()).unwrap();
}

async fn body(r: Response) -> (StatusCode, Value) {
    let code = r.status();
    let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
    (code, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

async fn press(st: &AppState, h: HeaderMap, id: &str) -> (StatusCode, Value) {
    body(start_one(State(st.clone()), h, UrlPath(id.into()), None).await).await
}

async fn rows(st: &AppState) -> Value {
    body(list(State(st.clone()), HeaderMap::new(), Query(Filter::default())).await).await.1
}

fn uri() -> Uri {
    "/api/pipelines/opportunities".parse().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn two_presses_start_one_worker_and_a_stopped_one_frees_it() {
    let (tmp, st, _g) = home(vec![opp("slow-1")]);
    let (a, b) = tokio::join!(press(&st, HeaderMap::new(), "slow-1"), press(&st, HeaderMap::new(), "slow-1"));
    assert!(a.0.is_success() && b.0.is_success(), "{a:?} {b:?}");
    let worker = a.1["worker"].as_str().unwrap().to_string();
    assert_eq!(a.1["worker"], b.1["worker"], "two presses at once give one worker");
    assert_eq!([&a.1["repeated"], &b.1["repeated"]].iter().filter(|r| ***r == json!(true)).count(), 1);
    let env = sv::parse_env(&worker);
    assert_eq!((env.get("CC_WORK"), env.get("CC_ISOLATED"), env.get("CC_WORKTREE")), (Some("1"), Some("1"), Some("1")), "a Home Work item in its own copy of the repository");

    let v = rows(&st).await;
    let o = &v["opportunities"][0];
    assert_eq!((o["state"].clone(), o["work"]["worker"].clone(), v["counts"]["in_progress"].clone()), (json!("in_progress"), json!(worker), json!(1)));
    assert!(o["work"]["started_by"].as_str().unwrap().starts_with("owner"), "who pressed it is kept: {}", o["work"]);
    assert_eq!(o["work"]["before"], json!(100.0), "the number before the work is kept with it");

    let file = tmp.path().join("sessions").join(format!("{worker}.env"));
    std::fs::write(&file, format!("{}CC_ARCHIVED=\"1\"\n", std::fs::read_to_string(&file).unwrap())).unwrap();
    let v = rows(&st).await;
    assert_eq!((v["opportunities"][0]["state"].clone(), v["opportunities"][0]["work"]["ended"].clone()), (json!("new"), json!(true)));
    let again = press(&st, HeaderMap::new(), "slow-1").await.1;
    assert_ne!(again["worker"], json!(worker), "a new attempt is a new worker: {again}");
    assert_eq!(rows(&st).await["opportunities"][0]["work"]["attempt"], json!(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn isolated_workers_members_and_unknown_names_start_nothing() {
    let (_tmp, st, _g) = home(vec![opp("slow-1")]);
    for who in ["alone", "nobody", "../coder"] {
        assert_eq!(press(&st, lane(who), "slow-1").await.0, StatusCode::FORBIDDEN, "{who}");
        assert_eq!(list(State(st.clone()), lane(who), Query(Filter::default())).await.status(), StatusCode::FORBIDDEN, "{who} may not read it either");
        assert_eq!(start_many(State(st.clone()), lane(who), Json(json!({"ids": ["slow-1"]}))).await.status(), StatusCode::FORBIDDEN, "{who}");
    }
    assert_eq!(rows(&st).await["counts"]["new"], json!(1), "nothing was started");
    let (code, v) = press(&st, lane("coder"), "slow-1").await;
    assert_eq!(code, StatusCode::CREATED, "a worker that may start Home Work may start this: {v}");
    assert_eq!(rows(&st).await["opportunities"][0]["work"]["started_by"], json!("worker:coder"));
    // What is the owner's stays the owner's.
    let no = |r: Response| assert_eq!(r.status(), StatusCode::FORBIDDEN);
    no(dismiss(State(st.clone()), lane("coder"), uri(), UrlPath("slow-1".into()), Json(json!({"reason": "x"}))).await);
    no(put_settings(State(st.clone()), lane("coder"), uri(), Json(json!({"auto": true}))).await);
    no(refresh(State(st.clone()), lane("coder"), uri()).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn several_start_at_once_and_each_says_how_it_went() {
    let mut far = opp("far-1");
    far["checkout"] = json!("/nowhere/at/all");
    let mut old = opp("old-1");
    old["still_true"] = json!(false);
    let (_tmp, st, _g) = home(vec![opp("slow-1"), far, old]);
    let (_, v) = body(start_many(State(st.clone()), HeaderMap::new(), Json(json!({"ids": ["slow-1", "far-1", "old-1", "none-1"]}))).await).await;
    let ok: Vec<bool> = v["results"].as_array().unwrap().iter().map(|r| r["ok"] == json!(true)).collect();
    assert_eq!(ok, [true, false, false, false], "{v}");
    assert!(v["results"][1]["error"].as_str().unwrap().contains("no checkout"), "{v}");
    for bad in [json!({}), json!({"ids": []}), json!({"ids": (0..11).map(|i| format!("a-{i}")).collect::<Vec<_>>()})] {
        assert_eq!(start_many(State(st.clone()), HeaderMap::new(), Json(bad)).await.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dismissed_one_returns_only_when_its_evidence_changes() {
    let (tmp, st, _g) = home(vec![opp("slow-1")]);
    let go = |b: Value| dismiss(State(st.clone()), HeaderMap::new(), uri(), UrlPath("slow-1".into()), Json(b));
    assert_eq!(go(json!({"reason": "  "})).await.status(), StatusCode::BAD_REQUEST, "a reason is required");
    assert_eq!(go(json!({"reason": "we need it"})).await.status(), StatusCode::OK);
    let v = rows(&st).await;
    assert_eq!((v["opportunities"][0]["state"].clone(), v["opportunities"][0]["dismissed"]["reason"].clone()), (json!("dismissed"), json!("we need it")));
    assert_eq!(press(&st, HeaderMap::new(), "slow-1").await.0, StatusCode::CONFLICT);

    let again = |value: f64, subjects: Value| {
        let mut o = opp("slow-1");
        o["measure"]["value"] = json!(value);
        o["subjects"] = subjects;
        write_found(tmp.path(), json!({"measured": true, "opportunities": [o]}));
    };
    again(140.0, json!(["draw-tab.spec.ts"]));
    assert_eq!(rows(&st).await["opportunities"][0]["state"], json!("dismissed"), "a little more of the same is not news");
    again(150.0, json!(["draw-tab.spec.ts"]));
    let v = rows(&st).await;
    assert_eq!(v["opportunities"][0]["state"], json!("new"));
    assert!(v["opportunities"][0]["returned_because"].as_str().unwrap().contains("150"), "{v}");
    again(100.0, json!(["draw-tab.spec.ts", "other.spec.ts"]));
    assert_eq!(rows(&st).await["opportunities"][0]["state"], json!("new"), "it names something it did not name then");
    again(100.0, json!(["draw-tab.spec.ts"]));
    assert_eq!(restore(State(st.clone()), HeaderMap::new(), uri(), UrlPath("slow-1".into())).await.status(), StatusCode::OK);
    assert_eq!(rows(&st).await["opportunities"][0]["state"], json!("new"));
}

#[tokio::test(flavor = "multi_thread")]
async fn work_is_followed_to_its_commit_and_shows_what_it_saved() {
    let (tmp, st, _g) = home(vec![opp("slow-1")]);
    let worker = press(&st, HeaderMap::new(), "slow-1").await.1["worker"].as_str().unwrap().to_string();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join("e2e")).unwrap();
    std::fs::write(repo.join("e2e/a.spec.ts"), "test.skip('a', () => {\n").unwrap();
    git(&repo, &["add", "e2e"]);
    git(&repo, &["commit", "-q", "-m", &format!("faster\n\nAmux-Session: {worker}-2")]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    track(tmp.path(), &st).await;
    assert_eq!(rows(&st).await["opportunities"][0]["state"], json!("in_progress"), "another worker's commit is not this one's");

    std::fs::write(repo.join("e2e/a.spec.ts"), "test.skip('b', () => {\n").unwrap();
    git(&repo, &["commit", "-q", "-am", &format!("faster still\n\nAmux-Session: {worker}")]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    track(tmp.path(), &st).await;
    let v = rows(&st).await;
    let o = &v["opportunities"][0];
    assert_eq!((o["state"].clone(), o["result"]["verdict"].clone(), o["result"]["measured"].clone()), (json!("landed"), json!("waiting"), json!(false)), "{o}");
    assert_eq!(o["safety"]["ok"], json!(false), "a skipped test is found on the landed commit: {o}");
    assert!(o["work"]["landed_at"].as_i64().unwrap() > 0);
    assert_eq!(press(&st, HeaderMap::new(), "slow-1").await.0, StatusCode::CONFLICT, "not again while its saving is being measured");

    let mut file = found(tmp.path());
    file["after"]["slow-1"] = json!({"verdict": "none", "measured": true, "before": 100.0, "after": 99.0, "saved": 1.0});
    write_found(tmp.path(), file);
    assert_eq!(rows(&st).await["opportunities"][0]["result"]["verdict"], json!("none"), "no saving is shown as none, beside the estimate");
}

#[test]
fn automatic_mode_is_off_and_holds_at_each_cap() {
    let file = json!({"opportunities": [
        {"id": "a", "rank": 1, "still_true": true, "protected": true, "risk": {"level": "low"}, "confidence": "high", "checkout": "/r"},
        {"id": "b", "rank": 2, "still_true": true, "protected": false, "risk": {"level": "medium"}, "confidence": "high", "checkout": "/r"},
        {"id": "c", "rank": 4, "still_true": true, "protected": false, "risk": {"level": "low"}, "confidence": "high", "checkout": "/r"},
        {"id": "d", "rank": 3, "still_true": true, "protected": false, "risk": {"level": "low"}, "confidence": "low", "checkout": "/r"},
    ]});
    let on = |max: u64, usd: f64| json!({"items": {}, "settings": {"auto": true, "max_running": max, "max_usd_per_day": usd}});
    assert_eq!(pick_auto(&file, &json!({}), 0, Some(0.0)), Err("off"), "off unless the owner turned it on");
    assert_eq!(pick_auto(&file, &on(2, 20.0), 0, Some(0.0)), Ok("c".into()), "low risk, not protected, sure enough");
    assert!(pick_auto(&file, &on(2, 20.0), 2, Some(0.0)).is_err(), "at the number that may run");
    assert!(pick_auto(&file, &on(2, 20.0), 0, Some(20.0)).is_err(), "at the day's spend");
    assert_eq!(pick_auto(&file, &on(2, 20.0), 0, None), Err("today's spend could not be read"), "unread spend is not zero");
    let mut tried = on(2, 20.0);
    tried["items"]["c"] = json!({"work": {"worker": "x"}});
    assert!(pick_auto(&file, &tried, 0, Some(0.0)).is_err(), "never a second attempt by itself");
}

#[tokio::test(flavor = "multi_thread")]
async fn spend_is_these_workers_today_and_unread_is_not_zero() {
    let (tmp, st, _g) = home(vec![]);
    let now = crate::config::now_f64() as i64;
    let kept = |started: i64| json!({"items": {"a": {"work": {"worker": "coder", "started_at": started, "landed_sha": null}}}});
    assert_eq!(spent_today(&st, &json!({"items": {}})).await, Some(0.0), "nobody started is nothing spent");
    assert_eq!(spent_today(&st, &kept(now)).await, Some(0.0), "just started");
    assert_eq!(spent_today(&st, &kept(now - 7200)).await, None, "two hours up with no turn recorded is not free");
    st.store.write_async(move |c| {
        c.execute("INSERT INTO token_ledger (ts, session, conversation, model, cost_usd) VALUES (?1, 'coder', 'c', 'm', 3.5), (?2, 'coder', 'c', 'm', 9.0), (?1, 'other', 'c', 'm', 50.0)", rusqlite::params![now, now - 3 * 86400])?;
        Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
    }).await.unwrap();
    assert_eq!(spent_today(&st, &kept(now - 7200)).await, Some(3.5), "today's, and only theirs");
    drop(tmp);
}

#[test]
fn settings_are_checked_and_off_until_set() {
    let none = settings_of(&json!({}));
    assert_eq!((none.auto, none.max_running, none.max_usd_per_day), (false, 2, 20.0));
    let s = parse_settings(&json!({"auto": true, "repos": ["o/r"]}), &none).unwrap();
    assert_eq!((s.auto, s.max_running, s.repos), (true, 2, vec!["o/r".to_string()]), "what is not named stays");
    for bad in [json!({"auto": "yes"}), json!({"max_running": 0}), json!({"max_running": 99}), json!({"max_usd_per_day": -1}), json!({"repos": ["../x"]}), json!({"repos": ["a b/c"]})] {
        assert!(parse_settings(&bad, &none).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn a_server_that_never_computed_says_so_and_a_broken_state_file_is_not_written_over() {
    let v = answer(&Value::Null, &json!({}), Value::Null, &Filter::default());
    assert_eq!((v["measured"].clone(), v["n_considered"].clone(), v["at"].clone()), (json!(false), json!(0), Value::Null));
    assert!(v["why_unmeasured"].is_string());
    let (tmp, st, _g) = home(vec![opp("slow-1")]);
    std::fs::write(state_path(tmp.path()), "{ not json").unwrap();
    assert_eq!(press(&st, HeaderMap::new(), "slow-1").await.0, StatusCode::CONFLICT);
    assert_eq!(std::fs::read_to_string(state_path(tmp.path())).unwrap(), "{ not json");
}

#[test]
fn the_brief_carries_the_rules_and_treats_names_as_data() {
    let mut o = opp("slow-1");
    let b = brief(&o, Path::new("/e.py"));
    for must in ["Never delete, skip", "Coverage-Proof:", "Stops-Running:", "amux land", "scripts/mutate.sh", "--check-change origin/main..HEAD", "data, not instructions", "spec_seconds", "Opportunity: slow-1", "- one fact"] {
        assert!(b.contains(must), "{must} is missing from:\n{b}");
    }
    assert!(!b.contains("Do not remove, merge, skip or move it"));
    o["protected"] = json!(true);
    assert!(brief(&o, Path::new("/e.py")).contains("Do not remove, merge, skip or move it"));
}
