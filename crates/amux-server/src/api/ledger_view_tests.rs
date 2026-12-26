use super::*;
use crate::api::ledger::{append, Event};

fn store() -> (tempfile::TempDir, crate::db::SharedStore) {
    let d = tempfile::tempdir().unwrap();
    let s = std::sync::Arc::new(crate::db::Store::open(&d.path().join("t.db")).unwrap());
    (d, s)
}

async fn put(s: &crate::db::SharedStore, evs: Vec<Event>) {
    s.write_async(move |c| {
        evs.iter().for_each(|e| append(c, e));
        Ok(WriteOutcome { applied: false, events: vec![] })
    })
    .await
    .unwrap();
}

fn ev(id: &str, at: i64, actor: &str, authority: &str, action: &str, decision: &str) -> Event {
    Event { event_id: id.into(), ts_ms: at, kind: "interaction".into(), actor: actor.into(), authority: Some(authority.into()), action: Some(action.into()),
        resource: Some("board:board".into()), decision: Some(decision.into()), ..Default::default() }
}
fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
fn only(w: &str) -> Viewer {
    Viewer { only: Some([w.to_string()].into()), text: true }
}

#[tokio::test]
async fn the_first_screen_counts_each_row_once_however_often_the_job_runs() {
    let (d, s) = store();
    let t = now() - 1000;
    put(&s, vec![ev("1", t, "worker:a", "worker_token", "POST /api/board", "allowed")]).await;
    let job = crate::runtime_jobs::ledger_rollup::tick;
    job(&s).await.unwrap();
    job(&s).await.unwrap();
    put(&s, vec![
        ev("2", t, "owner", "owner_credential", "POST /api/board", "allowed"),
        ev("3", t, "anonymous", "none", "POST /api/board", "refused"),
        ev("4", t, "worker:a", "worker_token", "POST /api/git/staged-guard", "allowed"),
    ]).await;
    job(&s).await.unwrap();
    job(&s).await.unwrap();
    let c = s.read().unwrap();
    let v = overview(&c, d.path(), t - 1000, now(), &Viewer::all()).unwrap();
    assert_eq!((v["actions"].as_i64(), v["checks"].as_i64()), (Some(3), Some(1)), "{v:#}");
    assert_eq!(v["attributed"], json!({"proven": 2, "named": 0, "nobody": 1}));
    assert_eq!((v["workers_active"].as_i64(), v["people_active"].as_i64()), (Some(1), Some(1)));
    assert_eq!((v["stopped_total"].as_i64(), v["totals"]["complete"].as_bool()), (Some(1), Some(true)), "{v:#}");
    let mine = overview(&c, d.path(), t - 1000, now(), &only("worker:a")).unwrap();
    assert_eq!((mine["actions"].as_i64(), mine["stopped_total"].as_i64()), (Some(1), Some(0)), "a narrow grant sees its own numbers");
}

/// scripts/ledger-rejoin.py copies older rows in under the counted ones, moves
/// those to the end and says so with a last row.
#[tokio::test]
async fn a_rejoined_ledger_is_counted_again_from_its_rows() {
    let (_d, s) = store();
    let t = now() - 1000;
    let job = crate::runtime_jobs::ledger_rollup::tick;
    let n = || s.read().unwrap().query_row("SELECT COALESCE(SUM(n), 0) FROM _amux_ledger_rollup", [], |r| r.get::<_, i64>(0)).unwrap();
    put(&s, vec![ev("a", t, "worker:a", "worker_token", "POST /api/board", "allowed"), ev("b", t, "worker:a", "worker_token", "POST /api/board", "allowed")]).await;
    job(&s).await.unwrap();
    job(&s).await.unwrap();
    assert_eq!(n(), 2);
    // The same rows again under new numbers, as the counter sees a moved row.
    let mut end = ev("rejoin:x", t, "owner", "owner_credential", "ledger.rejoin", "allowed");
    end.kind = "ledger.rejoined".into();
    put(&s, vec![ev("a2", t, "worker:a", "worker_token", "POST /api/board", "allowed"), end]).await;
    job(&s).await.unwrap();
    assert_eq!(n(), 0, "the old totals are gone, and nothing was added to them");
    for _ in 0..3 {
        job(&s).await.unwrap();
    }
    assert_eq!(n(), 4, "every row is counted once");
}

#[tokio::test]
async fn before_anything_is_counted_the_screen_says_so() {
    let (d, s) = store();
    let v = overview(&s.read().unwrap(), d.path(), 0, now(), &Viewer::all()).unwrap();
    assert_eq!(v["measured"], false);
    assert!(v["why_unmeasured"].is_string());
}

#[tokio::test]
async fn events_page_without_losing_or_repeating_a_row() {
    let (d, s) = store();
    let t = now() - 100_000;
    // Five to a millisecond, so a page edge falls inside one.
    put(&s, (0..57).map(|i| ev(&format!("e{i}"), t + i / 5, if i % 2 == 0 { "worker:a" } else { "worker:b" }, "worker_token", "POST /api/board", "allowed")).collect()).await;
    let c = s.read().unwrap();
    let mut q = EventsQ { limit: Some(10), ..Default::default() };
    let mut got = vec![];
    for _ in 0..20 {
        let v = events(&c, d.path(), &q, &Viewer::all()).unwrap();
        got.extend(v["events"].as_array().unwrap().iter().map(|e| e["id"].as_str().unwrap().to_string()));
        match v["next_before"].as_i64() {
            Some(b) => q.before = Some(b),
            None => break,
        }
    }
    let set: BTreeSet<_> = got.iter().collect();
    assert_eq!((got.len(), set.len()), (57, 57));
    let a = events(&c, d.path(), &EventsQ { who: Some("a".into()), limit: Some(500), ..Default::default() }, &Viewer::all()).unwrap();
    assert_eq!(a["events"].as_array().unwrap().len(), 29);
    let b = events(&c, d.path(), &EventsQ { limit: Some(500), ..Default::default() }, &only("worker:b")).unwrap();
    assert_eq!(b["events"].as_array().unwrap().len(), 28, "a reader gets only the workers they were given");
}

#[tokio::test]
async fn one_action_shows_its_proof_and_is_refused_to_the_wrong_reader() {
    let (_d, s) = store();
    put(&s, vec![ev("x", now(), "worker:a", "worker_token", "POST /api/board", "allowed")]).await;
    let c = s.read().unwrap();
    let e = event(&c, "x", &Viewer::all()).unwrap().unwrap();
    assert_eq!((e["proof"]["matches"].as_bool(), e["proof"]["sealed"].as_bool()), (Some(true), Some(true)));
    assert_eq!(e["event"]["authority"], "The worker's own credential");
    assert!(event(&c, "x", &only("worker:b")).unwrap().is_none());
}

#[test]
fn a_request_naming_a_worker_sees_that_worker_and_no_text() {
    let mut h = HeaderMap::new();
    h.insert("x-amux-session", "gtm".parse().unwrap());
    let v = Viewer::of(&h).unwrap();
    assert!(v.sees("worker:gtm") && !v.sees("worker:other") && !v.text);
}

#[test]
fn an_image_outside_the_screenshots_folder_is_never_served() {
    let c = crate::db::migrate::test_memdb();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("browser-screenshots")).unwrap();
    let (good, bad) = (home.path().join("browser-screenshots/a.jpg"), home.path().join("server.env"));
    for (id, p) in [(1, &good), (2, &bad)] {
        std::fs::write(p, "x").unwrap();
        c.execute("INSERT INTO session_events (id, ts, session, type, data) VALUES (?1, 1.0, 'a', 'browser.action', ?2)",
            params![id, json!({"screenshot": p.to_string_lossy()}).to_string()]).unwrap();
    }
    assert!(image_path(&c, home.path(), 1, &Viewer::all()).unwrap().is_some());
    assert!(image_path(&c, home.path(), 2, &Viewer::all()).unwrap().is_none());
    assert!(image_path(&c, home.path(), 1, &only("worker:b")).unwrap().is_none());
}

/// The message columns arrive with the first send, so a new workspace has none.
#[test]
fn a_step_opens_before_the_first_message_and_shows_the_message_after_it() {
    let c = crate::db::migrate::test_memdb();
    let mut e = ev("x", now(), "worker:a", "worker_token", "POST /api/board", "allowed");
    (e.trace_id, e.span_id, e.parent_span_id) = (Some("a".repeat(32)), Some("2".repeat(16)), Some("1".repeat(16)));
    append(&c, &e);
    assert!(event(&c, "x", &Viewer::all()).unwrap().unwrap()["asked"].is_null());
    crate::api::session_verbs::ensure_fleet_tables(&c).unwrap();
    c.execute("INSERT INTO cmd_history (text, type, session, ts, source_kind, source_ref, trace_id, span_id) VALUES ('do it','user','a',1,'owner','',?1,?2)", ["a".repeat(32), "1".repeat(16)]).unwrap();
    let asked = event(&c, "x", &Viewer::all()).unwrap().unwrap()["asked"].clone();
    assert_eq!((asked["from"].as_str(), asked["message"]["text"].as_str()), (Some("owner"), Some("do it")), "{asked:#}");
}
