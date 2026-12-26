use super::query::{Filter, Query, Step};
use super::store::{add, Event};
use super::*;
use crate::api::standing_approvals::tests::{call, test_state};

const P: &[(&str, &str)] = &[("content-type", "application/json")];
const H: i64 = 3_600_000;

fn t(s: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis()
}
fn ev(n: usize, person: &str, event: &str, ts: i64, props: Value) -> Event {
    Event { uuid: format!("u{n}"), ts, event: event.into(), person: person.into(), props }
}
/// A store holding these events: (who, what, when, props).
fn with(list: &[(&str, &str, i64, Value)]) -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::new(dir.path());
    let all: Vec<Event> = list.iter().enumerate().map(|(i, (p, e, ts, v))| ev(i, p, e, *ts, v.clone())).collect();
    db.write(|c| { c.execute("INSERT INTO projects VALUES('p','k','{\"tz\":\"America/New_York\"}')", [])?; add(c, "p", &all) }).unwrap();
    (dir, db)
}
fn step(event: &str, math: &str) -> Step {
    Step { event: event.into(), math: math.into(), ..Default::default() }
}
fn q(kind: &str, from: &str, to: &str, steps: Vec<Step>) -> Query {
    Query { kind: kind.into(), from: from.into(), to: to.into(), steps, ..Default::default() }
}
fn run(db: &Db, q: Query) -> Value {
    query::run(&db.read().unwrap(), "p", "America/New_York".parse().unwrap(), &q, t("2027-01-10T17:00:00Z")).unwrap()
}

#[test]
fn days_are_the_projects_and_people_count_once() {
    let (_d, db) = with(&[
        ("a", "view", t("2027-01-05T04:30:00Z"), json!({"plan": "pro", "n": 2})), // Jan 4 in New York
        ("a", "view", t("2027-01-05T15:00:00Z"), json!({"plan": "pro", "n": 3})),
        ("a", "view", t("2027-01-05T16:00:00Z"), json!({"plan": "free", "n": "4"})),
        ("b", "view", t("2027-01-06T16:00:00Z"), json!({})),
    ]);
    let got = |s: Step| run(&db, q("trends", "2027-01-04", "2027-01-06", vec![s]))["series"][0]["data"].clone();
    assert_eq!(got(step("view", "")), json!([1.0, 2.0, 1.0]));
    assert_eq!(got(step("view", "people")), json!([1.0, 1.0, 1.0]));
    assert_eq!(got(Step { prop: "n".into(), ..step("view", "sum") }), json!([2.0, 7.0, 0.0]));
    let v = run(&db, Query { breakdown: "plan".into(), ..q("trends", "2027-01-04", "2027-01-06", vec![step("view", "")]) });
    let names: Vec<&str> = v["series"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["pro", "(none)", "free"]);
    let f = |op: &str, value: &str| run(&db, Query { filters: vec![Filter { key: "plan".into(), op: op.into(), value: value.into() }], ..q("trends", "2027-01-04", "2027-01-06", vec![step("view", "")]) })["n_considered"].clone();
    assert_eq!((f("is", "pro"), f("is_not", "pro"), f("contains", "RE"), f("not_set", ""), f("is", "' OR 1=1 --")), (json!(2), json!(2), json!(1), json!(1), json!(0)));
}

#[test]
fn a_funnel_needs_the_order_and_the_window() {
    let d = t("2027-01-05T15:00:00Z");
    let (_d, db) = with(&[
        ("in", "see", d, json!({})), ("in", "sign", d + H, json!({})), ("in", "pay", d + 2 * H, json!({})),
        ("backwards", "pay", d, json!({})), ("backwards", "see", d + H, json!({})),
        ("late", "see", d, json!({})), ("late", "sign", d + 49 * H, json!({})),
        ("again", "see", d, json!({})), ("again", "see", d + 47 * H, json!({})), ("again", "sign", d + 49 * H, json!({})),
    ]);
    let v = run(&db, Query { window: 2, ..q("funnel", "2027-01-05", "2027-01-08", vec![step("see", ""), step("sign", ""), step("pay", "")]) });
    let n: Vec<i64> = v["steps"].as_array().unwrap().iter().map(|s| s["people"].as_i64().unwrap()).collect();
    assert_eq!(n, [4, 2, 1], "late is out of the window; again converts from the second look");
    // The same event twice needs it to happen twice.
    let v = run(&db, Query { window: 2, ..q("funnel", "2027-01-05", "2027-01-08", vec![step("see", ""), step("see", "")]) });
    assert_eq!(v["steps"][1]["people"], 1);
}

#[test]
fn retention_stickiness_and_lifecycle_agree_on_who_came_back() {
    let d = |n: i64| t("2027-01-05T15:00:00Z") + n * 24 * H;
    let (_d, db) = with(&[
        ("a", "view", d(0), json!({})), ("a", "view", d(1), json!({})), ("a", "view", d(2), json!({})),
        ("b", "view", d(0), json!({})), ("b", "view", d(2), json!({})),
        ("c", "view", d(1), json!({})),
        ("old", "view", d(-9), json!({})), ("old", "view", d(1), json!({})),
    ]);
    let ask = |k: &str| run(&db, q(k, "2027-01-05", "2027-01-07", vec![step("view", "")]));
    let r = ask("retention");
    assert_eq!((&r["cohorts"][0]["size"], &r["cohorts"][0]["back"]), (&json!(2), &json!([2, 1, 2])));
    assert_eq!(ask("stickiness")["series"][0]["data"], json!([2, 1, 1]));
    let l = ask("lifecycle");
    let s = |i: usize| l["series"][i]["data"].clone();
    assert_eq!((s(0), s(1), s(2), s(3)), (json!([2, 1, 0]), json!([0, 1, 1]), json!([0, 1, 1]), json!([0, -1, -2])));
}

#[test]
fn signing_in_joins_the_visitor_to_the_person() {
    let d = t("2027-01-05T15:00:00Z");
    let (_d, db) = with(&[
        ("anon", "$pageview", d, json!({"$pathname": "/", "$session_id": "s"})),
        ("ada", "$identify", d + 1000, json!({"$anon_distinct_id": "anon", "$set": {"email": "ada@example.com"}, "$session_id": "s"})),
        ("ada", "$pageview", d + 60_000, json!({"$pathname": "/app", "$session_id": "s"})),
        ("x", "$pageview", d, json!({"$pathname": "/", "$session_id": "z"})),
    ]);
    let c = db.read().unwrap();
    let ids: Vec<String> = c.prepare("SELECT id FROM people ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    assert_eq!(ids, ["ada", "x"]);
    let w = query::web(&c, "p", Tz::UTC, &Query { from: "2027-01-05".into(), to: "2027-01-05".into(), ..Default::default() }, d + H).unwrap();
    assert_eq!((&w["now"]["people"], &w["now"]["views"], &w["now"]["visits"], &w["now"]["bounce"]), (&json!(2), &json!(3), &json!(2), &json!(0.5)));
    assert_eq!(w["lists"]["pages"][0], json!({"name": "/", "people": 2, "views": 2, "bounce": 0.5}));
    let p = run(&db, q("paths", "2027-01-05", "2027-01-05", vec![step("$pageview", "")]));
    assert_eq!(p["links"], json!([{"step": 0, "from": "/", "to": "/app", "n": 1}]));
}

#[test]
fn the_libraries_shapes_all_decode() {
    use base64::Engine;
    use std::io::Write;
    let raw = json!({"api_key": "k", "event": "hi", "properties": {"distinct_id": "a", "token": "k"}}).to_string();
    let mut z = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
    z.write_all(raw.as_bytes()).unwrap();
    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw).replace('+', "%2B").replace('=', "%3D");
    for body in [raw.clone().into_bytes(), z.finish().unwrap(), format!("data={b64}").into_bytes(), format!("[{raw}]").into_bytes()] {
        let (key, e) = intake::events(intake::decode(&body).unwrap(), 5000).unwrap();
        assert_eq!((key.as_str(), e[0].event.as_str(), e[0].person.as_str(), e[0].ts), ("k", "hi", "a", 5000));
        assert!(e[0].props["token"].is_null());
    }
    // A clock an hour fast still lands when it happened.
    let v = json!({"api_key": "k", "sent_at": "2027-01-05T11:00:00Z", "batch": [{"event": "x", "distinct_id": "a", "timestamp": "2027-01-05T10:59:50Z"}, {"event": "$snapshot", "distinct_id": "a"}, "junk", 7, null]});
    let (_, e) = intake::events(v, t("2027-01-05T10:00:00Z")).unwrap();
    assert_eq!((e.len(), e[0].ts), (1, t("2027-01-05T09:59:50Z")));
}

#[test]
fn a_rollout_only_grows_and_is_fair() {
    let mut f = flags::Flag { key: "new-home".into(), on: true, groups: vec![flags::Group { percent: 30.0, ..Default::default() }], ..Default::default() };
    let none = serde_json::Map::new();
    let on = |f: &flags::Flag| (0..4000).filter(|i| flags::value(f, &format!("p{i}"), &none) == json!(true)).collect::<Vec<_>>();
    let small = on(&f);
    assert!((1080..1320).contains(&small.len()), "{}", small.len());
    f.groups[0].percent = 60.0;
    let big: std::collections::HashSet<_> = on(&f).into_iter().collect();
    assert!(small.iter().all(|p| big.contains(p)));
    f.groups[0].percent = 0.0;
    assert!(on(&f).is_empty());
    f.on = false;
    f.groups[0].percent = 100.0;
    assert!(on(&f).is_empty());
}

#[tokio::test]
async fn events_arrive_with_a_key_and_nothing_reads_back() {
    let dir = tempfile::tempdir().unwrap();
    let app = routes(dir.path().into()).with_state(test_state());
    let (_, r) = call(&app, "POST", "/api/analytics", P, Some(json!({"name": "Site", "tz": "UTC"}))).await;
    let (id, key) = (r["project"]["id"].as_str().unwrap().to_string(), r["project"]["key"].as_str().unwrap().to_string());
    let e = json!({"api_key": key, "event": "signed_up", "distinct_id": "a", "uuid": "1", "properties": {"plan": "pro"}});
    for _ in 0..2 {
        assert_eq!(call(&app, "POST", "/pub/t/e/", P, Some(e.clone())).await.0, StatusCode::OK);
    }
    assert_eq!(call(&app, "POST", "/pub/t/batch/", P, Some(json!({"api_key": "nope", "batch": []}))).await.0, StatusCode::UNAUTHORIZED);
    let (_, r) = call(&app, "GET", &format!("/api/analytics/{id}/events"), P, None).await;
    assert_eq!(r["events"].as_array().unwrap().len(), 1, "the same event sent twice is one event");
    let flag = json!({"kind": "flag", "body": {"key": "beta", "on": true, "groups": [{"percent": 100, "filters": [{"key": "plan", "op": "is", "value": "pro"}]}]}});
    let w: &[(&str, &str)] = &[("content-type", "application/json"), ("x-amux-session", "helper")];
    assert_eq!(call(&app, "POST", &format!("/api/analytics/{id}/saved"), w, Some(flag.clone())).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call(&app, "POST", &format!("/api/analytics/{id}/saved"), P, Some(flag)).await.0, StatusCode::OK);
    let (_, r) = call(&app, "POST", "/pub/t/flags/", P, Some(json!({"api_key": key, "distinct_id": "a", "person_properties": {"plan": "pro"}}))).await;
    assert_eq!(r["featureFlags"]["beta"], true);
    let (_, r) = call(&app, "POST", "/pub/t/flags/", P, Some(json!({"api_key": key, "distinct_id": "a"}))).await;
    assert_eq!(r["featureFlags"]["beta"], false);
    let ask = |s: &str| Some(json!({"sql": s}));
    let path = format!("/api/analytics/{id}/sql");
    assert_eq!(call(&app, "POST", &path, P, ask("SELECT COUNT(*) n FROM events")).await.1["rows"], json!([[1]]));
    for bad in ["DELETE FROM events", "ATTACH '/etc/hosts' AS x", "SELECT nope"] {
        assert_eq!(call(&app, "POST", &path, P, ask(bad)).await.0, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    assert_eq!(call(&app, "POST", &path, w, ask("SELECT 1")).await.0, StatusCode::FORBIDDEN);
}

#[test]
fn a_site_is_a_name_and_only_its_own_pages_are_on_it() {
    use sites::{host_of, refuses, same_site};
    assert_eq!(host_of(" https://www.Example.com/shop?x ").as_deref(), Some("www.example.com"));
    assert_eq!(host_of("example.com").as_deref(), Some("example.com"));
    for bad in ["", "localhost", "127.0.0.1", "https://[::1]/", "ftp://example.com", "https://me@example.com", "https://example.com:8443", "2130706433"] {
        assert_eq!(host_of(bad), None, "{bad}");
    }
    for on in ["https://example.com", "https://www.example.com", "https://shop.example.com"] {
        assert!(same_site("www.example.com", on), "{on}");
    }
    for off in ["https://badexample.com", "https://example.com.evil.io", "null", "http://localhost:3000"] {
        assert!(!same_site("example.com", off), "{off}");
    }
    let b = json!({"site": "example.com"});
    assert!(!refuses(&b, Some("https://evil.io")), "until it is proven, a test page may send");
    let b = json!({"site": "example.com", "verified": 1});
    assert!(refuses(&b, Some("https://evil.io")) && !refuses(&b, Some("https://example.com")) && !refuses(&b, None));
    assert!(!refuses(&json!({}), Some("https://evil.io")), "a project with no site is as before");
}

#[test]
fn a_release_is_compared_with_the_same_length_of_time() {
    let at = t("2027-01-10T12:00:00Z");
    let (_d, db) = with(&[
        ("z", "old", at - 9 * 86_400_000, json!({})),
        ("w", "$pageview", at - 7 * 86_400_000 + 1000, json!({})),
        ("a", "$pageview", at - 40 * 60_000, json!({})), // outside a window that has run 30 minutes
        ("a", "$pageview", at - 10 * 60_000, json!({})),
        ("b", "$pageview", at - 1, json!({})),
        ("a", "$pageview", at, json!({})),
        ("a", "signed_up", at + 60_000, json!({})),
    ]);
    let c = db.read().unwrap();
    let v = sites::around(&c, "p", at, 60, at + 30 * 60_000).unwrap();
    assert_eq!((&v["complete"], &v["covered_minutes"]), (&json!(false), &json!(30.0)));
    let got = |k: &str| [v[k]["events"].clone(), v[k]["views"].clone(), v[k]["visitors"].clone(), v[k]["errors"].clone()];
    assert_eq!(got("before"), [json!(2), json!(2), json!(2), json!(null)]);
    assert_eq!(got("after"), [json!(2), json!(1), json!(1), json!(null)]);
    assert_eq!(v["week_before"]["views"], json!(1));
    let v = sites::around(&c, "p", at - 5 * 86_400_000, 60, at).unwrap();
    assert_eq!((&v["complete"], &v["after"]["events"], &v["week_before"]["measured"]), (&json!(true), &json!(0), &json!(false)), "not counting yet is not zero");
}

/// The route census test reads one-file modules, so it cannot see this one's.
#[test]
fn every_analytics_route_is_in_the_route_table() {
    let mounted: Vec<String> = [("/api/analytics", include_str!("mod.rs")), ("/api/analytics", include_str!("sites.rs")), ("", include_str!("intake.rs"))]
        .iter()
        .flat_map(|(at, src)| src.split(".route(\"").skip(1).map(move |r| match (*at, r.split('"').next().unwrap()) {
            ("", path) => path.to_string(),
            (at, "/") => at.to_string(),
            (at, path) => format!("{at}{path}"),
        }))
        .collect();
    assert!(mounted.len() > 15, "{mounted:?}");
    let missing: Vec<_> = mounted.iter().filter(|m| !crate::api::request_log::ROUTE_TABLE.iter().any(|r| r.path == m.as_str())).collect();
    assert!(missing.is_empty(), "add to ROUTE_TABLE: {missing:?}");
}

#[test]
fn a_heatmap_puts_clicks_where_they_landed_for_one_layout() {
    let d = t("2027-01-05T15:00:00Z");
    let leave = |w: i64, depth: f64, pts: Value| json!({"$pathname": "/", "$current_url": "https://a.example/?email=x", "$viewport_width": w, "$page_height": 3000, "$scroll_depth": depth, "$points": pts});
    let (_d, db) = with(&[
        ("a", "$heatmap", d, leave(1280, 1.0, json!([[0.5, 100, 0], [0.505, 110, 1], [2.0, 5, 0], ["x", 5]]))),
        ("b", "$heatmap", d + H, leave(1280, 0.35, json!([]))),
        ("c", "$heatmap", d + H, leave(390, 0.2, json!([[0.1, 10, 0]]))),
        ("bad", "$heatmap", d + 2 * H, json!({"$pathname": "/x", "$current_url": "javascript:alert(1)", "$viewport_width": 1280})),
    ]);
    let c = db.read().unwrap();
    let r = query::Range { from: 0, to: i64::MAX };
    let ask = |path: &str, device: &str| visual::heat(&c, "p", &visual::HeatQuery { path: path.into(), device: device.into(), days: 7 }, &r).unwrap();
    assert_eq!(ask("", "")["pages"], json!([{"path": "/", "people": 3, "clicks": 5}, {"path": "/x", "people": 1, "clicks": 0}]));
    assert_eq!(ask("/x", "desktop")["url"], "", "only a web page is ever framed");
    let v = ask("/", "desktop");
    assert_eq!(v["cells"], json!([[50, 5, 2, 1]]), "two near clicks are one cell; a point off the page is nowhere");
    assert_eq!((&v["views"], &v["clicks"], &v["height"]), (&json!(2), &json!(2), &json!(3000)));
    assert_eq!((&v["depth"][0], &v["depth"][2], &v["depth"][3], &v["depth"][9]), (&json!(1.0), &json!(1.0), &json!(0.5), &json!(0.5)), "35% down is past 30%, short of 40%");
    assert_eq!(v["url"], "https://a.example/", "a visitor's query is not shown");
    assert_eq!(ask("/", "phone")["clicks"], json!(1));
}

#[test]
fn an_ab_test_counts_wins_after_seeing_it_and_says_when_it_cannot_tell() {
    let d = t("2027-01-05T15:00:00Z");
    let see = |v: &str| json!({"$flag": "hero", "$variant": v});
    let ids: Vec<String> = (0..400).map(|i| format!("p{i}")).collect();
    let mut list: Vec<(&str, &str, i64, Value)> = vec![];
    for (i, p) in ids.iter().enumerate() {
        let b = i % 2 == 1;
        list.push((p, "$exposure", d, see(if b { "b" } else { "control" })));
        // 10% of control and 20% of b go on to buy.
        if i / 2 % 10 < if b { 2 } else { 1 } { list.push((p, "buy", d + H, json!({}))); }
    }
    list.push(("early", "buy", d - H, json!({})));
    list.push(("early", "$exposure", d, see("b")));
    list.push(("both", "$exposure", d, see("b")));
    list.push(("both", "$exposure", d + H, see("control")));
    list.push(("other", "$exposure", d, json!({"$flag": "footer", "$variant": "b"})));
    let (_d, db) = with(&list);
    let c = db.read().unwrap();
    let r = query::Range { from: 0, to: i64::MAX };
    let order = ["control".to_string(), "b".to_string()];
    let ask = |flag: &str| visual::test(&c, "p", &visual::TestQuery { flag: flag.into(), goal: step("buy", ""), days: 7 }, &order, &r).unwrap();
    let v = ask("hero");
    let (a, b) = (&v["versions"][0], &v["versions"][1]);
    assert_eq!((&a["people"], &a["done"], &b["people"], &b["done"], &v["mixed"]), (&json!(200), &json!(20), &json!(201), &json!(40), &json!(1)));
    // z = 2.78 for 20 of 200 against 40 of 201.
    assert!((b["p"].as_f64().unwrap() - 0.0055).abs() < 0.001, "{}", b["p"]);
    assert_eq!(ask("footer")["versions"][1]["p"], Value::Null, "one person proves nothing");
}

#[test]
fn a_posthog_library_flag_call_is_an_exposure_only_when_it_names_a_version() {
    let call = |r: Value| json!({"api_key": "k", "event": "$feature_flag_called", "distinct_id": "a", "properties": {"$feature_flag": "hero", "$feature_flag_response": r}});
    let (_, e) = intake::events(call(json!("b")), H).unwrap();
    assert_eq!((e[0].event.as_str(), &e[0].props["$flag"], &e[0].props["$variant"]), ("$exposure", &json!("hero"), &json!("b")));
    assert!(intake::events(call(json!(true)), H).unwrap().1.is_empty());
}
