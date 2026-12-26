use super::super::page_api::{handle_api_request, load_routes_pub};
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn config(v: Value) -> RoutesConfig {
    serde_json::from_value(v).unwrap()
}
fn refused(v: Value) -> String {
    let c = config(v);
    validate(&c.plugins, &c.routes).expect_err("must be refused")
}

struct App {
    dir: tempfile::TempDir,
    state: crate::api::AppState,
    name: String,
}
impl App {
    fn new(name: &str, routes: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("routes.json"), routes.to_string()).unwrap();
        let state = super::super::conversations::tests::test_state(dir.path());
        App { dir, state, name: name.into() }
    }
    async fn call(&self, method: Method, path: &str, query: &str, headers: &[(&'static str, &str)], key: &str) -> (StatusCode, HeaderMap, String) {
        let mut h = HeaderMap::new();
        for (k, v) in headers {
            h.insert(*k, v.parse().unwrap());
        }
        if !key.is_empty() {
            // The API refuses a key that is not on record.
            let c = rusqlite::Connection::open(self.dir.path().join("page.db")).unwrap();
            super::super::page_api::ensure_key_table(&c).unwrap();
            c.execute("INSERT OR IGNORE INTO api_keys (id, name, key_hash, created_at) VALUES (?1, ?1, ?1, '2026-01-01')", [key]).unwrap();
        }
        let caller = if key.is_empty() { "anonymous".into() } else { format!("api_key:{key}") };
        let r = handle_api_request(&self.state, &self.name, self.dir.path(), &method, path, query, &h, b"{}", &caller, key).await;
        let (p, b) = r.into_parts();
        (p.status, p.headers, String::from_utf8_lossy(&axum::body::to_bytes(b, 1 << 20).await.unwrap()).into_owned())
    }
}

/// A service on this machine that counts its calls and says what it was sent.
async fn service(fail_first: usize) -> (String, Arc<AtomicUsize>) {
    let n = Arc::new(AtomicUsize::new(0));
    let seen = n.clone();
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let seen = seen.clone();
        async move {
            let i = seen.fetch_add(1, Ordering::SeqCst);
            if i < fail_first {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            let heads: BTreeMap<String, String> = req.headers().iter().map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string())).collect();
            let mut r = Json(json!({ "n": i, "uri": req.uri().to_string(), "headers": heads })).into_response();
            r.headers_mut().insert("set-cookie", HeaderValue::from_static("s=1"));
            r
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = l.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(l, app).await });
    (at, n)
}

#[test]
fn the_most_specific_policy_runs_and_a_disabled_one_opts_out() {
    let c = config(json!({ "plugins": [
        { "name": "rate-limiting", "config": { "minute": 1 } }, { "name": "rate-limiting", "key": "k1", "config": { "minute": 3 } }, { "name": "correlation-id" }],
        "routes": [
            { "method": "GET", "path": "/a", "plugins": [{ "name": "rate-limiting", "config": { "minute": 2 } }, { "name": "rate-limiting", "key": "k1", "config": { "minute": 4 } }] },
            { "method": "GET", "path": "/b", "plugins": [{ "name": "correlation-id", "enabled": false }] }] }));
    validate(&c.plugins, &c.routes).unwrap();
    let minute = |r: usize, key: &str| plan(&c, &c.routes[r], key)["rate-limiting"].config["minute"].as_i64().unwrap();
    assert_eq!((minute(0, "k1"), minute(1, "k1"), minute(0, "k2"), minute(0, ""), minute(1, "")), (4, 3, 2, 2, 1));
    assert!(plan(&c, &c.routes[0], "").contains_key("correlation-id"));
    assert!(!plan(&c, &c.routes[1], "").contains_key("correlation-id"), "off on the route hides the app's");
}

#[test]
fn a_config_that_could_not_work_is_refused_when_saved() {
    let p = |p: Value| refused(json!({ "plugins": [p] }));
    assert!(p(json!({ "name": "nope" })).contains("no policy named"));
    assert!(p(json!({ "name": "rate-limiting", "config": {} })).contains("at least one"));
    assert!(p(json!({ "name": "rate-limiting", "config": { "minute": 0 } })).contains("above 0"));
    assert!(p(json!({ "name": "rate-limiting", "config": { "minuet": 5 } })).contains("minuet"), "a misspelled field is named");
    assert!(p(json!({ "name": "ip-restriction", "config": { "allow": ["10.0.0.0/33"] } })).contains("0 to 32"));
    assert!(p(json!({ "name": "request-transformer", "config": { "add_headers": ["X-Amux-Session: owner"] } })).contains("set by amux"));
    assert!(p(json!({ "name": "response-transformer", "config": { "add_headers": ["Set-Cookie: a=b"] } })).contains("set by amux"));
    assert!(refused(json!({ "plugins": [{ "name": "correlation-id" }, { "name": "correlation-id" }] })).contains("twice"));
    assert!(refused(json!({ "routes": [{ "method": "GET", "path": "/x", "handler": "proxy" }] })).contains("no upstream"));
    assert!(refused(json!({ "routes": [{ "method": "GET", "path": "/x", "handler": "proxy", "upstream": { "targets": [{ "url": "file:///etc/passwd" }] } }] })).contains("http or https"));
    assert!(refused(json!({ "routes": [{ "method": "GET", "path": "/*/x" }] })).contains("last part"));
    for c in catalog().as_array().unwrap() {
        let name = c["name"].as_str().unwrap();
        let p = Plugin { name: name.into(), enabled: true, key: None, config: Value::Null };
        assert!(!check_plugin(&p).err().unwrap_or_default().contains("no policy named"), "{name} is offered but not implemented");
        let all: serde_json::Map<String, Value> = c["fields"].as_array().unwrap().iter().map(|f| (f["key"].as_str().unwrap().to_string(), f["default"].clone())).collect();
        let e = check_plugin(&Plugin { config: Value::Object(all), ..p }).err().unwrap_or_default();
        assert!(!e.contains("unknown field") && !e.contains("invalid type"), "{name}: the form's fields are not the policy's: {e}");
    }
}

#[test]
fn addresses_and_ranges() {
    let is = |ip: &str, r: &str| within(ip.parse().unwrap(), cidr(r).unwrap());
    assert!(is("203.0.113.9", "203.0.113.0/24") && !is("203.0.114.9", "203.0.113.0/24"));
    assert!(is("1.2.3.4", "0.0.0.0/0") && is("1.2.3.4", "1.2.3.4") && !is("1.2.3.5", "1.2.3.4"));
    assert!(is("2001:db8::1", "2001:db8::/32") && !is("2001:db9::1", "2001:db8::/32"));
    assert!(is("::ffff:1.2.3.4", "1.2.3.0/24"), "a v4 address inside v6 is the v4 address");
}

#[test]
fn a_callers_path_stays_inside_the_services() {
    let at = |t: &str, r: &str, p: &str, q: &str| address(t, r, p, q).map(|u| u.to_string());
    assert_eq!(at("https://a.test/v1/:id?units=m", "/x/:id", "x/7", "q=a%20b&api_key=pgk_s").unwrap(), "https://a.test/v1/7?units=m&q=a+b", "this API's key is not sent on");
    assert_eq!(at("https://a.test/v1", "/s/*", "s/a/b c", "").unwrap(), "https://a.test/v1/a/b%20c");
    assert_eq!(at("https://a.test/v1/:id", "/x/:id", "x/a%3Fb%23c", "").unwrap(), "https://a.test/v1/a%3Fb%23c");
    for p in ["s/%2e%2e/admin", "s/..", "s/a%2Fb", "s/%2E", "s/a%5Cb"] {
        assert!(at("https://a.test/v1", "/s/*", p, "").is_err(), "{p}");
    }
}

#[test]
fn a_private_address_is_reached_only_when_the_owner_named_it() {
    assert!(reachable("127.0.0.1", 8824, "").unwrap_err().contains(PRIVATE_ENV));
    assert!(reachable("localhost", 8824, "127.0.0.1:9000").is_err());
    assert!(reachable("169.254.169.254", 80, "").is_err());
    assert!(reachable("127.0.0.1", 9000, "10.0.0.1:1, 127.0.0.1:9000").is_ok());
    assert!(reachable("127.0.0.1", 9001, "127.0.0.1:9000").is_err(), "one port, not the machine");
}

#[test]
fn a_window_fills_and_opens_again() {
    let t = Instant::now();
    let go = |at: u64| take("w", "app", "me", &[(1, 2), (60, 3)], t + Duration::from_millis(at));
    assert_eq!(go(0), Ok((2, 1, 1)));
    assert_eq!(go(10), Ok((2, 0, 1)));
    assert_eq!(go(20), Err((2, 1)), "the second is full");
    assert_eq!(go(1100).unwrap().1, 0, "the refused call was not counted against the minute");
    assert_eq!(go(2200).unwrap_err().0, 3, "now the minute is full");
    assert!(go(61_000).is_ok());
    assert!(take("w", "app", "you", &[(1, 2)], t).is_ok(), "someone else has their own count");
}

#[test]
fn weights_share_calls_and_a_failing_target_is_left_out() {
    let up: Upstream = serde_json::from_value(json!({ "targets": [{ "url": "https://a.test", "weight": 3 }, { "url": "https://b.test" }, { "url": "https://c.test", "weight": 0 }] })).unwrap();
    let firsts: Vec<String> = (0..4).map(|i| order("share", &up, i)[0].clone()).collect();
    assert_eq!(firsts, ["https://a.test", "https://a.test", "https://a.test", "https://b.test"]);
    note("share", "https://a.test", 2, true);
    assert_eq!(order("share", &up, 0).len(), 2, "one failure is not enough");
    note("share", "https://a.test", 2, true);
    assert_eq!(order("share", &up, 0), ["https://b.test"]);
    note("share", "https://a.test", 2, false);
    assert_eq!(order("share", &up, 0).len(), 2, "an answer clears it");
}

#[tokio::test]
async fn limits_and_blocks_answer_before_the_app() {
    let sql = |path: &str, plugins: Value| json!({ "method": "GET", "path": path, "handler": "sql", "sql_template": "SELECT 1 AS ok", "auth_required": false, "plugins": plugins });
    let app = App::new("limits", json!({ "routes": [
        sql("/lim", json!([{ "name": "rate-limiting", "config": { "minute": 2 } }])),
        sql("/ip", json!([{ "name": "ip-restriction", "config": { "allow": ["203.0.113.0/24"], "deny": ["203.0.113.66"] } }])),
        sql("/off", json!([{ "name": "request-termination", "config": { "message": "back at noon" } }, { "name": "correlation-id" }])),
        sql("/bad", json!([{ "name": "ip-restriction", "config": { "allow": "everyone" } }])),
        sql("/plain", json!([]))] }));
    let get = |p: &'static str, ip: &'static str| app.call(Method::GET, p, "", if ip.is_empty() { &[] } else { std::slice::from_ref(Box::leak(Box::new((IP_HEADER, ip)))) }, "");
    let (s, h, _) = get("lim", "198.51.100.1").await;
    assert_eq!((s, h["ratelimit-limit"].to_str().unwrap(), h["ratelimit-remaining"].to_str().unwrap()), (StatusCode::OK, "2", "1"));
    get("lim", "198.51.100.1").await;
    let (s, h, _) = get("lim", "198.51.100.1").await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert!(h.contains_key("retry-after"));
    assert_eq!(get("lim", "198.51.100.2").await.0, StatusCode::OK, "another address has its own count");
    assert_eq!(get("ip", "203.0.113.5").await.0, StatusCode::OK);
    assert_eq!(get("ip", "203.0.113.66").await.0, StatusCode::FORBIDDEN, "blocking wins");
    assert_eq!(get("ip", "198.51.100.1").await.0, StatusCode::FORBIDDEN);
    assert_eq!(get("ip", "").await.0, StatusCode::FORBIDDEN, "an unknown address is not let in");
    let (s, h, b) = get("off", "").await;
    assert_eq!((s, b.contains("back at noon"), h.contains_key("x-request-id")), (StatusCode::SERVICE_UNAVAILABLE, true, true));
    assert_eq!(get("bad", "203.0.113.5").await.0, StatusCode::INTERNAL_SERVER_ERROR, "a policy that cannot be read refuses");
    assert_eq!(get("plain", "").await.0, StatusCode::OK);
    let st = status("limits", &load_routes_pub(app.dir.path()).unwrap());
    assert_eq!((st["counts"]["rate-limiting"].as_i64(), st["counts"]["ip-restriction"].as_i64(), st["counts"]["misconfigured"].as_i64()), (Some(1), Some(3), Some(1)));
}

#[tokio::test]
async fn a_cached_answer_goes_only_to_the_same_caller() {
    let app = App::new("cached", json!({ "routes": [{ "method": "GET", "path": "/r", "handler": "sql", "sql_template": "SELECT random() AS r, :q AS q", "auth_required": false,
        "plugins": [{ "name": "proxy-cache", "config": { "cache_ttl": 60 } }] }] }));
    let (_, h, first) = app.call(Method::GET, "r", "q=1&z=2", &[], "").await;
    assert_eq!(h["x-cache-status"], "Miss");
    let (_, h, again) = app.call(Method::GET, "r", "z=2&q=1", &[], "").await;
    assert_eq!((h["x-cache-status"].to_str().unwrap(), &again), ("Hit", &first), "the same question in another order");
    assert_eq!(app.call(Method::GET, "r", "q=2", &[], "").await.1["x-cache-status"], "Miss");
    let (_, h, other) = app.call(Method::GET, "r", "q=1&z=2", &[], "key-a").await;
    assert_eq!(h["x-cache-status"], "Miss", "a caller with a key does not get the anonymous answer");
    assert_ne!(other, first);
    assert_eq!(app.call(Method::GET, "r", "q=1&z=2", &[], "key-b").await.1["x-cache-status"], "Miss");
    assert_eq!(clear_cache("cached"), 4);
    assert_eq!(app.call(Method::GET, "r", "q=1&z=2", &[], "").await.1["x-cache-status"], "Miss");
}

#[tokio::test]
async fn a_proxied_route_retries_and_keeps_the_callers_credentials_here() {
    let (at, seen) = service(1).await;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("server.env"), format!("{PRIVATE_ENV}={at}\n")).unwrap();
    let _home = crate::api::settings::test_env::set_home(home.path());
    let app = App::new("proxied", json!({ "routes": [
        { "method": "*", "path": "/w/*", "handler": "proxy", "auth_required": false, "upstream": { "targets": [{ "url": format!("http://{at}/v1") }] },
          "plugins": [{ "name": "request-transformer", "config": { "add_headers": ["Authorization: Bearer theirs"], "add_query": ["lang=en"], "remove_query": ["secret"] } }] },
        { "method": "GET", "path": "/away", "handler": "proxy", "auth_required": false, "upstream": { "targets": [{ "url": "http://127.0.0.1:1" }] } }] }));
    let heads = [("authorization", "Bearer pgk_ours"), ("cookie", "amux=1"), ("x-amux-session", "w"), (IP_HEADER, "203.0.113.5"), ("x-ok", "yes")];
    let (s, h, b) = app.call(Method::GET, "w/a/b", "secret=1&x=2", &heads, "").await;
    assert_eq!((s, seen.load(Ordering::SeqCst)), (StatusCode::OK, 2), "the first answer was a 502, so it asked again: {b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["uri"], "/v1/a/b?x=2&lang=en");
    assert_eq!((v["headers"]["authorization"].as_str(), v["headers"]["x-ok"].as_str()), (Some("Bearer theirs"), Some("yes")));
    for gone in ["cookie", "x-amux-session", IP_HEADER] {
        assert!(v["headers"].get(gone).is_none(), "{gone} was sent on");
    }
    assert!(!h.contains_key("set-cookie") && h.contains_key("content-security-policy"));
    let (s, _, b) = app.call(Method::GET, "away", "", &[], "").await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    assert!(!b.contains("127.0.0.1"), "the caller is not told the address: {b}");

    let (down, tries) = service(9).await;
    std::fs::write(home.path().join("server.env"), format!("{PRIVATE_ENV}={down}\n")).unwrap();
    let app = App::new("proxied-post", json!({ "routes": [{ "method": "*", "path": "/p", "handler": "proxy", "auth_required": false, "upstream": { "targets": [{ "url": format!("http://{down}/") }], "max_failures": 3 } }] }));
    app.call(Method::POST, "p", "", &[], "").await;
    assert_eq!(tries.load(Ordering::SeqCst), 1, "a POST that arrived is not sent twice");
    app.call(Method::GET, "p", "", &[], "").await;
    let before = tries.load(Ordering::SeqCst);
    assert_eq!(app.call(Method::GET, "p", "", &[], "").await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(tries.load(Ordering::SeqCst), before, "a target that keeps failing is left alone");
}
