use super::*;
use crate::api::ledger::{append, Event};

fn db() -> Connection {
    crate::db::migrate::test_memdb()
}
const T: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NOW: i64 = 1_798_000_000_000;

fn step(c: &Connection, id: &str, (span, up): (&str, &str), who: &str, action: &str, decision: &str, at: i64) {
    append(c, &Event {
        event_id: id.into(), ts_ms: NOW + at, kind: "interaction".into(), actor: who.into(), authority: Some("worker_token".into()), action: Some(action.into()),
        resource: Some("board:X-1".into()), decision: Some(decision.into()), trace_id: Some(T.into()), span_id: Some(span.into()),
        parent_span_id: (!up.is_empty()).then(|| up.into()), ..Default::default()
    });
}
fn draw(f: &Forest, open: &[&str], to: &str, problems: bool, v: &Viewer) -> Value {
    let open: Vec<String> = open.iter().map(|s| s.to_string()).collect();
    visible(f, &Look { open: &open, to, problems }, v)
}
fn keys(g: &Value) -> Vec<String> {
    g["nodes"].as_array().unwrap().iter().map(|n| n["key"].as_str().unwrap().to_string()).collect()
}
fn kind<'a>(g: &'a Value, k: &str) -> Option<&'a Value> {
    g["nodes"].as_array().unwrap().iter().find(|n| n["kind"] == k)
}

/// A root, 500 alike steps under it, one of them with a stopped step below.
fn wide() -> (Connection, Forest) {
    let c = db();
    step(&c, "root", ("r", ""), "worker:a", "POST /api/board", "allowed", 0);
    for i in 0..500 {
        step(&c, &format!("k{i}"), (&format!("s{i}"), "r"), "worker:a", "PATCH /api/board/X-1", "allowed", 1 + i);
    }
    step(&c, "bad", ("b", "s321"), "worker:b", "DELETE /api/board/X-1", "refused", 900);
    let f = forest(&c, &[T.to_string()], &[], None).unwrap();
    (c, f)
}

#[test]
fn a_big_trace_arrives_folded_and_opens_a_page_at_a_time() {
    let (_c, f) = wide();
    let g = draw(&f, &[], "", false, &Viewer::all());
    assert_eq!(g["nodes"].as_array().unwrap().len(), 2, "the root and one counted group: {g:#}");
    let group = kind(&g, "group").unwrap();
    assert_eq!((group["n"].as_i64(), group["stopped"].as_i64()), (Some(500), Some(1)), "a closed group says something inside it was stopped");
    let k = group["key"].as_str().unwrap();
    let once = draw(&f, &[k], "", false, &Viewer::all());
    assert!((PAGE + 3..PAGE + 10).contains(&once["nodes"].as_array().unwrap().len()), "one page, not 500");
    let twice = draw(&f, &[k, k], "", false, &Viewer::all());
    assert!(twice["nodes"].as_array().unwrap().len() > 2 * PAGE);
    assert_eq!(kind(&twice, "more").unwrap()["n"], 500 - 2 * PAGE);
}

#[test]
fn asking_for_problems_or_for_one_step_opens_the_way_to_it() {
    let (_c, f) = wide();
    for g in [draw(&f, &[], "", true, &Viewer::all()), draw(&f, &[], "bad", false, &Viewer::all())] {
        let k = keys(&g);
        assert!(["root", "k321", "bad"].iter().all(|x| k.contains(&x.to_string())), "{k:?}");
        assert!(k.len() < 8, "and nothing else is opened: {k:?}");
    }
}

#[test]
fn every_drawn_node_has_a_drawn_parent() {
    let (_c, f) = wide();
    let g = draw(&f, &[], "bad", true, &Viewer::all());
    let k = keys(&g);
    assert_eq!(k.iter().collect::<HashSet<_>>().len(), k.len(), "no key twice");
    for n in g["nodes"].as_array().unwrap() {
        assert!(n["parent"].as_str().is_none_or(|p| k.contains(&p.to_string())), "{n}");
    }
}

#[test]
fn spans_that_name_each_other_do_not_hang_the_walk() {
    let c = db();
    step(&c, "x", ("1", "2"), "worker:a", "POST /api/board", "allowed", 0);
    step(&c, "y", ("2", "1"), "worker:a", "POST /api/board", "allowed", 1);
    let f = forest(&c, &[T.to_string()], &[], None).unwrap();
    assert_eq!(keys(&draw(&f, &[], "", false, &Viewer::all())).len(), 2);
}

#[test]
fn chains_about_one_item_join_in_time_order_and_say_so() {
    let c = db();
    let mk = |id: &str, trace: &str, at| Event { event_id: id.into(), ts_ms: NOW + at, kind: "decision".into(), actor: "owner".into(), authority: Some("owner_credential".into()),
        action: Some("outbound.approved".into()), resource: Some("item:outbound:OUT-1".into()), decision: Some("approved".into()), trace_id: Some(trace.into()), ..Default::default() };
    append(&c, &mk("one", &"1".repeat(32), 0));
    append(&c, &mk("two", &"2".repeat(32), 10));
    let direct = words::rows(&c, "seq > 0 ORDER BY seq", &[]).unwrap();
    let f = forest(&c, &["1".repeat(32), "2".repeat(32)], &direct, None).unwrap();
    let g = draw(&f, &[], "", false, &Viewer::all());
    let two = g["nodes"].as_array().unwrap().iter().find(|n| n["key"] == "two").unwrap();
    assert_eq!((two["parent"].as_str(), two["link"].as_str(), two["path"].as_bool()), (Some("one"), Some("then"), Some(true)));
}

#[test]
fn a_narrow_reader_gets_no_name_id_or_words_of_others() {
    let (_c, f) = wide();
    let v = Viewer { only: Some(["worker:a".to_string()].into()), text: true };
    let g = draw(&f, &[], "bad", false, &v);
    let bad = g["nodes"].as_array().unwrap().iter().find(|n| n["hidden"] == true).expect("kept in its place");
    assert!(bad["event"].is_null() && bad["who"].is_null() && bad["authority"].is_null());
    assert!(!lines(&f, "", &v).0.contains("deleted"), "and the model is never given it");
}

#[test]
fn an_answers_citations_are_read_and_a_made_up_one_is_dropped() {
    assert_eq!(cited("It was stopped [2]. Then [step 3, 1] and [99] and [see docs] and [2].", 3), vec![2, 3, 1]);
}

#[test]
fn the_model_gets_the_step_asked_about_first_when_not_all_fit() {
    let (_c, mut f) = wide();
    f.nodes.iter_mut().for_each(|n| n.text = format!("{} {}", n.text, "x".repeat(400)));
    let (text, k, left) = lines(&f, "bad", &Viewer::all());
    assert!(left > 0 && text.len() <= STEPS_BUDGET, "{left} {}", text.len());
    assert!(["bad", "k321", "root"].iter().all(|x| k.iter().any(|(key, _)| key == x)), "the step and the way to it are in");
}
