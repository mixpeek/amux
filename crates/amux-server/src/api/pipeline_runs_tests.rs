use super::*;
use crate::api::settings::test_env;
use crate::runtime_jobs::pipeline_watch;
use axum::http::HeaderValue;
use std::path::Path as FsPath;

fn lane(name: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("x-amux-session", HeaderValue::from_str(name).unwrap());
    h
}

/// What the server marks a request with once its owner bearer was checked.
fn owner() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(crate::api::human_proof::OWNER_PROOF_HEADER, HeaderValue::from_static("1"));
    h
}

fn uri() -> Uri {
    "/api/pipelines/runs".parse().unwrap()
}

/// A home with a bookkeeper working in its own folder, another worker, and an isolated one.
fn home() -> (tempfile::TempDir, AppState, test_env::HomeGuard) {
    let tmp = tempfile::tempdir().unwrap();
    let guard = test_env::set_home(tmp.path());
    let (sessions, desk) = (tmp.path().join("sessions"), tmp.path().join("desk"));
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::create_dir_all(&desk).unwrap();
    for (n, extra) in [("books", ""), ("other", ""), ("alone", "CC_ISOLATED=\"1\"\n")] {
        std::fs::write(sessions.join(format!("{n}.env")), format!("CC_DIR=\"{}\"\n{extra}", desk.display())).unwrap();
    }
    (tmp, crate::api::standing_approvals::tests::test_state(), guard)
}

async fn body(r: Response) -> (StatusCode, Value) {
    let code = r.status();
    let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
    (code, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

async fn set_out(st: &AppState, who: &str, b: Value) -> (StatusCode, Value) {
    body(make(State(st.clone()), lane(who), uri(), Json(b)).await).await
}

async fn yes(st: &AppState, h: HeaderMap, id: &str, b: Value) -> (StatusCode, Value) {
    body(decide(State(st.clone()), h, uri(), Path(id.into()), Json(b)).await).await
}

async fn says(st: &AppState, who: &str, id: &str, b: Value) -> (StatusCode, Value) {
    body(word(State(st.clone()), lane(who), Path(id.into()), Json(b)).await).await
}

async fn look(st: &AppState, home: &FsPath, id: &str) -> Value {
    pipeline_watch::pass(st, home).await;
    body(one(State(st.clone()), HeaderMap::new(), Path(id.into())).await).await.1
}

fn states(v: &Value) -> Vec<&str> {
    v["stages"].as_array().unwrap().iter().map(|s| s["state"].as_str().unwrap()).collect()
}

/// The accountant's month: a workbook, totals that match, an email, a boss who is late, says no once, and
/// whose yes is undone by a change to the workbook.
#[tokio::test(flavor = "multi_thread")]
async fn a_month_end_closes_only_on_evidence_and_on_a_yes_for_this_version() {
    let (tmp, st, _g) = home();
    let desk = tmp.path().join("desk");
    let (code, v) = set_out(&st, "books", json!({"template": "month_end", "title": "Close November", "request": "MSG-1", "stages": [
        {"id": "workbook", "name": "Workbook", "role": "make", "check": {"by": "file", "path": "nov.txt", "has": "TOTAL"}},
        {"id": "totals", "name": "Totals match", "check": {"by": "judge"}},
        {"id": "emailed", "name": "Emailed", "role": "send", "check": {"by": "event", "event": "email.sent", "fields": {"to": "boss@", "worker": "me"}}},
        {"id": "approved", "name": "Approved", "role": "approve", "check": {"by": "approve", "who": "the boss", "of": "workbook"}},
        {"id": "closed", "name": "Closed", "role": "result", "check": {"by": "file", "path": "posted"}}]})).await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    assert_eq!(v["stages"][1]["check"], json!({"by": "command", "run": "./tie-out.sh"}), "the template's own check stands, whatever easier one was asked for");
    let id = v["id"].as_str().unwrap().to_string();

    // Its own word closes nothing it did not judge.
    let (code, v) = says(&st, "books", &id, json!({"stage": "workbook", "kind": "passed"})).await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert!(v["error"].as_str().unwrap().contains("a worker's word does not close it"), "{v}");

    std::fs::write(desk.join("nov.txt"), "rent 900").unwrap();
    assert_eq!(look(&st, tmp.path(), &id).await["at"], 0, "the file is there and lacks what was asked for");
    std::fs::write(desk.join("tie-out.sh"), "grep -q 'rent 1000' nov.txt || { echo 'rent is 100 short of the bank'; exit 1; }").unwrap();
    std::process::Command::new("chmod").arg("+x").arg(desk.join("tie-out.sh")).status().unwrap();
    std::fs::write(desk.join("nov.txt"), "rent 900 TOTAL").unwrap();
    let v = look(&st, tmp.path(), &id).await;
    assert_eq!((v["at"].clone(), v["stages"][1]["say"].clone()), (json!(1), json!("rent is 100 short of the bank")), "it says what does not match: {v}");
    assert_eq!(v["needs_worker"], true);
    let s = summary_of("books");
    assert_eq!((s["n"].clone(), s["steps"].as_array().unwrap().len(), s["id"].clone()), (json!(1), 5, json!(id)), "the status reads the same record: {s}");

    // The worker corrects it, and the totals are checked again by themselves.
    std::fs::write(desk.join("nov.txt"), "rent 1000 TOTAL v1").unwrap();
    let v = look(&st, tmp.path(), &id).await;
    assert_eq!((v["at"].clone(), &states(&v)[..2]), (json!(2), &["passed", "passed"][..]), "at once, whatever pause the check was in: {v}");
    let ledger_mail = |to: &str, who: &str, idem: &str| {
        let (to, who, idem) = (to.to_string(), who.to_string(), idem.to_string());
        let st = st.clone();
        async move { crate::api::session_verbs::emit_event_store(&st.store, &who, "email.sent", Some(json!({"to": to})), Some(idem), "amux").await }
    };
    ledger_mail("someone@else.example", "books", "m1").await;
    ledger_mail("boss@acme.example", "other", "m2").await;
    assert_eq!(look(&st, tmp.path(), &id).await["at"], 2, "another worker's email, or one to someone else, is not this one");
    ledger_mail("Boss@acme.example", "books", "m3").await;
    let v = look(&st, tmp.path(), &id).await;
    assert_eq!((v["at"].clone(), v["health"].clone(), v["text"].clone()), (json!(3), json!("waiting_on"), json!("Approved, waiting for the owner")), "who says yes is part of a required check: a worker naming someone else changes nothing");
    assert_eq!(v["needs_worker"], false, "nothing for the worker while the boss is late");

    // Only a person answers, and a no comes back to the worker.
    assert_eq!(yes(&st, lane("books"), &id, json!({"stage": "approved", "yes": true})).await.0, StatusCode::FORBIDDEN);
    assert_eq!(says(&st, "books", &id, json!({"stage": "approved", "kind": "passed"})).await.0, StatusCode::CONFLICT);
    let (_, v) = yes(&st, owner(), &id, json!({"stage": "approved", "yes": false, "say": "where is the parking income?"})).await;
    assert_eq!((v["health"].clone(), v["text"].clone(), v["needs_worker"].clone()), (json!("failed"), json!("Approved failed: where is the parking income?"), json!(true)));

    // The new workbook goes round again. An email from before it does not count for it.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    std::fs::write(desk.join("nov.txt"), "rent 1000 parking 40 TOTAL v2").unwrap();
    let v = look(&st, tmp.path(), &id).await;
    let version = v["stages"][0]["version"].as_str().unwrap().to_string();
    assert_eq!(states(&v), ["passed", "passed", "ready", "todo", "todo"], "{v}");
    ledger_mail("boss@acme.example", "books", "m4").await;
    assert_eq!(look(&st, tmp.path(), &id).await["at"], 3);
    let (code, v) = yes(&st, owner(), &id, json!({"stage": "approved", "yes": true, "version": "an-old-one"})).await;
    assert_eq!(code, StatusCode::CONFLICT, "a page that is out of date cannot approve what its reader never saw: {v}");
    assert_eq!(yes(&st, owner(), &id, json!({"stage": "approved", "yes": true, "version": version})).await.0, StatusCode::OK);

    // Changed after the yes.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    std::fs::write(desk.join("nov.txt"), "rent 1000 parking 41 TOTAL v3 longer").unwrap();
    let v = look(&st, tmp.path(), &id).await;
    assert_eq!(states(&v), ["passed", "passed", "ready", "todo", "todo"], "the yes was for the earlier one: {v}");
    let version = v["stages"][0]["version"].as_str().unwrap().to_string();
    ledger_mail("boss@acme.example", "books", "m5").await;
    look(&st, tmp.path(), &id).await;
    yes(&st, owner(), &id, json!({"stage": "approved", "yes": true, "version": version})).await;
    std::fs::write(desk.join("posted"), "ok").unwrap();
    let v = look(&st, tmp.path(), &id).await;
    assert_eq!((v["done"].clone(), v["closed_why"].clone(), v["text"].clone()), (json!(true), json!("done"), json!("All done")), "{v}");
    assert_eq!(summary_of("books"), Value::Null, "nothing is open");
    let (n, fin) = st.store.read_async(|c| Ok((c.query_row("SELECT COUNT(*) FROM session_events WHERE type='pipeline.finished'", [], |r| r.get::<_, i64>(0))?, finished_at(c, "books")?))).await.unwrap();
    assert_eq!(n, 1, "one finish is told, once");
    assert!(fin.is_some(), "a scratch worker with this record may close");
}

fn git(dir: &FsPath, at: i64, args: &[&str]) -> String {
    let when = format!("@{at} +0000");
    let o = std::process::Command::new("git").arg("-C").arg(dir).args(["-c", "user.email=t@t.invalid", "-c", "user.name=t", "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"])
        .args(args).env("GIT_AUTHOR_DATE", &when).env("GIT_COMMITTER_DATE", &when).output().unwrap();
    assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// A change to amux itself: commit, a gate that says no, one that says yes, main, live.
#[tokio::test(flavor = "multi_thread")]
async fn a_code_change_is_followed_from_its_commit_to_live() {
    let (tmp, st, _g) = home();
    let repo = tmp.path().join("desk/repo");
    std::fs::create_dir_all(&repo).unwrap();
    let t = now();
    git(&repo, t - 500, &["init", "-q", "-b", "main"]);
    git(&repo, t - 500, &["commit", "-q", "--allow-empty", "-m", "base"]);
    git(&repo, t - 500, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let (_, v) = set_out(&st, "books", json!({"template": "code", "title": "Fix the button"})).await;
    let id = v["id"].as_str().unwrap().to_string();
    let v = look(&st, tmp.path(), &id).await;
    assert_eq!((v["at"].clone(), v["needs_worker"].clone()), (json!(0), json!(false)));

    git(&repo, t + 5, &["commit", "-q", "--allow-empty", "-m", "fix(ui): the button\n\nAmux-Session: books"]);
    git(&repo, t + 5, &["commit", "-q", "--allow-empty", "-m", "someone else's\n\nAmux-Session: bookshop"]);
    let v = look(&st, tmp.path(), &id).await;
    assert_eq!(states(&v), ["passed", "ready", "ready", "todo", "todo", "todo"], "checks and review can start together: {v}");
    assert_eq!(v["stages"][0]["ended_at"], json!(t + 5), "when it was committed, by git's clock");

    let receipts = tmp.path().join("land-gate/receipts");
    std::fs::create_dir_all(&receipts).unwrap();
    let receipt = |name: &str, at: i64, pass: bool, blocked: Value, review: &str| {
        std::fs::write(receipts.join(format!("{name}.json")), json!({"patch_id": name, "head": "abc", "lane": "books", "at": at, "secs": 60, "pass": pass,
            "verdict": if pass { "land_gate_pass" } else { "land_gate_fail" }, "blocked_by": blocked, "legs": {"review": {"verdict": review, "secs": 5}}}).to_string()).unwrap();
    };
    receipt("p1", t + 60, false, json!(["push_hooks"]), "review_pass");
    let known = crate::api::pipelines_data::read_receipts(tmp.path(), 14).unwrap();
    assert_eq!((known.len(), known[0].worker.as_str(), known[0].at), (1, "books", t + 60), "the receipt reads as the gate writes it");
    let v = look(&st, tmp.path(), &id).await;
    assert_eq!(states(&v)[1..3], ["failed", "passed"], "{v}");
    assert!(v["stages"][1]["say"].as_str().unwrap().contains("push_hooks"), "{v}");
    assert_eq!(v["needs_worker"], true);
    receipt("p2", t + 120, true, json!([]), "review_pass");
    let v = look(&st, tmp.path(), &id).await;
    assert_eq!((states(&v)[1], v["stages"][1]["attempt"].clone()), ("passed", json!(2)), "the second try is its own: {v}");
    git(&repo, t + 5, &["update-ref", "refs/remotes/origin/main", "HEAD~1"]);
    let v = look(&st, tmp.path(), &id).await;
    assert_eq!(states(&v)[..4], ["passed"; 4], "{v}");
    let head = git(&repo, t, &["rev-parse", "HEAD"]);
    std::fs::write(tmp.path().join("deploy-latency.jsonl"), format!("{{\"sha\": \"{head}\", \"at\": {}, \"from_push_s\": 9, \"kind\": \"prebuilt\"}}\n", t + 300)).unwrap();
    let v = look(&st, tmp.path(), &id).await;
    assert_eq!((v["at"].clone(), v["stages"][4]["ended_at"].clone()), (json!(5), json!(t + 300)), "live when the builder swapped it in: {v}");
    let (code, v) = says(&st, "books", &id, json!({"stage": "seen", "kind": "passed", "say": "clicked it on a phone"})).await;
    assert_eq!((code, v["done"].clone(), v["stages"][5]["judged"].clone()), (StatusCode::OK, json!(true), json!(true)), "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_speaks_for_its_own_work_and_a_repeat_is_heard_once() {
    let (_tmp, st, _g) = home();
    let (_, v) = set_out(&st, "books", json!({"template": "answer", "title": "What was rent?"})).await;
    let id = v["id"].as_str().unwrap().to_string();
    for (who, b) in [("other", json!({"stage": "answer", "kind": "passed"})), ("books", json!({"stage": "answer", "kind": "unmeasured"}))] {
        assert_eq!(says(&st, who, &id, b).await.0, StatusCode::FORBIDDEN, "{who}");
    }
    let patch = |h: HeaderMap, b: Value| { let (st, id) = (st.clone(), id.clone()); async move { body(change(State(st), h, uri(), Path(id), Json(b)).await).await } };
    assert_eq!(patch(lane("other"), json!({"stop": "no"})).await.0, StatusCode::FORBIDDEN);
    assert_eq!(patch(lane("books"), json!({"stop": "done"})).await.0, StatusCode::UNPROCESSABLE_ENTITY, "done is not a word anyone can say");
    let (code, v) = patch(lane("books"), json!({"why": "they want it checked", "stages": [
        {"id": "answer", "name": "Answer", "check": {"by": "judge"}}, {"id": "ok", "name": "Owner reads it", "check": {"by": "approve", "who": "the owner"}}]})).await;
    assert_eq!((code, v["version"].clone()), (StatusCode::OK, json!(2)), "{v}");
    let said = json!({"stage": "answer", "kind": "passed", "id": "one"});
    assert_eq!(says(&st, "books", &id, said.clone()).await.0, StatusCode::OK);
    assert_eq!(says(&st, "books", &id, said).await.0, StatusCode::OK, "its own retry");
    let n = st.store.read_async(|c| Ok(c.query_row("SELECT COUNT(*) FROM session_events WHERE type='pipeline.stage.passed'", [], |r| r.get::<_, i64>(0))?)).await.unwrap();
    assert_eq!(n, 1);
    assert_eq!(patch(lane("books"), json!({"stages": [{"id": "ok", "name": "Owner reads it", "check": {"by": "approve", "who": "the owner"}}]})).await.0, StatusCode::CONFLICT, "a passed stage stays");

    let hidden = body(one(State(st.clone()), lane("alone"), Path(id.clone())).await).await;
    assert_eq!(hidden.0, StatusCode::NOT_FOUND, "an isolated worker sees its own work only");
    let (_, all) = body(list(State(st.clone()), lane("other"), Query(HashMap::new())).await).await;
    assert_eq!((all["measured"].clone(), all["runs"].as_array().unwrap().len()), (json!(true), 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_to_look_now_it_looks_now_and_only_for_who_may_ask() {
    let (tmp, st, _g) = home();
    let ready = tmp.path().join("ready");
    let (_, v) = set_out(&st, "books", json!({"title": "x", "stages": [{"id": "a", "name": "A", "check": {"by": "command", "run": format!("test -f '{}'", ready.display())}}]})).await;
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(look(&st, tmp.path(), &id).await["done"], false);
    std::fs::write(&ready, "").unwrap();
    assert_eq!(look(&st, tmp.path(), &id).await["done"], false, "it was just asked, so the ordinary pass leaves it a moment");
    let ask = |who: &str| { let (st, h, id) = (st.clone(), lane(who), id.clone()); async move { body(check(State(st), h, uri(), Path(id)).await).await } };
    assert_eq!(ask("other").await.0, StatusCode::FORBIDDEN);
    assert_eq!(ask("books").await.1["done"], true, "somebody knew it had changed");
    assert_eq!(ask("books").await.0, StatusCode::OK, "asking again about finished work is harmless");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_leaves_its_name_off_is_nobody() {
    let (_tmp, st, _g) = home();
    let plan = json!({"title": "x", "stages": [{"id": "ok", "name": "OK", "check": {"by": "approve", "who": "the owner"}}]});
    let (_, v) = set_out(&st, "books", plan.clone()).await;
    let id = v["id"].as_str().unwrap().to_string();
    // This server has no owner credential at all, where anybody without a header used to be the owner.
    assert!(st.auth_token.is_none());
    for h in [HeaderMap::new(), lane("books")] {
        assert_eq!(yes(&st, h, &id, json!({"stage": "ok", "yes": true})).await.0, StatusCode::FORBIDDEN);
    }
    let mut b = plan;
    b["worker"] = json!("other");
    assert_eq!(body(make(State(st.clone()), HeaderMap::new(), uri(), Json(b.clone())).await).await.0, StatusCode::FORBIDDEN, "nor sets work out for another");
    assert_eq!(body(change(State(st.clone()), HeaderMap::new(), uri(), Path(id.clone()), Json(json!({"stop": "x"}))).await).await.0, StatusCode::FORBIDDEN, "nor ends it");
    assert_eq!(body(make(State(st.clone()), owner(), uri(), Json(b)).await).await.0, StatusCode::CREATED);
    let (code, v) = yes(&st, owner(), &id, json!({"stage": "ok", "yes": true})).await;
    assert_eq!((code, v["done"].as_bool()), (StatusCode::OK, Some(true)));
    assert!(v["stages"][0]["who"] == crate::api::auth::OWNER_TOKEN_ACTOR, "the record names what was proven: {v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_that_cannot_work_is_refused_in_words() {
    let (_tmp, st, _g) = home();
    for (b, want) in [
        (json!({"template": "nope"}), "there is no template nope"),
        (json!({"title": "x"}), "send stages, or name a template"),
        (json!({"title": "x", "stages": [{"id": "a", "name": "A", "check": {"by": "magic"}}]}), "the stages do not read"),
        (json!({"title": "x", "stages": [{"id": "a", "name": "A", "needs": ["b"], "check": {"by": "judge"}}]}), "needs b, which is not a stage before it"),
    ] {
        let (code, v) = set_out(&st, "books", b).await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(v["error"].as_str().unwrap().contains(want), "{want}: {v}");
    }
    let (_, v) = set_out(&st, "books", json!({"template": "code", "stages": [{"id": "write", "name": "Write", "check": {"by": "runner"}}]})).await;
    assert_eq!(v["put_back"], json!(["Checks", "Review", "On main", "Live"]), "what a change must pass goes back in, and the worker is told: {v}");
}

#[test]
fn every_template_is_a_plan_that_works() {
    let all: Map<String, Value> = serde_json::from_str(TEMPLATES).unwrap();
    for kind in all.keys() {
        let p = template(kind).unwrap_or_else(|| panic!("{kind} does not read"));
        assert!(p.problems().is_empty(), "{kind}: {:?}", p.problems());
        assert!(plan_from(&json!({"template": kind})).unwrap().2.is_empty(), "{kind} already has what it requires");
    }
}

#[test]
fn an_event_is_matched_by_every_field_named() {
    let f = |v: &[(&str, &str)]| v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
    let d = json!({"from": "Ruth <ruth@acme.example>", "n": 3});
    let m = |x: &[(&str, &str)]| pipeline_watch::matches(&d, "books", "books", &f(x));
    assert!(m(&[]) && m(&[("from", "RUTH@acme.example")]) && m(&[("n", "3"), ("worker", "me")]));
    assert!(!m(&[("from", "sam@")]) && !m(&[("subject", "")]) && !m(&[("worker", "other")]), "a field that is not there is not a match");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_begins_a_pipeline_by_itself_and_never_a_second() {
    let (tmp, st, _g) = home();
    // Its checkout is outside its own folder, as a land worktree is.
    let repo = tmp.path().join("elsewhere");
    std::fs::create_dir_all(&repo).unwrap();
    let t = now();
    git(&repo, t - 500, &["init", "-q", "-b", "main"]);
    git(&repo, t - 500, &["commit", "-q", "--allow-empty", "-m", "base"]);
    git(&repo, t - 500, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&repo, t, &["commit", "-q", "--allow-empty", "-m", "fix(ui): the button\n\nAmux-Session: books"]);
    let dir = repo.to_string_lossy().to_string();
    from_commit(&st, "books", &dir, "fix(ui): the button", &[9]).await;
    from_commit(&st, "books", &dir, "fix(ui): and its colour", &[]).await;
    let runs = |who: &str| { let (st, q) = (st.clone(), HashMap::from([("worker".to_string(), who.to_string())])); async move { body(list(State(st), HeaderMap::new(), Query(q)).await).await.1 } };
    let v = runs("books").await;
    assert_eq!(v["runs"].as_array().unwrap().len(), 1, "one for the work, whatever the number of commits: {v}");
    let r = &v["runs"][0];
    assert_eq!((r["title"].clone(), r["request"].clone(), r["kind"].clone()), (json!("fix(ui): the button"), json!("MSG-9"), json!("auto")));
    assert_eq!(r["stages"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap()).collect::<Vec<_>>(), ["write", "checks", "review", "land"], "this server does not deploy that repository");
    let id = r["id"].as_str().unwrap().to_string();
    assert_eq!(look(&st, tmp.path(), &id).await["stages"][0]["state"], "passed", "the commit is seen where it was made");
    git(&repo, t, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    assert_eq!(look(&st, tmp.path(), &id).await["done"], true, "and it ends by itself on main");
    let told = st.store.read_async(|c| Ok(c.query_row("SELECT COUNT(*) FROM session_events WHERE type='pipeline.told'", [], |r| r.get::<_, i64>(0))?)).await.unwrap();
    assert_eq!(told, 0, "the land and the deploy already tell the worker");

    // Work it set out itself is left alone, and a change that was dropped closes.
    set_out(&st, "other", json!({"template": "answer", "title": "q"})).await;
    from_commit(&st, "other", &dir, "x", &[]).await;
    assert_eq!(runs("other").await["runs"].as_array().unwrap().len(), 1);
    from_commit(&st, "books", &dir, "later dropped", &[]).await;
    let mut run = st.store.read_async(|c| Ok(open_runs(c)?)).await.unwrap().into_iter().find(|r| r.worker == "books").unwrap();
    close_quiet(&st.store, &run, 3).await;
    run.began -= 4 * 86_400;
    assert_eq!(st.store.read_async(|c| Ok(open_runs(c)?.len())).await.unwrap(), 2, "a new one stays");
    close_quiet(&st.store, &run, 3).await;
    assert_eq!(st.store.read_async(|c| Ok(open_runs(c)?.len())).await.unwrap(), 1);
}
