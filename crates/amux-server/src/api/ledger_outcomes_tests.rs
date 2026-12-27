use super::*;
use crate::api::ledger::{append, Event};

fn db() -> Connection {
    crate::db::migrate::test_memdb()
}
const T: i64 = 1_798_000_000_000;

fn ev(id: &str, at: i64, kind: &str, (actor, authority): (&str, &str), action: &str, resource: &str, decision: &str) -> Event {
    Event {
        event_id: id.into(), ts_ms: at, kind: kind.into(), actor: actor.into(), authority: Some(authority.into()), action: Some(action.into()),
        resource: Some(resource.into()), decision: Some(decision.into()), ..Default::default()
    }
}

fn outbound_row(c: &Connection) {
    c.execute(
        "INSERT INTO outbound_requests (id, worker, channel, action, recipient, body, draft_body, state, created_at, decided_at, decided_by, done_at)
         VALUES (54, 'gtm', 'hackernews', 'reply', 'SMAAART', 'final words', 'first words', 'sent', ?1, ?2, 'owner-token', ?3)",
        params![T / 1000, T / 1000 + 3600, T / 1000 + 3800],
    )
    .unwrap();
}

/// The whole path the brief asks for: a request, the worker's ask, the owner's
/// approval, and the send, each with who and on what authority.
#[test]
fn a_story_walks_from_what_asked_for_it_to_what_went_out() {
    let c = db();
    outbound_row(&c);
    let t = "a".repeat(32);
    crate::api::session_verbs::ensure_fleet_tables(&c).unwrap();
    c.execute(
        "INSERT INTO cmd_history (text, type, session, ts, source_kind, source_ref, trace_id, span_id) VALUES ('answer them on HN','user','gtm',?1,'owner','',?2,'1111111111111111')",
        params![T - 60_000, t],
    )
    .unwrap();
    let mut ask = ev("ask", T + 100, "interaction", ("worker:gtm", "worker_token"), "POST /api/outbound/OUT-54/edit", "environment:OUT-54", "allowed");
    (ask.trace_id, ask.span_id, ask.parent_span_id) = (Some(t), Some("2".repeat(16)), Some("1".repeat(16)));
    append(&c, &ask);
    append(&c, &ev("yes", T + 3_600_000, "decision", ("owner", "owner_credential"), "outbound.approved", "item:outbound:OUT-54", "approved"));
    append(&c, &ev("sent", T + 3_800_000, "decision", ("worker:gtm", "worker_token"), "outbound.sent", "item:outbound:OUT-54", "sent"));
    let home = tempfile::tempdir().unwrap();
    let o = find(&c, home.path(), "outbound:OUT-54").unwrap().expect("the outcome exists");
    let s = story(&c, &o, &|_| true, true).unwrap();
    let got: Vec<(String, String)> = s["steps"].as_array().unwrap().iter().map(|x| (x["who"].as_str().unwrap().into(), x["what"].as_str().unwrap().into())).collect();
    assert_eq!(got, vec![
        ("owner".into(), "asked gtm: \"answer them on HN\"".into()),
        ("worker:gtm".into(), "edited the outside message OUT-54".into()),
        ("owner".into(), "approved an outside message (OUT-54)".into()),
        ("worker:gtm".to_string(), "sent an outside message (OUT-54)".to_string()),
    ], "{s:#}");
    assert_eq!(s["gaps"], json!([]), "everything was found and proven");
    assert_eq!(s["outcome"]["signoff"]["by"], "person");
    assert_eq!(s["waited_for_person_ms"], 3_600_000);
    assert_eq!((s["content"][0]["before"].as_str(), s["content"][0]["after"].as_str()), (Some("first words"), Some("final words")));
}

#[test]
fn what_is_missing_is_said() {
    let c = db();
    outbound_row(&c);
    let o = find(&c, Path::new("/nowhere"), "outbound:OUT-54").unwrap().unwrap();
    let s = story(&c, &o, &|_| true, true).unwrap();
    let gaps = s["gaps"].to_string();
    assert!(gaps.contains("does not show what asked for this") && gaps.contains("without proof"), "{gaps}");
    assert_eq!(s["steps"].as_array().unwrap().len(), 3, "asked, approved, sent, from the item itself: {s:#}");
}

#[test]
fn a_step_outside_the_readers_access_keeps_its_place_and_loses_its_details() {
    let c = db();
    outbound_row(&c);
    append(&c, &ev("peer", T + 5_000, "interaction", ("worker:secret-lane", "worker_token"), "POST /api/outbound/OUT-54/edit", "environment:OUT-54", "allowed"));
    let o = find(&c, Path::new("/nowhere"), "outbound:OUT-54").unwrap().unwrap();
    let s = story(&c, &o, &|w| w == "worker:gtm", true).unwrap();
    assert!(!s["steps"].to_string().contains("secret-lane") && !s["contributors"].to_string().contains("secret-lane"), "{s:#}");
    assert_eq!(s["steps"].as_array().unwrap().iter().filter(|x| x["hidden"] == true).count(), 1);
}

#[test]
fn a_standing_approval_is_a_rule_and_no_decision_is_no_one() {
    let c = db();
    let o = Outcome { kind: "email", id: "x".into(), standing: Some(7), state: "done", ..Default::default() };
    assert_eq!(signoff(&c, &o)["by"], "rule");
    let o = Outcome { kind: "email", id: "x".into(), state: "done", ..Default::default() };
    assert_eq!(signoff(&c, &o)["by"], "none");
}

/// An approval card and the email it approved were two outcomes, the card with no owner.
#[test]
fn a_question_to_a_person_is_not_an_outcome_and_still_opens_with_who_asked() {
    let c = db();
    for (id, session, kind, asked, creator) in [
        ("A-1", None, "decision", Some("gtm"), "approval-cards"),
        ("A-2", None, "decision", None, "harness:scheduler"),
        ("A-3", None, "task", None, "helper"),
        ("A-4", Some("gtm"), "decision", None, "gtm"),
    ] {
        c.execute("INSERT INTO issues (id, title, status, session, type, requested_by, creator, created, updated, closed_at) VALUES (?1,'t','done',?2,?3,?4,?5,?6,?6,?6)",
            params![id, session, kind, asked, creator, T / 1000]).unwrap();
    }
    let (got, unread) = list(&c, Path::new("/nowhere"), T - 1000, T + 1000, "task");
    let mut ids: Vec<_> = got.iter().map(|o| (o.id.as_str(), o.who.as_str())).collect();
    ids.sort();
    assert_eq!((ids, unread.len()), (vec![("A-3", "worker:helper"), ("A-4", "worker:gtm")], 0));
    let who = |id: &str| find(&c, Path::new("/nowhere"), id).unwrap().unwrap().who;
    assert_eq!((who("task:A-1").as_str(), who("task:A-2").as_str()), ("worker:gtm", "system:scheduler"));
}

#[test]
fn a_post_is_named_by_its_words_and_its_service() {
    let draft = r#"{"platform":"linkedin","account":"amux","file":"/m/a.mp4","files":[],"caption":"Hello there","title":null}"#;
    assert_eq!(post_text(draft), ("Hello there".into(), "Hello there\n\nFile: /m/a.mp4".into()));
    assert_eq!(post_text("plain words").0, "plain words");
    let names: Vec<_> = ["linkedin", "youtube", "imessage", "somewhere"].iter().map(|c| channel_name(c)).collect();
    assert_eq!(names, ["LinkedIn", "YouTube", "iMessage", "Somewhere"]);
}

#[test]
fn waiting_lists_old_items_and_leaves_out_expired_ones() {
    let c = db();
    let now = crate::config::now_f64();
    for (id, filed, expires) in [("old", now - 9e6, None), ("dead", now - 9e6, Some(now - 5.0))] {
        c.execute("INSERT INTO _amux_approval_cards (approval_ref, kind, item_id, requester, filed_at, expires_at) VALUES ('grant:' || ?1, 'grant', ?1, 'gtm', ?2, ?3)",
            params![id, filed, expires]).unwrap();
    }
    let w = waiting(&c).unwrap();
    assert_eq!(w.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(), vec!["old"]);
    assert_eq!(w[0].who, "worker:gtm");
}

/// A create cannot name the task it is about to make, and a journal line cannot
/// prove who wrote it. The revision both keep ties them, and nothing else does.
#[test]
fn a_tasks_story_starts_with_who_created_it_and_each_move_opens_its_record() {
    let c = db();
    c.execute(
        "INSERT INTO issues (id, title, status, session, created, updated, closed_at) VALUES ('W-1','Write it','done','w',?1,?2,?2)",
        params![T / 1000, T / 1000 + 60],
    )
    .unwrap();
    for (rev, at, kind) in [(7, 0, r#"{"kind":"created"}"#), (8, 30_000, r#"{"kind":"status_changed","from":"todo","to":"doing"}"#), (9, 60_000, r#"{"kind":"status_changed","from":"doing","to":"done"}"#)] {
        let at = chrono::DateTime::from_timestamp_millis(T + at).unwrap().to_rfc3339();
        c.execute("INSERT INTO _amux_state_events (rev, entity_type, entity_id, mutation, at, actor) VALUES (?1,'task','W-1',?2,?3,'w')", params![rev, kind, at]).unwrap();
    }
    // Two creates in the same second; only the revision says which made this task.
    for (id, at, act, res, rev) in [
        ("int_other", 90, "POST /api/board", "board:board", 6),
        ("int_made", 100, "POST /api/board", "board:board", 7),
        ("int_done", 60_100, "PATCH /api/board/W-1", "board:W-1", 9),
    ] {
        c.execute(
            "INSERT INTO _amux_interactions (id, command_kind, method, path, actor, target_kind, target_id, phase, acknowledgement, created_at, updated_at)
             VALUES (?1,'k','m','p','','board','x','applied',?2,1,1)",
            params![id, json!({"global_rev": rev}).to_string()],
        )
        .unwrap();
        let mut e = ev(&format!("int:{id}:1"), T + at, "interaction", ("worker:w", "worker_token"), act, res, "allowed");
        e.source_id = Some(format!("{id}:1"));
        append(&c, &e);
    }
    let o = find(&c, Path::new("/nowhere"), "task:W-1").unwrap().expect("a finished task is an outcome");
    let s = story(&c, &o, &|_| true, true).unwrap();
    let got: Vec<_> = s["steps"].as_array().unwrap().iter().map(|x| (x["what"].as_str().unwrap(), x["event"].as_str(), x["trust"].as_str().unwrap())).collect();
    assert_eq!(got, vec![
        ("created a task", Some("int:int_made:1"), "proven"),
        ("moved the task from todo to doing", None, "named"),
        ("moved the task from doing to done", Some("int:int_done:1"), "proven"),
    ], "{s:#}");
    assert!(touched(&c, &o).unwrap().0.iter().any(|r| r.event_id == "int:int_made:1"), "the graph starts there too");
}
