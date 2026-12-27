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
#[test]
fn sql_asked_of_one_site_reads_that_site() {
    let (_d, db) = with(&[("ada", "$pageview", 1, json!({}))]);
    db.write(|c| { c.execute("INSERT INTO projects VALUES('it''s','k2','{}')", [])?; add(c, "it's", &[ev(8, "bob", "$pageview", 2, json!({})), ev(9, "cy", "$pageview", 3, json!({}))]) }).unwrap();
    let n = |p: &str, sql: &str| db.read_one(p).unwrap().query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!((n("p", "SELECT COUNT(*) FROM events"), n("it's", "SELECT COUNT(*) FROM events")), (1, 2));
    assert_eq!((n("p", "SELECT COUNT(*) FROM people"), n("p", "SELECT COUNT(*) FROM projects")), (1, 1));
    assert_eq!(n("p", "SELECT COUNT(*) FROM main.events"), 3, "every site, when that is what was asked");
    assert!(db.read_one("p").unwrap().execute("DELETE FROM main.events", []).is_err());
}
#[tokio::test]
async fn a_crawler_is_not_recorded() {
    let (_d, db) = with(&[]);
    db.write(|c| c.execute("UPDATE projects SET body='{\"replay\":100}'", [])).unwrap();
    let send = |session: &str, ua: &str| {
        let mut h = axum::http::HeaderMap::new();
        h.insert("user-agent", ua.parse().unwrap());
        let body = json!({"api_key": "k", "session": session, "tab": "t", "seq": 0, "distinct_id": "ada", "url": "/", "events": [{"timestamp": 1}]});
        super::replay::intake(axum::Extension(db.clone()), h, body.to_string().into())
    };
    assert!(send("bot", "Mozilla/5.0 HeadlessChrome/159.0").await.status().is_success(), "it is told nothing");
    assert!(send("person", "Mozilla/5.0 Chrome/159.0").await.status().is_success());
    let kept: Vec<String> = db.read().unwrap().prepare("SELECT session FROM replays").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    assert_eq!(kept, ["person"]);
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

/// The three ways visits, their length and bounce were off against PostHog on the same
/// week of events (evals/analytics-parity).
#[test]
fn a_visit_saw_a_page_and_lasts_as_long_as_anything_it_sent() {
    let d = t("2027-01-05T15:00:00Z");
    let page = |s: &str| json!({"$pathname": "/", "$session_id": s});
    let (_d, db) = with(&[
        // Opened before midnight, left today: counted on the day it began.
        ("late", "$pageview", t("2027-01-04T23:59:00Z"), page("late")),
        ("late", "$pageleave", t("2027-01-05T00:05:00Z"), page("late")),
        // One page, then an event of the site's own 60 seconds in.
        ("reader", "$pageview", d, page("reader")),
        ("reader", "video_watched", d + 60_000, page("reader")),
        // One page and a click after two seconds: not a bounce.
        ("clicker", "$pageview", d, page("clicker")),
        ("clicker", "$autocapture", d + 2_000, page("clicker")),
        ("gone", "$pageview", d, page("gone")),
        ("gone", "$pageleave", d + 2_000, page("gone")),
    ]);
    let w = query::web(&db.read().unwrap(), "p", Tz::UTC, &Query { from: "2027-01-05".into(), to: "2027-01-05".into(), ..Default::default() }, d + H).unwrap();
    assert_eq!((&w["now"]["visits"], &w["before"]["visits"]), (&json!(3), &json!(1)));
    assert!((w["now"]["seconds"].as_f64().unwrap() - 64.0 / 3.0).abs() < 1e-9, "{}", w["now"]);
    assert!((w["now"]["bounce"].as_f64().unwrap() - 1.0 / 3.0).abs() < 1e-9, "{}", w["now"]);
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
    let on = |f: &flags::Flag| (0..4000).filter(|i| flags::value(f, &format!("p{i}"), &none, &|_| false) == json!(true)).collect::<Vec<_>>();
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
    // A worker runs a flag, and what it changed for visitors is written down with its name.
    assert_eq!(call(&app, "POST", &format!("/api/analytics/{id}/saved"), w, Some(flag)).await.0, StatusCode::OK);
    let (_, r) = call(&app, "GET", &format!("/api/analytics/{id}/saved?kind=note"), P, None).await;
    assert_eq!((&r["saved"][0]["body"]["text"], &r["saved"][0]["body"]["by"]), (&json!("flag beta on"), &json!("helper")));
    // What destroys data stays with a person.
    assert_eq!(call(&app, "DELETE", &format!("/api/analytics/{id}"), w, None).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call(&app, "PATCH", &format!("/api/analytics/{id}"), w, Some(json!({"keep_days": 1}))).await.0, StatusCode::FORBIDDEN);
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
    assert_eq!(call(&app, "POST", &path, w, ask("SELECT 1 n")).await.1["rows"], json!([[1]]));
}

/// Security, 2026-12-27: a person turned a release's flag off and the next look turned it on again.
#[tokio::test]
async fn a_flag_a_person_changes_during_a_release_stays_theirs() {
    let dir = tempfile::tempdir().unwrap();
    let app = routes(dir.path().into()).with_state(test_state());
    let (_, r) = call(&app, "POST", "/api/analytics", P, Some(json!({"name": "Site", "tz": "UTC"}))).await;
    let id = r["project"]["id"].as_str().unwrap().to_string();
    let off = json!({"key": "hero", "on": false, "groups": [{"percent": 10, "filters": []}], "pipeline": "run-9"});
    let (_, r) = call(&app, "POST", &format!("/api/analytics/{id}/saved"), P, Some(json!({"kind": "flag", "body": off}))).await;
    assert!(r["body"]["pipeline"].is_null(), "a request cannot say which release has a flag");
    let at = format!("/api/analytics/{id}/saved/{}", r["id"].as_str().unwrap());
    let db = Db::new(dir.path());
    let share = |run: &str| db.write(|c| share_flag(c, "Site", "hero", 10, run)).unwrap();
    assert!(share("run-1").is_ok() && share("run-1").is_ok());
    let mut body = off;
    body["pipeline"] = json!("run-1");
    for _ in 0..2 {
        assert_eq!(call(&app, "PUT", &at, P, Some(json!({"kind": "flag", "body": body}))).await.0, StatusCode::OK);
        assert!(share("run-1").unwrap_err().contains("changed by hand"), "off is an answer, on every later try too");
    }
    assert!(share("run-2").is_ok(), "another release may still use a flag that is off");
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
    let order = [("control".to_string(), 50.0), ("b".to_string(), 50.0)];
    let ask = |flag: &str| visual::test(&c, "p", &visual::TestQuery { flag: flag.into(), goal: step("buy", ""), more: vec![step("buy", "total")], days: 7, ..Default::default() }, &order, &r).unwrap();
    let v = ask("hero");
    let (a, b) = (&v["versions"][0], &v["versions"][1]);
    assert_eq!((&a["people"], &a["done"], &b["people"], &b["done"], &v["mixed"]), (&json!(200), &json!(20), &json!(201), &json!(40), &json!(1)));
    // z = 2.78 for 20 of 200 against 40 of 201.
    assert!((b["p"].as_f64().unwrap() - 0.0055).abs() < 0.001, "{}", b["p"]);
    let range = &b["range"];
    assert!(b["chance"].as_f64().unwrap() > 0.99 && (range[0].as_f64().unwrap() + 0.007).abs() < 0.01 && range[1].as_f64().unwrap() > 1.9, "{b}");
    // 16 x 0.1 x 0.9 / (0.2 x 0.1)^2 = 3600, and a little more for the sample's own spread.
    assert!((3600..3650).contains(&v["needed"].as_u64().unwrap()), "{}", v["needed"]);
    assert!(v["split_p"].as_f64().unwrap() > 0.9 && v["more"][0]["versions"][1]["done"] == 40);
    assert_eq!(ask("footer")["versions"][1]["p"], Value::Null, "one person proves nothing");
}

#[test]
fn a_posthog_library_flag_call_is_an_exposure_only_when_it_names_a_version() {
    let call = |r: Value| json!({"api_key": "k", "event": "$feature_flag_called", "distinct_id": "a", "properties": {"$feature_flag": "hero", "$feature_flag_response": r}});
    let (_, e) = intake::events(call(json!("b")), H).unwrap();
    assert_eq!((e[0].event.as_str(), &e[0].props["$flag"], &e[0].props["$variant"]), ("$exposure", &json!("hero"), &json!("b")));
    assert!(intake::events(call(json!(true)), H).unwrap().1.is_empty());
}

#[test]
fn ids_joined_one_after_another_are_one_person() {
    let d = t("2027-01-05T15:00:00Z");
    let join = |anon: &str| json!({"$anon_distinct_id": anon});
    let (_d, db) = with(&[
        ("ours", "$pageview", d, json!({"$pathname": "/"})),
        ("theirs", "$join", d + 1, join("ours")),
        ("ada", "$identify", d + 2, join("theirs")),
        ("theirs", "$join", d + 3, join("phone")),
        ("phone", "$pageview", d + 4, json!({"$pathname": "/"})),
        ("ada", "$pageview", d + 5, json!({"$pathname": "/"})),
    ]);
    let c = db.read().unwrap();
    let ids: Vec<String> = c.prepare("SELECT id FROM people").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    assert_eq!(ids, ["ada"]);
    let r = query::Range { from: 0, to: i64::MAX };
    let who: std::collections::HashSet<String> = query::rows(&c, "p", &[], &[], &r).unwrap().0.into_iter().map(|x| x.person).collect();
    assert_eq!(who.len(), 1, "{who:?}");
}

/// A view that came from outside, as intake stores it.
fn came(host: &str, campaign: &str) -> Value {
    let mut p = json!({"$host": "a.io", "$referring_domain": host, "$pathname": "/", "$entry": true});
    if !campaign.is_empty() {
        p["utm_campaign"] = json!(campaign);
        p["utm_source"] = json!(host);
        p["utm_medium"] = json!("social");
    }
    let Value::Object(mut m) = p else { unreachable!() };
    channel::stamp(&mut m);
    Value::Object(m)
}

#[test]
fn credit_goes_to_what_brought_them_and_direct_only_when_it_is_all_there_was() {
    use attribution::{report, weights, Ask, Goal};
    let d = |n: i64| t("2027-01-05T15:00:00Z") + n * 24 * H;
    let (_d, db) = with(&[
        ("a", "$pageview", d(0), came("google.com", "")), ("a", "$pageview", d(1), came("linkedin", "launch")), ("a", "$pageview", d(2), came("$direct", "")), ("a", "paid", d(2) + 1, json!({"usd": "40"})),
        ("b", "$pageview", d(1), came("$direct", "")), ("b", "paid", d(1) + 1, json!({"usd": 10})),
        ("old", "$pageview", d(-60), came("google.com", "")), ("old", "paid", d(1), json!({"usd": 5})),
        ("srv", "paid", d(1), json!({"usd": 1})),
        ("look", "$pageview", d(1), came("google.com", "")),
    ]);
    let c = db.read().unwrap();
    let goal = [Goal { name: "Paid".into(), step: step("paid", ""), value_prop: "usd".into(), ..Default::default() }];
    let r = query::Range { from: d(-1), to: d(3) };
    let ask = |model: &str, by: &str| report(&c, "p", &goal, &Ask { model: model.into(), by: by.into(), window: 30, ..Default::default() }, &r).unwrap();
    let get = |v: &Value, k: &str| v["rows"].as_array().unwrap().iter().find(|x| x["name"] == k).map(|x| (x["done"].as_f64().unwrap(), x["value"].as_f64().unwrap()));
    let last = ask("last", "channel");
    assert_eq!((get(&last, "Organic Social"), get(&last, "Direct"), get(&last, "Organic Search")), (Some((1.0, 40.0)), Some((1.0, 10.0)), Some((0.0, 0.0))));
    assert_eq!((get(&last, "(not known)"), &last["not_known"], &last["value"]), (Some((2.0, 6.0)), &json!(2), &json!(56.0)), "a server's event, and one outside the window");
    assert_eq!(get(&ask("first", "channel"), "Organic Search"), Some((1.0, 40.0)));
    assert_eq!(get(&ask("linear", "campaign"), "launch"), Some((0.5, 20.0)));
    assert_eq!(last["paths"][0]["n"], 1);
    for m in attribution::MODELS {
        for n in 1..6 {
            let at: Vec<i64> = (0..n).map(d).collect();
            assert!((weights(m, &at, d(9), 30 * 24 * H).iter().sum::<f64>() - 1.0).abs() < 1e-9, "{m} {n} gives out exactly one");
        }
    }
}

#[test]
fn a_group_works_as_a_filter_a_split_and_a_flag() {
    use cohorts::{who, Cohort, Rule};
    let now = now_ms();
    let (_d, db) = with(&[
        ("ada", "$identify", now - 3 * H, json!({"$set": {"plan": "pro", "email": "Ada@x.io"}})), ("ada", "use", now - H, json!({})), ("ada", "use", now - 2 * H, json!({})),
        ("bo", "$identify", now - 3 * H, json!({"$set": {"plan": "free"}})), ("bo", "use", now - H, json!({})),
        ("cy", "$identify", now - 3 * H, json!({"$set": {"plan": "pro"}})),
    ]);
    let rule = |kind: &str, times: u32| Rule { kind: kind.into(), step: step("use", ""), times, days: 7, ..Default::default() };
    let pro = Rule { kind: "is".into(), filter: Filter { key: "plan".into(), op: "is".into(), value: "pro".into() }, ..Default::default() };
    let c = db.read().unwrap();
    let get = |g: Cohort| { let mut v: Vec<String> = who(&c, "p", &g, now).unwrap().into_iter().collect(); v.sort(); v };
    assert_eq!(get(Cohort { rules: vec![rule("did", 2)], ..Default::default() }), ["ada"]);
    assert_eq!(get(Cohort { rules: vec![rule("did_not", 0)], ..Default::default() }), ["cy"]);
    assert_eq!(get(Cohort { rules: vec![rule("did", 1), pro.clone()], ..Default::default() }), ["ada"]);
    assert_eq!(get(Cohort { any: true, rules: vec![rule("did", 2), pro.clone()], people: vec!["ada@x.io".into()], ..Default::default() }), ["ada", "cy"]);
    let g = json!({"name": "Pro users", "rules": [rule("did", 1), pro]});
    db.write(|c| c.execute("INSERT INTO saved VALUES('grp1','p','cohort',1,?1)", [g.to_string()])).unwrap();
    let ask = |f: Filter, by: &str| query::run(&c, "p", Tz::UTC, &Query { kind: "trends".into(), days: 2, steps: vec![step("use", "")], filters: vec![f], breakdown: by.into(), ..Default::default() }, now).unwrap();
    let f = |key: &str, op: &str, value: &str| Filter { key: key.into(), op: op.into(), value: value.into() };
    assert_eq!(ask(f("$cohort", "is", "grp1"), "")["n_considered"], 2);
    assert_eq!(ask(f("$cohort", "is_not", "grp1"), "")["n_considered"], 1);
    assert_eq!(ask(f("$cohort", "is", "gone"), "")["n_considered"], 0, "a deleted group is nobody");
    assert_eq!(ask(f("person.plan", "is", "free"), "")["n_considered"], 1);
    assert_eq!(ask(f("", "", ""), "person.plan")["series"][0]["name"], "pro");
    let flag = json!({"key": "x", "on": true, "groups": [{"percent": 100, "filters": [{"key": "$cohort", "op": "is", "value": "grp1"}]}]});
    db.write(|c| c.execute("INSERT INTO saved VALUES('fl','p','flag',1,?1)", [flag.to_string()])).unwrap();
    let on = |p: &str| flags::answer(&c, "p", p, &Value::Null).unwrap()["featureFlags"]["x"].clone();
    assert_eq!((on("ada"), on("bo")), (json!(true), json!(false)));
}

#[test]
fn errors_group_by_where_and_a_fixed_one_that_happens_again_is_back() {
    use health::{errors, print_of, set_fixed, vitals};
    let d = t("2027-01-05T15:00:00Z");
    let e = |msg: &str, file: &str| json!({"$pathname": "/", "$exception_list": [{"type": "TypeError", "value": msg, "stacktrace": {"type": "raw", "frames": [{"filename": "https://a.io/vendor.js", "function": "run"}, {"filename": file, "function": "save"}]}}]});
    let plain = |m: &str| json!({"$exception_list": [{"type": "Error", "value": m}]});
    assert_eq!(print_of(&e("x is null", "https://a.io/app-Ab12.js")), print_of(&e("y is null", "https://a.io/app-Cd34.js?v=2")), "a new build is the same place");
    assert_eq!(print_of(&plain("order 55 failed")), print_of(&plain("order 81 failed")));
    assert_ne!(print_of(&plain("order failed")), print_of(&plain("card failed")));
    let (_d, db) = with(&[
        ("a", "$exception", d, e("x", "/app.js")), ("b", "$exception", d + H, e("x", "/app.js")), ("a", "$exception", d, plain("other")),
        ("a", "$web_vitals", d, json!({"$pathname": "/", "$web_vitals_LCP_value": 1000.0})), ("b", "$web_vitals", d, json!({"$pathname": "/", "$web_vitals_LCP_value": 5000.0, "$web_vitals_CLS_value": 0.02})),
    ]);
    let r = query::Range { from: 0, to: i64::MAX };
    let state = || errors(&db.read().unwrap(), "p", &r).unwrap()["errors"][0].clone();
    let one = state();
    assert_eq!((&one["people"], &one["n"], &one["state"], &one["type"]), (&json!(2), &json!(2), &json!("open"), &json!("TypeError")));
    let mark = |at: i64| db.write(|c| set_fixed(c, "p", one["print"].as_str().unwrap(), true, at)).unwrap();
    mark(d + 2 * H);
    assert_eq!(state()["state"], "fixed");
    mark(d + 1);
    assert_eq!(state()["state"], "back");
    let v = vitals(&db.read().unwrap(), "p", &r).unwrap();
    assert_eq!((&v["all"]["LCP"]["is"], &v["all"]["CLS"]["is"], &v["pages"][0]["path"]), (&json!("poor"), &json!("good"), &json!("/")));
    let (_d, none) = with(&[]);
    assert_eq!(vitals(&none.read().unwrap(), "p", &r).unwrap()["measured"], false);
}

#[test]
fn a_survey_adds_up_its_answers() {
    use health::{answers, Question, Survey};
    let q = |kind: &str| Question { kind: kind.into(), ask: "?".into(), choices: vec!["A".into(), "B".into()], ..Default::default() };
    let s = Survey { name: "s".into(), questions: vec![q("rating"), q("many"), q("text")], ..Default::default() };
    assert_eq!(s.problem(), None);
    let a = |n: i64| json!({"$survey_id": "s1", "$survey_response": n, "$survey_response_1": ["A", "B"], "$survey_response_2": "good"});
    let (_d, db) = with(&[("a", "survey shown", 1, json!({"$survey_id": "s1"})), ("b", "survey shown", 1, json!({"$survey_id": "s1"})), ("c", "survey shown", 1, json!({"$survey_id": "s2"})),
        ("a", "survey sent", 2, a(10)), ("b", "survey sent", 2, a(3)), ("b", "survey dismissed", 3, json!({"$survey_id": "s1"}))]);
    let v = answers(&db.read().unwrap(), "p", "s1", &s, &query::Range { from: 0, to: i64::MAX }).unwrap();
    assert_eq!((&v["shown"], &v["sent"], &v["dismissed"]), (&json!(2), &json!(2), &json!(1)));
    assert_eq!((&v["questions"][0]["score"], &v["questions"][1]["tally"], &v["questions"][2]["n"]), (&json!(0.0), &json!({"A": 2, "B": 2}), &json!(2)));
}

/// End to end: a tagged email's link is opened, the visitor signs up, and the sequence
/// gets the credit beside its sends and replies.
#[tokio::test]
async fn a_sequence_gets_the_visits_and_signups_its_links_brought() {
    let dir = tempfile::tempdir().unwrap();
    let st = test_state();
    let app = routes(dir.path().into()).with_state(st.clone());
    let (_, r) = call(&app, "POST", "/api/analytics", P, Some(json!({"name": "Site", "tz": "UTC"}))).await;
    let (id, key) = (r["project"]["id"].as_str().unwrap().to_string(), r["project"]["key"].as_str().unwrap().to_string());
    let sec = chrono::Utc::now().timestamp() - 7200;
    st.store.write_async(move |c| {
        c.execute("INSERT INTO crm_sequences(id,name,created,updated) VALUES('SEQ-1','Founders',1,1)", [])?;
        for (t, who) in [("TCH-1", "PPL-1"), ("TCH-2", "PPL-2")] {
            c.execute("INSERT INTO crm_touches(id,contact_id,channel,action,body,status,sequence,step,done_at,created,updated) VALUES(?1,?2,'email','email','x','done','SEQ-1',1,?3,1,1)", params![t, who, sec])?;
        }
        c.execute("INSERT INTO tracked_links(token,url,kind,ref,contact,source,medium,campaign,content,created_at) VALUES('tok1','https://a.io/','touch','TCH-1','PPL-1','email','outbound','SEQ-1','step-1',1)", [])?;
        Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
    }).await.unwrap();
    let send = |event: &str, props: Value| json!({"api_key": key, "event": event, "distinct_id": "v1", "properties": props});
    let batch = [send("$pageview", json!({"amx": "tok1", "$host": "a.io", "$pathname": "/", "$referring_domain": "$direct", "$entry": true, "$session_id": "s"})), send("signed_up", json!({"$contact": "PPL-99"}))];
    for e in batch {
        assert_eq!(call(&app, "POST", "/pub/t/e/", P, Some(e)).await.0, StatusCode::OK);
    }
    let goal = json!({"kind": "goal", "body": {"name": "Signed up", "step": {"event": "signed_up"}, "value": 39}});
    assert_eq!(call(&app, "POST", &format!("/api/analytics/{id}/saved"), P, Some(goal)).await.0, StatusCode::OK);
    let (_, r) = call(&app, "POST", &format!("/api/analytics/{id}/reach"), P, Some(json!({"days": 2}))).await;
    let s = &r["sequences"][0];
    assert_eq!((&s["name"], &s["sent"], &s["came"], &s["done"], &s["value"], &s["steps"][0]["came"]), (&json!("Founders"), &json!(2), &json!(1), &json!(1), &json!(39.0), &json!(1)), "{r}");
    let (_, r) = call(&app, "POST", &format!("/api/analytics/{id}/attribution"), P, Some(json!({"days": 2}))).await;
    assert_eq!((&r["rows"][0]["name"], &r["rows"][0]["done"]), (&json!("Outbound"), &json!(1.0)), "{r}");
    let (_, r) = call(&app, "GET", &format!("/api/analytics/{id}/people/v1"), P, None).await;
    assert_eq!(r["person"]["props"]["$contact"], "PPL-1", "who it was sent to, from the token and never from the page");
}
