use super::*;

fn page(html: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("index.html"), html).unwrap();
    db(d.path()).unwrap();
    d
}
const FRESH: &str = "<p>Tell this page's worker what to build.</p>";

fn go(d: &tempfile::TempDir, body: Value) -> Result<Value, (StatusCode, String)> {
    apply(d.path(), "p", &body, "test")
}
fn html(d: &tempfile::TempDir) -> String {
    std::fs::read_to_string(d.path().join("index.html")).unwrap()
}
fn one(kind: &str, props: Value) -> Value {
    json!({ "pages": [{ "title": "Home", "sections": [{ "id": "a1", "type": kind, "props": props }] }] })
}

#[test]
fn every_template_publishes_and_every_section_draws() {
    for t in list(&KIT, "templates") {
        let d = page(FRESH);
        let v = go(&d, json!({ "template": s(t, "id"), "rev": 0, "publish": true })).unwrap_or_else(|e| panic!("{}: {}", s(t, "id"), e.1));
        assert_eq!((v["rev"].as_i64(), v["published_rev"].as_i64(), v["hand_edited"].as_bool()), (Some(1), Some(1), Some(false)), "{}", s(t, "id"));
        assert!(html(&d).contains("</html>") && !html(&d).contains("data-sid"));
        assert!(!html(&d).contains("choose the table"), "{}", s(t, "id"));
    }
    for sec in list(&KIT, "sections") {
        let mut doc = one(s(sec, "type"), sec["defaults"].clone());
        settle(&mut doc).unwrap();
        for only in [None, Some("home")] {
            assert!(render(&doc, "p", &[], None, only).contains("id=\"a1\""), "{}", s(sec, "type"));
        }
    }
}

#[test]
fn what_people_type_cannot_become_code() {
    let mut doc = one("hero", json!({ "title": "<script>alert(1)</script>", "text": "a\"b\nc", "button": "Go", "button_link": " javaScript:alert(1)", "image": "javascript:x" }));
    doc["pages"][0]["sections"][0]["style"] = json!({ "background": "image", "image": "https://x.test/a.png');}</style><script>", "anchor": "\"><b>" });
    doc["theme"] = json!({ "bg": "red;}</style><script>", "radius": "9;}", "heading": "x;}" });
    doc["site"] = json!({ "title": "</title><script>", "description": "\"><script>" });
    settle(&mut doc).unwrap();
    let h = render(&doc, "p", &[], None, None);
    assert_eq!(h.matches("<script>").count(), 1, "only Studio's own: {h}");
    assert!(!h.to_lowercase().contains("javascript:") && h.contains("a&quot;b<br>c") && h.contains("href=\"#\""));
    assert_eq!([href("example.com/a"), href("mailto:a@b.c"), href("data:text/html,x"), href("//evil.test")], ["https://example.com/a", "mailto:a@b.c", "#", "//evil.test"]);
}

#[test]
fn a_form_makes_its_table_and_a_limited_route_and_adds_rows() {
    let d = page(FRESH);
    std::fs::write(d.path().join("routes.json"), r#"{"routes":[{"method":"GET","path":"/mine","description":"kept"}],"rate_limit_rpm":7}"#).unwrap();
    let doc = one("form", json!({ "table": "leads", "items": [{ "name": "email", "required": true }, { "name": "note" }] }));
    go(&d, json!({ "doc": doc, "rev": 0, "publish": true })).unwrap();
    let cfg = page_api::load_routes_pub(d.path()).unwrap();
    assert_eq!((cfg.routes.len(), cfg.routes[0].path.as_str(), cfg.rate_limit_rpm), (2, "/mine", Some(7)), "the app's own routes and settings stay");
    let r = &cfg.routes[1];
    assert_eq!((r.method.as_str(), r.path.as_str(), r.plugins[0].name.as_str(), r.auth_required), ("POST", "/studio/a1", "rate-limiting", false));
    let conn = db(d.path()).unwrap();
    let add = |e: &str, n: &str| conn.execute(r.sql_template.as_deref().unwrap(), rusqlite::named_params! { ":email": e, ":note": n }).unwrap();
    assert_eq!((add("a@b.c", "x'); DROP TABLE leads; --"), add("  ", "y")), (1, 0), "an empty required answer adds nothing");
    assert_eq!(conn.query_row("SELECT note FROM leads", [], |r| r.get::<_, String>(0)).unwrap(), "x'); DROP TABLE leads; --");

    // A field added later is a column added; rows and a changed policy stay.
    let mut cfg = cfg.clone();
    cfg.routes[1].plugins[0].config = json!({ "minute": 3 });
    std::fs::write(d.path().join("routes.json"), serde_json::to_string(&cfg).unwrap()).unwrap();
    let doc = one("form", json!({ "table": "leads", "items": [{ "name": "email" }, { "name": "phone" }] }));
    go(&d, json!({ "doc": doc, "rev": 1, "publish": true })).unwrap();
    assert_eq!(conn.query_row("SELECT count(*) FROM leads WHERE phone IS NULL", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    assert_eq!(page_api::load_routes_pub(d.path()).unwrap().routes[1].plugins[0].config["minute"], 3);
    go(&d, json!({ "doc": one("text", json!({})), "rev": 2, "publish": true })).unwrap();
    assert_eq!(page_api::load_routes_pub(d.path()).unwrap().routes.len(), 1, "a removed form's route goes, the app's stays");
}

#[test]
fn amuxs_own_tables_and_unsafe_names_are_out_of_reach() {
    for t in ["users", "API_KEYS", "_amux", "sqlite_master", "a\"b", "a b", "", "1a"] {
        let d = page(FRESH);
        for kind in ["form", "collection"] {
            let doc = one(kind, json!({ "table": t, "map_title": "id", "items": [{ "name": "x" }] }));
            let e = go(&d, json!({ "doc": doc, "rev": 0, "publish": true })).expect_err(t);
            assert_eq!(e.0, StatusCode::BAD_REQUEST, "{t} {kind}: {}", e.1);
        }
        assert_eq!(html(&d), FRESH, "a refused publish leaves the page as it was");
        assert!(!d.path().join("routes.json").exists() && !d.path().join("studio.json").exists());
    }
    for c in ["user_id", "a\"", "id"] {
        assert!(form_sql(&json!({ "table": "t", "items": [{ "name": c }] })).is_err(), "{c}");
    }
    assert!(list_sql(&json!({ "table": "t", "map_title": "pw" }), &[("t".into(), vec!["a".into()])]).unwrap_err().contains("no column"));
}

#[test]
fn a_draft_changes_nothing_people_see_and_no_save_overwrites_unread_work() {
    let d = page(FRESH);
    go(&d, json!({ "doc": one("text", json!({ "title": "One" })), "rev": 0, "publish": true })).unwrap();
    let v = go(&d, json!({ "doc": one("text", json!({ "title": "Two" })), "rev": 1 })).unwrap();
    assert_eq!((v["rev"].as_i64(), v["published_rev"].as_i64()), (Some(2), Some(1)));
    assert!(html(&d).contains("One") && !html(&d).contains("Two"));
    assert_eq!(go(&d, json!({ "doc": one("text", json!({})), "rev": 1 })).unwrap_err().0, StatusCode::CONFLICT, "a stale rev");
    std::fs::write(d.path().join("index.html"), "<h1>by hand</h1>").unwrap();
    assert_eq!(view(d.path()).unwrap()["hand_edited"], true);
    assert_eq!(go(&d, json!({ "doc": one("text", json!({})), "rev": 2, "publish": true })).unwrap_err().0, StatusCode::CONFLICT);
    assert_eq!(html(&d), "<h1>by hand</h1>");
    go(&d, json!({ "doc": one("text", json!({ "title": "Three" })), "rev": 2, "publish": true, "replace": true })).unwrap();
    assert!(html(&d).contains("Three"));
    let kept = std::fs::read_dir(d.path().join(".snapshots")).unwrap().flatten().any(|e| std::fs::read_to_string(e.path().join("index.html")).is_ok_and(|h| h == "<h1>by hand</h1>"));
    assert!(kept, "the replaced HTML is in Versions");
    std::fs::write(d.path().join("studio.json"), "{broken").unwrap();
    assert!(go(&d, json!({ "doc": one("text", json!({})), "rev": 0, "replace": true })).is_err(), "an unreadable document is not a new page");
    assert_eq!(std::fs::read_to_string(d.path().join("studio.json")).unwrap(), "{broken");
}

#[test]
fn ids_and_addresses_are_settled_once() {
    let mut doc = json!({ "pages": [
        { "title": "About us", "sections": [{ "type": "text", "id": "x" }, { "type": "text", "id": "x" }, { "type": "cta", "id": "BAD ID" }] },
        { "title": "About us" }] });
    settle(&mut doc).unwrap();
    let ids: HashSet<String> = sections(&doc).map(|x| s(x, "id").to_string()).collect();
    assert!(ids.len() == 3 && ids.contains("x") && ids.iter().all(|i| section_id(i)));
    assert_eq!((s(&doc["pages"][0], "slug"), s(&doc["pages"][1], "slug")), ("about-us", "about-us-2"));
    let was = doc.clone();
    settle(&mut doc).unwrap();
    assert_eq!(doc, was);
    assert!(settle(&mut one("nope", json!({}))).unwrap_err().contains("hero"), "says what there is");
}

#[test]
fn text_on_the_accent_color_can_be_read() {
    assert_eq!((reads_on([255, 230, 0]), reads_on([31, 95, 214]), reads_on([0, 0, 0])), ("#000000", "#ffffff", "#ffffff"));
}
