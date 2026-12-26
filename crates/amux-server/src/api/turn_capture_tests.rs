use super::*;

fn db() -> (tempfile::TempDir, AppState) {
    let d = tempfile::tempdir().unwrap();
    let s = AppState {
        store: Arc::new(crate::db::Store::open(&d.path().join("t.db")).unwrap()),
        started: std::time::Instant::now(),
        build_hash: "b1".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    (d, s)
}

fn start(id: &str, worker: &str, at: f64) -> Start {
    Start { id: id.into(), worker: worker.into(), provider: "claude".into(), model: "m".into(), conversation: "conv-1234".into(), at,
        work_dir: "/w".into(), config: json!({}) }
}

fn taken(at: f64) -> Taken {
    Taken { world: World { id: "w1".into(), files: 1, left_out: 0, bytes_added: 10 }, at, took: 1.0, epoch: 0 }
}

fn sql(s: &AppState, f: impl FnOnce(&Connection) -> rusqlite::Result<()> + Send + 'static) {
    s.store.write(move |c| f(c).map(|()| crate::db::WriteOutcome { applied: true, events: vec![] })).unwrap();
}

#[test]
fn only_a_clean_start_read_in_time_counts_as_restorable_and_every_other_turn_says_why() {
    let (_d, s) = db();
    sql(&s, |c| {
        let root = Path::new("/r");
        open_row(c, &start("good", "a", 1000.0))?;
        set_world(c, "good", root, "captured", Some(&taken(1000.0 + CLOSE_S)), "")?;
        // Another worker, mid-turn in the same checkout.
        open_row(c, &start("shared", "b", 1001.0))?;
        set_world(c, "shared", root, "reused", Some(&taken(1000.0)), "")?;
        // The same worker is spoken to before its turn ended.
        open_row(c, &start("mid", "a", 1002.0))?;
        set_world(c, "mid", root, "captured", Some(&taken(1002.0)), "")?;
        open_row(c, &start("slow", "c", 1000.0))?;
        set_world(c, "slow", root, "captured", Some(&taken(1000.0 + CLOSE_S + 1.0)), "")?;
        open_row(c, &start("cut_off", "d", 1000.0))?;
        Ok(())
    });
    let c = s.store.read().unwrap();
    let v = readiness(&c, 0.0, 0).unwrap();
    assert_eq!((&v["turns"], &v["workers"], &v["restorable"]), (&json!(5), &json!(4), &json!(2)));
    assert_eq!(v["restorable_with_the_checkout_to_itself"], 1);
    assert_eq!(v["not_restorable"], json!({"message sent during a turn": 1, "files read more than 30s from the start": 1,
        "files not read yet, or the server restarted": 1}));
    let end: String = c.query_row("SELECT end_reason FROM turn_captures WHERE id='good'", [], |r| r.get(0)).unwrap();
    assert_eq!(end, "next_message");
    let good = load(&c, "good").unwrap().unwrap();
    assert_eq!((&good["restorable"], &good["why_not"]), (&json!(true), &Value::Null));
    assert_eq!(load(&c, "mid").unwrap().unwrap()["why_not"], "message sent during a turn");
}

#[test]
fn the_conversation_stops_before_the_reply_for_both_transcript_shapes() {
    let claude = [
        r#"{"type":"assistant","timestamp":"2026-12-24T10:00:00Z","n":"an earlier reply"}"#,
        r#"{"type":"user","timestamp":"2026-12-24T10:04:58Z","n":"the message, written just before the event"}"#,
        r#"{"type":"attachment","timestamp":"2026-12-24T10:05:02Z"}"#,
        r#"{"type":"api-request","timestamp":"2026-12-24T10:05:03Z"}"#,
        r#"{"type":"assistant","timestamp":"2026-12-24T10:05:09Z","n":"THE FUTURE"}"#,
    ];
    let codex = [
        r#"{"type":"response_item","timestamp":"2026-12-24T10:00:00Z","payload":{"type":"function_call"}}"#,
        r#"{"type":"response_item","timestamp":"2026-12-24T10:05:01Z","payload":{"type":"message","role":"user"}}"#,
        r#"{"type":"response_item","timestamp":"2026-12-24T10:05:04Z","payload":{"type":"reasoning"}}"#,
    ];
    let at = chrono::DateTime::parse_from_rfc3339("2026-12-24T10:05:00Z").unwrap().timestamp() as f64;
    for (lines, want) in [(&claude[..], 3), (&codex[..], 2)] {
        let mut kept = vec![];
        let r = cut(lines.iter().map(|l| Ok(l.to_string())), at, |l| { kept.push(l.to_string()); Ok(()) }).unwrap();
        assert_eq!((r, kept.len()), ((want, true), want));
        assert!(!kept.iter().any(|l| l.contains("FUTURE")));
    }
    // A turn with no reply yet keeps everything and says it found none.
    assert_eq!(cut(claude[..3].iter().map(|l| Ok(l.to_string())), at, |_| Ok(())).unwrap(), (3, false));
}

#[test]
fn the_cost_of_a_slow_checkout_is_bounded() {
    assert_eq!(gap(14.0, false), 140.0);
    assert_eq!(gap(14.0, true), 420.0);
    assert_eq!((gap(0.1, false), gap(500.0, true)), (5.0, 900.0));
}

/// A slow checkout shares a reading, but not one from before a turn's edits.
#[tokio::test]
async fn a_reading_from_before_the_last_edits_is_never_handed_out() {
    let d = tempfile::tempdir().unwrap();
    let store = || ReplayStore { dir: d.path().join("replay") };
    let root = d.path().join("slow");
    let now = crate::config::now_f64();
    *slot(&root).lock().await = Some(Taken { took: 10.0, epoch: EPOCH.load(Ordering::SeqCst), ..taken(now - 20.0) });
    let (t, reused) = world(&root, store(), now, now - 30.0).await.unwrap().unwrap();
    assert_eq!((t.at, reused), (now - 20.0, true), "nothing was edited since: shared");
    assert!(world(&root, store(), now, now - 5.0).await.unwrap().is_none(), "a turn ended after it was read");
    let (_db, s) = db();
    sql(&s, |c| {
        open_row(c, &start("one", "a", 1000.0))?;
        set_world(c, "one", Path::new("/r"), "captured", Some(&taken(1000.0)), "")?;
        c.execute("UPDATE turn_captures SET ended_at=1010", []).map(drop)
    });
    let c = s.store.read().unwrap();
    assert_eq!(last_change(&c, Path::new("/r"), "b", 1011.0).unwrap(), 1010.0);
    assert_eq!(last_change(&c, Path::new("/other"), "a", 1011.0).unwrap(), 1010.0, "its own last turn, wherever it was");
    assert_eq!((last_change(&c, Path::new("/r"), "b", 1009.0).unwrap(), last_change(&c, Path::new("/other"), "b", 1011.0).unwrap()), (0.0, 0.0));
}

/// The shipped path: events in, a row and files out, opened with no future in
/// it, then forgotten.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn events_make_a_turn_that_can_be_opened_and_forgotten() {
    let (d, s) = db();
    let home = d.path().join("amux");
    let _home = crate::api::settings::test_env::set_home(&home);
    let wt = d.path().join("wt");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::create_dir_all(&wt).unwrap();
    let git = |a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&wt)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"]).args(a).status().unwrap().success());
    git(&["init", "-q"]);
    std::fs::write(wt.join("a"), "before\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "x"]);
    std::fs::write(home.join("sessions/lane.env"), format!("CC_DIR=\"{}\"\n", wt.display())).unwrap();
    std::fs::write(home.join("sessions/quiet.env"), format!("CC_DIR=\"{}\"\nCC_ISOLATED=1\n", wt.display())).unwrap();

    assert_eq!(off_reason("lane"), None);
    assert_eq!(off_reason("quiet"), Some("isolated"));
    std::fs::write(home.join("sessions/quiet.env"), format!("CC_DIR=\"{}\"\nCC_ISOLATED=1\nAMUX_REPLAY_CAPTURE=1\n", wt.display())).unwrap();
    assert_eq!(off_reason("quiet"), Some("isolated"), "no setting captures an isolated worker");
    std::fs::write(home.join("sessions/lane2.env"), "AMUX_REPLAY_CAPTURE=0\n").unwrap();
    assert_eq!(off_reason("lane2"), Some("off"));

    let ev = |e: &str| json!({"event": e, "event_ts": crate::config::now_f64(), "provider": "claude", "session_id": "conv-12345678"});
    on_event(&s, "lane", &ev("UserPromptSubmit"));
    let wait = |q: &'static str| {
        let s = s.clone();
        async move {
            for _ in 0..200 {
                if s.store.read().unwrap().query_row(q, [], |r| r.get::<_, i64>(0)).unwrap() == 1 {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("never true: {q}");
        }
    };
    wait("SELECT COUNT(*) FROM turn_captures WHERE world<>'' AND world_state='captured'").await;
    std::fs::write(wt.join("a"), "after\n").unwrap();
    on_event(&s, "lane", &ev("Stop"));
    // Seconds after the start was read, and the edit is in the end.
    wait("SELECT COUNT(*) FROM turn_captures WHERE end_reason='stop' AND end_world<>'' AND end_world<>world AND end_world_at>=ended_at").await;

    let id: String = s.store.read().unwrap().query_row("SELECT id FROM turn_captures", [], |r| r.get(0)).unwrap();
    let mut owner = HeaderMap::new();
    owner.insert(crate::api::human_proof::OWNER_PROOF_HEADER, "1".parse().unwrap());
    let r = open(State(s.clone()), owner.clone(), AxPath(id.clone())).await;
    let v: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
    let dir = PathBuf::from(v["dir"].as_str().unwrap_or_else(|| panic!("{v}")));
    assert_eq!(std::fs::read_to_string(dir.join("workspace/a")).unwrap(), "before\n");
    assert!(v["conversation"]["missing"].is_string(), "a conversation nobody can find is named, not skipped: {v}");

    let ask = |h: HeaderMap| forget(State(s.clone()), h, Json(Forget { turn: Some(id.clone()), worker: None }));
    assert_eq!(ask(HeaderMap::new()).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(ask(owner).await.status(), StatusCode::OK);
    assert!(!dir.exists());
    let left = walk(&home.join("replay/objects"));
    assert_eq!(left, 0, "a forgotten turn leaves no file behind");
}

fn walk(d: &Path) -> usize {
    std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| if e.path().is_dir() { walk(&e.path()) } else { 1 }).sum()
}
