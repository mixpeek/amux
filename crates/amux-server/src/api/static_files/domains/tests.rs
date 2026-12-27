use super::*;
use crate::api::settings::test_env;
use axum::http::Request as Req;
use tower::ServiceExt;

fn link(id: &str, kind: &str, path: &str) -> Link {
    Link { id: id.into(), kind: kind.into(), path: path.into(), approved_by: "owner".into(), ..Default::default() }
}
fn on(host: &str, status: &str, primary: bool) -> Domain {
    Domain { host: host.into(), status: status.into(), primary, ..Default::default() }
}
fn save(home: &Path, links: &[Link]) {
    std::fs::write(home.join("public-links.json"), json!({ "links": links }).to_string()).unwrap();
}
/// A request as the apps listener gets it.
async fn get(host: &str, path: &str) -> (StatusCode, HeaderMap, String) {
    let app = axum::Router::new().fallback(|| async { (StatusCode::IM_A_TEAPOT, "apps origin") }).layer(axum::middleware::from_fn(public_origin::dispatch));
    let r = app.oneshot(Req::builder().uri(path).header(header::HOST, host).body(Body::empty()).unwrap()).await.unwrap();
    let (s, h) = (r.status(), r.headers().clone());
    (s, h, String::from_utf8_lossy(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).into_owned())
}
fn to(h: &HeaderMap) -> &str {
    h.get(header::LOCATION).and_then(|v| v.to_str().ok()).unwrap_or("")
}

#[test]
fn a_domain_is_one_plain_host_and_never_amuxs_own() {
    let dir = tempfile::tempdir().unwrap();
    let _g = test_env::set_home(dir.path());
    std::fs::write(dir.path().join("server.env"), "AMUX_PUBLIC_URL=https://box.example\nAMUX_APPS_URL=https://apps.example:8443\nAMUX_PUBLIC_APPS_DOMAIN=box2.example\n").unwrap();
    assert_eq!(parse_host(dir.path(), " https://App.Customer.Test/ ").as_deref(), Ok("app.customer.test"));
    assert_eq!(parse_host(dir.path(), "demo.box.example").as_deref(), Ok("demo.box.example"));
    for bad in ["", "localhost", "*.a.com", "a.com/x", "a.com:80", "10.0.0.1", "box.example", "apps.example", "box2.example"] {
        assert!(parse_host(dir.path(), bad).is_err(), "{bad}");
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // the AMUX_HOME guard must span the requests
async fn a_folder_on_its_own_domain_is_a_website_and_shows_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let _g = test_env::set_home(dir.path());
    // Under HOME with a visible name: the file guard refuses hidden temp folders.
    let base = tempfile::Builder::new().prefix("sitetest-").tempdir_in(std::env::var("HOME").unwrap()).unwrap();
    let root = base.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("pricing")).unwrap();
    std::fs::create_dir_all(root.join("_drafts")).unwrap();
    for (f, t) in [("index.html", "home"), ("pricing/index.html", "prices"), ("about.html", "about"), ("404.html", "lost"), ("_drafts/index.html", "secret"), ("a.css", "x{}")] {
        std::fs::write(root.join(f), t).unwrap();
    }
    std::fs::create_dir_all(root.join("empty")).unwrap();
    let mut l = link("site", "file", root.to_str().unwrap());
    l.domains = vec![on("site.example", "active", true)];
    l.locked = true;
    l.uncounted = true;
    save(dir.path(), &[l.clone()]);

    let (s, h, b) = get("site.example", "/").await;
    assert_eq!((s, b.as_str()), (StatusCode::OK, "home"));
    assert!(h[header::CONTENT_SECURITY_POLICY].to_str().unwrap().starts_with("default-src 'self'"), "locked, and not the /pub/ sandbox");
    assert_eq!(h["x-robots-tag"], "noindex, nofollow");
    assert_eq!(get("SITE.example:443", "/pricing/").await.2, "prices", "any case, any port");
    assert_eq!(get("site.example", "/about").await.2, "about");
    assert_eq!(get("site.example", "/a.css").await.1[header::CONTENT_TYPE], "text/css; charset=utf-8");
    for (from, want) in [("/pricing?x=1", "/pricing/?x=1"), ("/about.html", "/about"), ("/pricing/index.html", "/pricing/"), ("/index.html", "/")] {
        let (s, h, _) = get("site.example", from).await;
        assert_eq!((s, to(&h)), (StatusCode::TEMPORARY_REDIRECT, want), "{from}");
    }
    for p in ["/_drafts/", "/_drafts/index.html", "/empty/", "/nope", "/../x", "/%2e%2e/x", "//evil.example/index.html", "/%5fdrafts/"] {
        let (s, h, b) = get("site.example", p).await;
        assert!(s == StatusCode::NOT_FOUND && b == "lost" && to(&h).is_empty(), "{p}: {s} {b}");
    }
    l.locked = false;
    save(dir.path(), &[l]);
    assert!(get("site.example", "/").await.1.get(header::CONTENT_SECURITY_POLICY).is_none(), "an ordinary site may load what it likes");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // the AMUX_HOME guard must span the requests
async fn a_site_on_its_own_domain_is_counted_from_its_own_address() {
    let dir = tempfile::tempdir().unwrap();
    let _g = test_env::set_home(dir.path());
    let base = tempfile::Builder::new().prefix("sitetest-").tempdir_in(std::env::var("HOME").unwrap()).unwrap();
    let root = base.path().canonicalize().unwrap();
    std::fs::write(root.join("index.html"), "<body>home</body>").unwrap();
    std::fs::write(root.join("a.css"), "x{}").unwrap();
    let mut l = link("counted-site", "file", root.to_str().unwrap());
    l.domains = vec![on("site.example", "active", true)];
    l.locked = true;
    save(dir.path(), &[l.clone()]);

    let (s, h, b) = get("site.example", "/").await;
    assert!(s == StatusCode::OK && b.starts_with("<body>home<script async src=\"/_amux/t/a.js\"") && b.ends_with("</script></body>"), "{s} {b}");
    assert!(h.get(header::CONTENT_LENGTH).is_none_or(|n| n.to_str().unwrap() == b.len().to_string()), "the length is the page's as sent");
    let (s, h, _) = get("site.example", "/_amux/t/a.js").await;
    assert!(s == StatusCode::OK && h[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/javascript"), "a locked site can load it: it is its own file");
    assert_eq!(get("site.example", "/a.css").await.2, "x{}");
    l.uncounted = true;
    save(dir.path(), &[l]);
    assert_eq!(get("site.example", "/").await.2, "<body>home</body>");
    assert_eq!(get("site.example", "/_amux/t/a.js").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn only_a_live_app_answers_and_others_redirect_to_its_main_domain_once_it_works() {
    let dir = tempfile::tempdir().unwrap();
    let _g = test_env::set_home(dir.path());
    let page = dir.path().join("pages").join("shop");
    std::fs::create_dir_all(&page).unwrap();
    std::fs::write(page.join("index.html"), "<h1>shop</h1>").unwrap();
    let mut l = link("shop", "page", "shop");
    l.domains = vec![on("www.shop.example", "dns", true), on("shop.box.example", "active", false)];
    save(dir.path(), &[l.clone()]);
    let (s, h, b) = get("shop.box.example", "/").await;
    assert!(s == StatusCode::OK && b.contains("shop"), "{s} {b}");
    assert!(h.get(header::CONTENT_SECURITY_POLICY).is_none(), "an app on its own domain is not sandboxed");
    assert_eq!(live_url(&l).as_deref(), Some("https://shop.box.example/"), "the main domain is not up yet");
    l.domains[0].status = "active".into();
    save(dir.path(), &[l.clone()]);
    let (s, h, _) = get("shop.box.example", "/a?b=1").await;
    assert_eq!((s, to(&h)), (StatusCode::TEMPORARY_REDIRECT, "https://www.shop.example/a?b=1"));
    assert_eq!(get("nobody.example", "/").await.0, StatusCode::IM_A_TEAPOT, "an unknown host is handed on");
    let app = axum::Router::new().fallback(|| async { StatusCode::IM_A_TEAPOT }).layer(axum::middleware::from_fn(public_origin::dispatch));
    let via_proxy = Req::builder().uri("/app/x/").header(header::HOST, "nobody.example").header("x-amux-app-domain", "1").body(Body::empty()).unwrap();
    assert_eq!(app.oneshot(via_proxy).await.unwrap().status(), StatusCode::NOT_FOUND, "the proxy's catch-all opens no other app");
    l.approved_by.clear();
    save(dir.path(), &[l]);
    assert_eq!(get("www.shop.example", "/").await.0, StatusCode::NOT_FOUND, "turned back to pending");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_domain_belongs_to_one_public_app_and_goes_back_when_removed() {
    let dir = tempfile::tempdir().unwrap();
    let _g = test_env::set_home(dir.path());
    save(dir.path(), &[link("one", "file", "/x"), link("two", "file", "/y"), link("inside", "internal", "")]);
    let add = |id: &'static str, host: &'static str| { let h = dir.path().to_path_buf(); async move { attach(&h, id, host, "owner").await } };
    assert_eq!(add("one", "a.example").await.unwrap()["status"], "manual", "no domain service here");
    assert!(add("one", "a.example").await.is_ok(), "adding again is not an error");
    assert_eq!(add("two", "a.example").await.unwrap_err().0, StatusCode::CONFLICT);
    assert_eq!(add("inside", "b.example").await.unwrap_err().0, StatusCode::BAD_REQUEST);
    assert_eq!(add("gone", "b.example").await.unwrap_err().0, StatusCode::NOT_FOUND);
    let one = public_links::load(dir.path()).remove(0);
    assert_eq!(one.domains.len(), 1);
    assert!(one.domains[0].primary, "the first is the main one");
}

#[test]
fn a_site_hands_its_visitors_only_to_a_live_endpoint_and_only_from_its_own_pages() {
    let ep = link("ep", super::super::endpoint_links::KIND, "");
    assert!(ep.is_live() && !ep.is_public());
    let mut l = link("site", "file", "/x");
    l.visitors = "ep".into();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let post = |links: &[Link], origin: &str| {
        let mut h = HeaderMap::new();
        h.insert(header::ORIGIN, origin.parse().unwrap());
        rt.block_on(visitors(links, &l, "site.example", &Method::POST, &h, "/_amux/ask", Body::from("{}"))).status()
    };
    assert_eq!(post(&[], "https://site.example"), StatusCode::NOT_FOUND, "no endpoint: off");
    if crate::api::page_api::app_state().is_some() {
        assert_eq!(post(&[ep], "https://evil.example"), StatusCode::FORBIDDEN);
    }
}

/// A name that was only typed in may belong to anyone, so no sign-in goes there.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the AMUX_HOME guard must span the requests
async fn a_sign_in_goes_only_to_a_domain_shown_to_be_the_apps() {
    let dir = tempfile::tempdir().unwrap();
    let _g = test_env::set_home(dir.path());
    let mut l = link("app", "page", "shop");
    l.domains = vec![on("live.example", "active", true), on("typo.example", "dns", false), on("since.example", "dns", false)];
    save(dir.path(), &[l.clone()]);
    assert!(proven(dir.path(), &l, "typo.example").await, "with no domain service the owner's web server decides");

    let service = axum::Router::new().route("/v1/domains/{host}", axum::routing::get(|AxPath(h): AxPath<String>| async move {
        Json(json!({ "host": h, "status": if h == "since.example" { "active" } else { "dns" } }))
    }));
    let at = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::fs::write(dir.path().join("server.env"), format!("{URL_KEY}=http://{}\n{TOKEN_KEY}=k\n", at.local_addr().unwrap())).unwrap();
    let up = tokio::spawn(async move { axum::serve(at, service).await });
    for (host, want) in [("live.example", true), ("typo.example", false), ("since.example", true), ("evil.example", false)] {
        assert_eq!(proven(dir.path(), &l, host).await, want, "{host}");
    }
    up.abort();
    assert!(!proven(dir.path(), &l, "typo.example").await, "nor when the service cannot be asked");
}
