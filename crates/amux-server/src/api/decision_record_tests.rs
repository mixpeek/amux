use super::*;

fn store() -> (tempfile::TempDir, crate::db::SharedStore) {
    let d = tempfile::tempdir().unwrap();
    let s = std::sync::Arc::new(crate::db::Store::open(&d.path().join("t.db")).unwrap());
    (d, s)
}

async fn sql(s: &crate::db::SharedStore, q: &str) {
    let q = q.to_string();
    s.write_async(move |c| {
        c.execute_batch(&q)?;
        Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
    })
    .await
    .unwrap();
}

/// The record of one item, built the way `capture` builds it, with its own home.
fn put(s: &crate::db::SharedStore, home: &std::path::Path, d: Decided<'_>, given: Option<Content>, review: Value) {
    let row = build(&s.read().unwrap(), home, &d, given, review, None, 2_000.0).unwrap();
    let s = s.clone();
    std::thread::spawn(move || {
        tokio::runtime::Runtime::new().unwrap().block_on(async move {
            s.write_async(move |c| {
                insert(c, &row)?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .await
            .unwrap();
        })
    })
    .join()
    .unwrap();
}

fn by<'a>(item: &'a str, decision: &'a str, by: &'a str, reason: Option<&'a str>) -> Decided<'a> {
    Decided { kind: "outbound", item, decision, by, reason, standing_id: None }
}

fn as_who(actor: &str) -> crate::api::attribution::Who {
    crate::api::attribution::Who {
        principal: crate::api::ledger::Principal { actor: actor.into(), claimed: None, on_behalf_of: None, authority: "t".into() },
        client: None,
    }
}

/// The request's proven identity is the actor; what an endpoint calls itself is
/// not, and a rule stays a rule inside somebody's request.
#[tokio::test]
async fn the_actor_is_the_one_the_request_proved() {
    let (d, s) = store();
    sql(&s, HELD).await;
    let c = s.read().unwrap();
    let made = |who: &'static str, d_: Decided<'static>| {
        let (c, home) = (&c, d.path());
        async move { crate::api::attribution::scope(as_who(who), async { build(c, home, &d_, None, json!({}), None, 9.0).unwrap() }).await }
    };
    let r = made("member:ann@x.io", by("OUT-1", "approved", "owner", None)).await;
    assert_eq!((r.actor.as_str(), r.authority.as_str()), ("member:ann@x.io", "person"));
    let r = made("worker:gtm", by("OUT-1", "approved", "owner", None)).await;
    assert_eq!((r.actor.as_str(), r.authority.as_str()), ("worker:gtm", "worker"), "a worker's request is never the owner's yes");
    let r = made("owner", by("OUT-1", "rejected", "gtm", Some("withdrawn by gtm"))).await;
    assert_eq!((r.actor.as_str(), r.authority.as_str(), r.action.as_str()), ("gtm", "worker", "withdrawn"),
        "a worker taking its own message back is the worker's, whatever credential its request carried");
    let r = made("anonymous", by("OUT-1", "approved", "owner (unproven)", None)).await;
    assert_eq!((r.actor.as_str(), r.authority.as_str()), ("owner (unproven)", "person_unproven"));
    let r = made("worker:gtm", Decided { standing_id: Some(3), ..by("OUT-1", "approved", "owner", None) }).await;
    assert_eq!((r.actor.as_str(), r.authority.as_str()), ("owner", "rule"), "a standing approval answered inside the worker's request");
}

const HELD: &str = "INSERT INTO outbound_requests (id, worker, channel, action, recipient, body, draft_body, context, state, created_at)
    VALUES (1,'gtm','slack','post','#sales','Thursday at 2?','Circle back?','{}','approved',1000),
           (2,'gtm','slack','post','#sales','Key sk-ant-REDACTED','','{}','rejected',1000);
    INSERT INTO token_ledger (ts, session, conversation, model) VALUES (900,'gtm','conv-1','claude-opus-5-6'),(1500,'gtm','conv-2','gpt-6');";

#[tokio::test]
async fn an_edited_approval_keeps_both_texts_who_and_the_model_that_wrote_it() {
    let (d, s) = store();
    sql(&s, HELD).await;
    put(&s, d.path(), by("OUT-1", "approved", "owner", Some("be specific")), None, json!({"shown_ms": 4200}));
    let v = &rows(&s.read().unwrap(), None, None, 10).unwrap()[0];
    assert_eq!((v["action"].as_str(), v["authority"].as_str(), v["workflow"].as_str()), (Some("edited"), Some("person"), Some("outbound/slack/post")));
    assert_eq!((v["proposal"].as_str(), v["final"].as_str()), (Some("Circle back?"), Some("Thursday at 2?")));
    assert_eq!((v["reason"].as_str(), v["review"]["shown_ms"].as_i64()), (Some("be specific"), Some(4200)));
    // The model in use when it was filed, not the one the worker moved to later.
    assert_eq!((v["provider"].as_str(), v["model"].as_str(), v["conversation"].as_str()), (Some("anthropic"), Some("claude-opus-5-6"), Some("conv-1")));
    assert_eq!(v["consent"], "none", "nobody agreed to anything");
}

#[tokio::test]
async fn a_rejection_masks_secrets_and_leaves_no_final_text() {
    let (d, s) = store();
    sql(&s, HELD).await;
    put(&s, d.path(), by("OUT-2", "rejected", "owner", None), None, json!({}));
    let v = &rows(&s.read().unwrap(), None, None, 10).unwrap()[0];
    assert_eq!((v["action"].as_str(), v["final"].as_str()), (Some("rejected"), Some("")));
    assert!(!v["proposal"].as_str().unwrap().contains("abcdefghijklmnopqrstuvwxyz"), "{v}");
}

#[tokio::test]
async fn text_that_could_not_be_read_is_said_so_never_stored_as_empty_words() {
    let (d, s) = store();
    put(&s, d.path(), Decided { kind: "land", ..by("p1", "approved", "owner", None) }, None, json!({}));
    assert_eq!(rows(&s.read().unwrap(), None, None, 10).unwrap()[0]["content_captured"], false);
}

#[test]
fn a_rule_a_clock_and_a_worker_are_never_a_persons_judgment() {
    assert_eq!(authority("owner", "w", None), "person");
    assert_eq!(authority("member:a@x.io", "w", None), "person");
    assert_eq!(authority("owner", "w", Some(3)), "rule", "a standing approval answered, whoever made it");
    assert_eq!(authority("policy", "w", None), "rule");
    assert_eq!(authority("its own time limit", "w", None), "clock");
    assert_eq!(authority("w", "w", None), "worker");
    assert_eq!(authority("owner (unproven)", "w", None), "person_unproven");
    assert_eq!(authority("unidentified", "w", None), "person_unproven");
}

#[tokio::test]
async fn the_same_approval_told_twice_is_one_record_and_its_result_is_joined() {
    let (d, s) = store();
    sql(&s, HELD).await;
    put(&s, d.path(), by("OUT-1", "approved", "owner", None), None, json!({}));
    put(&s, d.path(), by("OUT-1", "approved", "owner", None), None, json!({}));
    assert_eq!(rows(&s.read().unwrap(), None, None, 10).unwrap().len(), 1);
    sql(&s, "UPDATE outbound_requests SET state='sent', result_url='https://x.test/1' WHERE id=1").await;
    let got: (String, String) = s.read().unwrap()
        .query_row("SELECT what, detail FROM decision_outcomes WHERE kind='outbound' AND item_id='OUT-1'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(got, ("sent".into(), "https://x.test/1".into()));
}

fn judged(action: &str, provider: &str, consent: &str, authority: &str) -> Value {
    json!({"id": "d", "workflow": "w", "authority": authority, "action": action, "provider": provider, "consent": consent,
        "content_captured": true, "proposal": "a", "final": "b", "reason": "r", "review": {}, "context": {}})
}

#[test]
fn nothing_leaves_without_consent_a_person_and_the_models_terms() {
    let b = |format: &str, u: &str| ExportBody { workflow: "w".into(), format: format.into(), r#use: u.into(), ..Default::default() };
    let ok = judged("edited", "other", "own", "person");
    assert_eq!(example(&ok, &b("edits", "own"), "own").unwrap()["chosen"], "b");
    assert_eq!(example(&ok, &b("edits", "own"), "none"), Err("no consent in force"), "consent withdrawn since");
    assert_eq!(example(&ok, &b("edits", "shared"), "shared"), Err("decided before consent was given"), "own is not shared");
    assert_eq!(example(&judged("edited", "other", "none", "person"), &b("edits", "own"), "own"), Err("decided before consent was given"));
    let early = ExportBody { include_earlier: true, ..b("edits", "own") };
    assert!(example(&judged("edited", "other", "none", "person"), &early, "own").is_ok(), "the owner chose to include it");
    for who in ["rule", "clock", "worker", "person_unproven"] {
        assert_eq!(example(&judged("approved", "other", "own", who), &b("labels", "own"), "own"), Err("not decided by a proven person"));
    }
    for p in ["anthropic", "openai", "google", ""] {
        assert_eq!(example(&judged("edited", p, "own", "person"), &b("edits", "own"), "own"), Err("text by a model whose terms restrict training"), "{p}");
        let l = example(&judged("edited", p, "own", "person"), &b("labels", "own"), "own").unwrap();
        assert!(l.get("chosen").is_none() && l["label"] == "edited", "a label carries no text to imitate: {l}");
    }
}

#[tokio::test]
async fn a_rule_is_suggested_only_for_an_unbroken_streak() {
    let (_d, s) = store();
    let one = |i: i64, action: &str, to: &str| format!(
        "INSERT INTO decision_records (id, kind, item_id, workflow, worker, action, actor, authority, context, decided_at)
           VALUES ('{to}{i}','outbound','{to}{i}','outbound/slack/post','gtm','{action}','owner','person','{{\"to\":\"{to}\"}}',{i});");
    let mut q: String = (1..=RULE_MIN).map(|i| one(i, "approved", "steady")).collect();
    q += &(1..=RULE_MIN).map(|i| one(i, if i == RULE_MIN - 1 { "edited" } else { "approved" }, "mixed")).collect::<String>();
    sql(&s, &q).await;
    let v = rules_in(&s.read().unwrap()).unwrap();
    let got = v["suggestions"].as_array().unwrap();
    assert_eq!(got.len(), 1, "{v}");
    assert_eq!((got[0]["to"].as_str(), got[0]["suggest"].as_str(), got[0]["streak"].as_i64()), (Some("steady"), Some("allow"), Some(RULE_MIN)));
    assert_eq!(v["measured"], true);
}

#[tokio::test]
async fn readiness_counts_people_and_says_what_is_weak() {
    let (_d, s) = store();
    let q: String = (0..120).map(|i| format!(
        "INSERT INTO decision_records (id, kind, item_id, workflow, action, actor, authority, content_captured, consent, decided_at)
           VALUES ('a{i}','email','a{i}','email/send','approved','owner','{}',1,'{}',{i});",
        if i < 110 { "person" } else { "rule" }, if i < 30 { "own" } else { "none" })).collect();
    sql(&s, &q).await;
    let v = readiness_in(&s.read().unwrap()).unwrap();
    let w = &v["workflows"][0];
    assert_eq!((w["decisions"].as_i64(), w["by_a_person"].as_i64(), w["by_a_rule"].as_i64(), w["consented"].as_i64()), (Some(120), Some(110), Some(10), Some(30)));
    assert_eq!(w["stage"], "enough judged, waiting for consent");
    assert!(w["weak_points"][0].as_str().unwrap().contains("approved unchanged"), "{w}");
    let empty = store();
    assert_eq!(readiness_in(&empty.1.read().unwrap()).unwrap()["n_considered"], 0);
}

#[test]
fn the_review_header_keeps_only_known_numbers_and_flags() {
    let v = parse_review(r#"{"shown_ms":1200,"opened_full":true,"position":-1,"note":"<script>","queue_len":"9"}"#);
    assert_eq!(v, json!({"shown_ms": 1200, "opened_full": true}));
    assert_eq!(parse_review("not json"), json!({}));
}

#[test]
fn deleting_a_decision_removes_only_its_line_from_an_export() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("x").join("e.jsonl");
    write_private(f.parent().unwrap(), &f, "{\"id\":\"a\"}\n{\"id\":\"b\"}\n").unwrap();
    drop_line(&f, "a").unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "{\"id\":\"b\"}\n");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
    drop_line(&d.path().join("gone.jsonl"), "a").unwrap();
}

#[tokio::test]
async fn a_persons_name_is_erased_from_what_they_decided() {
    let (_d, s) = store();
    sql(&s, "INSERT INTO decision_records (id, kind, item_id, workflow, action, actor, authority, decided_at)
        VALUES ('1','email','1','email/send','approved','member:Ann@x.io','person',1),('2','email','2','email/send','approved','member:bo@x.io','person',1);").await;
    s.write_async(|c| {
        assert_eq!(erase_person(c, "ann@x.io", "erased:1")?, 1);
        Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
    }).await.unwrap();
    let n: i64 = s.read().unwrap().query_row("SELECT COUNT(*) FROM decision_records WHERE actor='erased:1'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1);
}
