use super::*;

fn state(store: &SharedStore) -> AppState {
    AppState {
        store: store.clone(),
        started: Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    }
}

fn store() -> (SharedStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Arc::new(crate::db::Store::open(&dir.path().join("ops.db")).unwrap()), dir)
}

/// Fails with Retry until attempt `ok_at`; `final` fails for good; `hang` never ends.
pub(super) fn run_test(ctx: Ctx) -> Work {
    Box::pin(async move {
        if ctx.params["hang"] == true {
            std::future::pending::<()>().await;
        }
        if ctx.params["panic"] == true {
            panic!("a bug in the work");
        }
        if ctx.params["final"] == true {
            return Err(Fail::Final("no such thing".into()));
        }
        ctx.progress(Some(1), Some(2), "half").await;
        if ctx.attempt < ctx.params["ok_at"].as_i64().unwrap_or(1) {
            return Err(Fail::Retry(format!("busy {}", ctx.attempt)));
        }
        Ok(json!({"attempt": ctx.attempt}))
    })
}

fn spec(key: &str, params: Value) -> Spec<'_> {
    Spec { kind: "test.op", key, title: format!("Test {key}"), open: "", params }
}

async fn until(st: &AppState, id: &str, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..500 {
        let op = read(&st.store.read().unwrap(), id).unwrap().unwrap();
        if ok(&op) {
            return op;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{what} did not happen in 10 s");
}

fn id_of(op: &Value) -> String {
    op["id"].as_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_passing_failure_is_retried_and_a_final_one_is_not() {
    let (store, _d) = store();
    let st = state(&store);
    let (op, joined) = start(&st, spec("a", json!({"ok_at": 3}))).await.unwrap();
    assert!(!joined);
    let op = until(&st, &id_of(&op), "the end", |o| !is_live(o)).await;
    assert_eq!((&op["phase"], &op["attempt"], &op["error"]), (&json!("applied"), &json!(3), &Value::Null), "{op}");

    let (op, _) = start(&st, spec("b", json!({"ok_at": 99}))).await.unwrap();
    let op = until(&st, &id_of(&op), "the end", |o| !is_live(o)).await;
    assert_eq!((&op["phase"], &op["attempt"], &op["error"]), (&json!("failed"), &json!(3), &json!("busy 3")), "{op}");

    for p in ["final", "panic"] {
        let (op, _) = start(&st, spec(p, json!({p: true}))).await.unwrap();
        let op = until(&st, &id_of(&op), "the end", |o| !is_live(o)).await;
        assert_eq!((&op["phase"], &op["attempt"], &op["can_retry"]), (&json!("failed"), &json!(1), &json!(true)), "{op}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_work_asked_for_twice_is_one_operation_and_cancel_ends_it() {
    let (store, _d) = store();
    let st = state(&store);
    let (one, _) = start(&st, spec("same", json!({"hang": true}))).await.unwrap();
    let (two, joined) = start(&st, spec("same", json!({"hang": true}))).await.unwrap();
    assert!(joined && one["id"] == two["id"]);
    let id = id_of(&one);
    until(&st, &id, "running", |o| o["phase"] == "running").await;
    let r = act(State(st.clone()), HeaderMap::new(), Path((id.clone(), "cancel".into()))).await;
    assert_eq!(r.status(), StatusCode::OK);
    let op = until(&st, &id, "the end", |o| !is_live(o)).await;
    assert_eq!(op["phase"], "cancelled");
    // The key is free again.
    let (three, joined) = start(&st, spec("same", json!({}))).await.unwrap();
    assert!(!joined && three["id"] != one["id"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_restart_each_kind_does_what_it_says() {
    let (store, _d) = store();
    let put = |id: &'static str, kind: &'static str| {
        store.write(move |c| {
            c.execute("INSERT INTO _amux_ops (id,kind,key,title,phase,attempt,max_attempts,actor,created_at,updated_at) VALUES (?1,?2,?1,?1,'running',1,3,'owner',1,1)", [id, kind])?;
            Ok(WriteOutcome { applied: false, events: vec![] })
        }).unwrap();
    };
    put("again", "test.op");
    put("box", "box.up");
    put("run", "notebook.run");
    let st = state(&store);
    assert_eq!(recover(&st).await.unwrap(), (1, 2));
    let op = until(&st, "again", "the end", |o| !is_live(o)).await;
    assert_eq!((&op["phase"], &op["max_attempts"]), (&json!("applied"), &json!(4)), "the cut earned one more try");
    let c = store.read().unwrap();
    let bx = read(&c, "box").unwrap().unwrap();
    assert_eq!((&bx["phase"], &bx["error"]), (&json!("failed"), &json!(CUT_OFF)), "a box is never made twice by itself");
    assert_eq!(read(&c, "run").unwrap().unwrap()["phase"], "cancelled", "its own job reports again");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reported_job_has_one_row_and_its_end_settles_the_press() {
    let (store, _d) = store();
    let st = state(&store);
    store.write(|c| {
        c.execute("INSERT INTO _amux_interactions (id,command_kind,method,path,actor,target_kind,target_id,phase,created_at,updated_at) VALUES ('int_1','k','POST','/p','owner','x','y','running',1,1)", [])?;
        Ok(WriteOutcome { applied: false, events: vec![] })
    }).unwrap();
    let say = |now| interactions::CURRENT.scope("int_1".into(), report_soon(&st.store, "notebook.run", "n.mdai", "Run n", "", now));
    say(Now::Running { done: Some(1), total: Some(3), note: "x" }).await;
    say(Now::Running { done: Some(2), total: Some(3), note: "y" }).await;
    say(Now::Failed("no model")).await;
    let c = store.read().unwrap();
    let rows = latest(&c, "notebook.run").unwrap();
    let n: i64 = c.query_row("SELECT COUNT(*) FROM _amux_ops", [], |r| r.get(0)).unwrap();
    assert_eq!((n, &rows["n.mdai"]["phase"], &rows["n.mdai"]["can_retry"]), (1, &json!("failed"), &json!(false)));
    let phase: String = c.query_row("SELECT phase FROM _amux_interactions WHERE id='int_1'", [], |r| r.get(0)).unwrap();
    assert_eq!(phase, "failed");
}

#[test]
fn backoff_grows_and_is_bounded() {
    let s: Vec<u64> = (1..=6).map(|n| backoff(n, 0.0).as_secs()).collect();
    assert_eq!(s, [5, 20, 80, 300, 300, 300]);
    assert!(backoff(9, 1.0) <= Duration::from_secs(360));
}

#[test]
fn a_kind_that_may_cost_money_twice_never_runs_twice_by_itself() {
    let up = kind("box.up").unwrap();
    assert_eq!((up.attempts, up.restart), (1, Restart::Fail));
    let mut ids: Vec<_> = KINDS.iter().map(|k| k.id).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), KINDS.len());
}
