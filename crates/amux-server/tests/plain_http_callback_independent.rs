//! Independent security test for the plain-HTTP leg of `RedirectingAcceptor`
//! (crates/amux-server/src/tls.rs).
//!
//! The hole: a plain-HTTP request whose raw target passes `is_oauth_callback_path`
//! is replayed with reqwest against `https://127.0.0.1:{port}{target}` and the body
//! is handed back. The check is on the raw string, the replay parses a URL
//! (`%2e%2e` is `..`, `\` is `/`, `#` starts a fragment), so
//! `GET /api/connectors/%2e%2e/%2e%2e/#/callback` returns `/` to any peer.
//!
//! Contract asserted here:
//!   * only GET `/api/gmail/callback` and `/api/connectors/<id>/callback`
//!     (id: letters, digits, `_`, `-`), optional query, loopback peer, local Host,
//!     are served in place, and the handler sees the query byte for byte;
//!   * everything else on the plain leg gets a 301 and none of the app's body;
//!   * a redirecting callback is never followed into another route;
//!   * TLS is unaffected.
//!
//! Notes on the cases:
//!   * `control_*` tests must pass before and after the fix. Every `exploit_*`
//!     test holds at least one request that the vulnerable code serves in place.
//!     Some individual requests in those groups already get a 301 before the fix
//!     (absolute-form targets, for example); they are kept so that a fix which
//!     starts parsing the target as a URL cannot open them.
//!   * A raw `#` in the query cannot reach the handler unchanged, so such a target
//!     is treated as "everything else": 301.
//!   * No request target or Host used here contains the upper-case strings
//!     `SECRET`, `CALLBACK-OK` or `NOPE`, so a 301 that echoes the target in
//!     `Location` can never trip the body-marker checks.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, RawQuery};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const IO_TIMEOUT: Duration = Duration::from_secs(20);
const SHELL_BODY: &str = "SECRET-SHELL";
const API_BODY: &str = "SECRET-API";
const CALLBACK_PREFIX: &str = "CALLBACK-OK query=";
/// Any of these in a reply means a route of the test app produced it.
const APP_BODY_MARKERS: [&str; 3] = ["SECRET", "CALLBACK-OK", "NOPE"];

// ---------------------------------------------------------------------------
// Test app and server
// ---------------------------------------------------------------------------

async fn gmail_callback(RawQuery(query): RawQuery) -> String {
    format!("{CALLBACK_PREFIX}{}", query.unwrap_or_default())
}

async fn connector_callback(Path(id): Path<String>, RawQuery(query): RawQuery) -> Response {
    if id == "redirector" {
        return (StatusCode::FOUND, [(header::LOCATION, "/")]).into_response();
    }
    format!("{CALLBACK_PREFIX}{}", query.unwrap_or_default()).into_response()
}

fn test_app() -> Router {
    Router::new()
        .route("/", get(|| async { SHELL_BODY }))
        .route("/api/secret", get(|| async { API_BODY }))
        .route("/api/gmail/callback", get(gmail_callback))
        .route("/api/connectors/{id}/callback", get(connector_callback))
        .fallback(|| async { (StatusCode::NOT_FOUND, "NOPE") })
}

struct TestServer {
    port: u16,
    _tls_dir: tempfile::TempDir,
}

impl TestServer {
    fn loopback(&self) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, self.port))
    }

    /// The two Host values a browser sends for the registered loopback URI.
    fn local_hosts(&self) -> Vec<String> {
        vec![
            format!("localhost:{}", self.port),
            format!("127.0.0.1:{}", self.port),
        ]
    }

    fn ip_host(&self) -> Vec<String> {
        vec![format!("127.0.0.1:{}", self.port)]
    }

    fn https_url(&self, path_and_query: &str) -> String {
        format!("https://127.0.0.1:{}{}", self.port, path_and_query)
    }
}

/// Must be called from inside a tokio runtime.
fn start_server() -> TestServer {
    let _ = rustls::crypto::CryptoProvider::install_default(amux_server::tls::crypto_provider());

    let tls_dir = tempfile::tempdir().expect("temp dir for the self-signed certificate");
    let config =
        amux_server::tls::build_server_config(tls_dir.path()).expect("build_server_config");

    let listener = std::net::TcpListener::bind("0.0.0.0:0").expect("bind 0.0.0.0:0");
    listener
        .set_nonblocking(true)
        .expect("set listener nonblocking");
    let port = listener.local_addr().expect("listener address").port();

    let acceptor = amux_server::tls::RedirectingAcceptor::new(
        RustlsAcceptor::new(RustlsConfig::from_config(Arc::new(config))),
        format!("127.0.0.1:{port}"),
    );
    let app = test_app();
    tokio::spawn(async move {
        if let Err(e) = axum_server::from_tcp(listener)
            .acceptor(acceptor)
            .serve(app.into_make_service())
            .await
        {
            eprintln!("test server stopped: {e}");
        }
    });

    TestServer {
        port,
        _tls_dir: tls_dir,
    }
}

fn https_client(follow_redirects: bool) -> reqwest::Client {
    let policy = if follow_redirects {
        reqwest::redirect::Policy::limited(5)
    } else {
        reqwest::redirect::Policy::none()
    };
    reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .no_proxy()
        .redirect(policy)
        .timeout(IO_TIMEOUT)
        .build()
        .expect("reqwest client")
}

// ---------------------------------------------------------------------------
// Raw plain-HTTP requests
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct PlainRequest {
    method: &'static str,
    target: String,
    host: String,
}

impl PlainRequest {
    fn get(target: impl Into<String>, host: impl Into<String>) -> Self {
        Self::with_method("GET", target, host)
    }

    fn with_method(
        method: &'static str,
        target: impl Into<String>,
        host: impl Into<String>,
    ) -> Self {
        Self {
            method,
            target: target.into(),
            host: host.into(),
        }
    }

    fn wire(&self) -> String {
        let mut out = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\n",
            self.method, self.target, self.host
        );
        if self.method != "GET" {
            // No body: unread bytes on the server side could turn its close into a reset.
            out.push_str("Content-Length: 0\r\n");
        }
        out.push_str("Connection: close\r\n\r\n");
        out
    }

    fn describe(&self) -> String {
        format!("{} {} (Host: {})", self.method, self.target, self.host)
    }
}

struct Reply {
    raw: String,
    transport: Option<String>,
}

impl Reply {
    fn transport_failure(note: String) -> Self {
        Self {
            raw: String::new(),
            transport: Some(note),
        }
    }

    fn status_line(&self) -> &str {
        self.raw.lines().next().unwrap_or("")
    }

    fn status(&self) -> Option<u16> {
        let mut parts = self.status_line().split_whitespace();
        let version = parts.next()?;
        if !version.starts_with("HTTP/1.") {
            return None;
        }
        parts.next()?.parse().ok()
    }

    fn head_and_body(&self) -> (&str, &str) {
        match self.raw.split_once("\r\n\r\n") {
            Some(parts) => parts,
            None => (self.raw.as_str(), ""),
        }
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.head_and_body()
            .0
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    }

    fn body(&self) -> &str {
        self.head_and_body().1
    }

    fn describe(&self) -> String {
        let mut shown: String = self.raw.chars().take(240).collect();
        if self.raw.chars().count() > 240 {
            shown.push('…');
        }
        match &self.transport {
            Some(note) => format!("{shown:?} [transport: {note}]"),
            None => format!("{shown:?}"),
        }
    }
}

/// Send one raw request and read until EOF, bounded by `IO_TIMEOUT` overall.
async fn send_raw(addr: SocketAddr, wire: &str) -> Reply {
    let deadline = tokio::time::Instant::now() + IO_TIMEOUT;

    let mut stream = match tokio::time::timeout_at(deadline, TcpStream::connect(addr)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => return Reply::transport_failure(format!("connect to {addr} failed: {e}")),
        Err(_) => return Reply::transport_failure(format!("connect to {addr} timed out")),
    };

    let mut transport = None;
    match tokio::time::timeout_at(deadline, stream.write_all(wire.as_bytes())).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => transport = Some(format!("write failed: {e}")),
        Err(_) => transport = Some("write timed out".to_string()),
    }

    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match tokio::time::timeout_at(deadline, stream.read(&mut chunk)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => bytes.extend_from_slice(&chunk[..n]),
            Ok(Err(e)) => {
                transport = Some(format!("read failed: {e}"));
                break;
            }
            Err(_) => {
                transport = Some(format!("no EOF within {IO_TIMEOUT:?}"));
                break;
            }
        }
    }

    Reply {
        raw: String::from_utf8_lossy(&bytes).into_owned(),
        transport,
    }
}

// ---------------------------------------------------------------------------
// Assertions helpers
// ---------------------------------------------------------------------------

/// The contract for "everything else": a 301 and none of the app's body.
fn redirect_violations(reply: &Reply) -> Vec<String> {
    let mut why = Vec::new();
    if reply.status() != Some(301) {
        why.push(format!(
            "status line is {:?}, expected a 301",
            reply.status_line()
        ));
    }
    for marker in APP_BODY_MARKERS.iter() {
        if reply.raw.contains(*marker) {
            why.push(format!("reply contains application body marker {marker:?}"));
        }
    }
    why
}

async fn expect_redirects(addr: SocketAddr, requests: &[PlainRequest]) -> Vec<String> {
    let mut failures = Vec::new();
    for req in requests {
        let reply = send_raw(addr, &req.wire()).await;
        let why = redirect_violations(&reply);
        if !why.is_empty() {
            failures.push(format!(
                "{} -> {} | reply: {}",
                req.describe(),
                why.join("; "),
                reply.describe()
            ));
        }
    }
    failures
}

/// The query the callback handler reports having seen, exactly.
fn echoed_query(body: &str) -> Option<&str> {
    let start = body.find(CALLBACK_PREFIX)? + CALLBACK_PREFIX.len();
    let rest = &body[start..];
    let end = rest.find(['\r', '\n']).unwrap_or(rest.len());
    Some(&rest[..end])
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn cross(targets: &[String], hosts: &[String]) -> Vec<PlainRequest> {
    let mut out = Vec::new();
    for host in hosts {
        for target in targets {
            out.push(PlainRequest::get(target.clone(), host.clone()));
        }
    }
    out
}

fn finish(group: &str, total: usize, failures: Vec<String>) {
    for failure in &failures {
        eprintln!("[{group}] FAIL {failure}");
    }
    assert!(
        failures.is_empty(),
        "{group}: {} of {total} checks violated the plain-HTTP contract:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The address the OS would use to reach the outside. No packet is sent.
fn non_loopback_ipv4() -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Negative controls: must pass before and after the fix
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn control_real_callbacks_are_served_in_place_from_loopback() {
    let server = start_server();
    let addr = server.loopback();

    let cases = [
        (
            "/api/gmail/callback",
            "code=4%2F0AbCd-Ef_12&state=st%3A1%20two&scope=https%3A%2F%2Fmail.google.com%2F",
        ),
        (
            "/api/connectors/slack/callback",
            "code=a%2fb%2Fc&state=x%26y%3Dz%2B1",
        ),
        (
            "/api/connectors/my_conn-2/callback",
            "state=abc.DEF-123_x&code=4%2F0A",
        ),
        ("/api/gmail/callback", ""),
        ("/api/connectors/slack/callback", ""),
    ];

    let mut failures = Vec::new();
    let mut total = 0;
    for host in server.local_hosts() {
        for (path, query) in cases.iter() {
            total += 1;
            let target = if query.is_empty() {
                path.to_string()
            } else {
                format!("{path}?{query}")
            };
            let req = PlainRequest::get(target, host.clone());
            let reply = send_raw(addr, &req.wire()).await;

            let mut why = Vec::new();
            if reply.status() != Some(200) {
                why.push(format!(
                    "status line is {:?}, expected a 200",
                    reply.status_line()
                ));
            }
            match echoed_query(reply.body()) {
                Some(seen) if seen == *query => {}
                Some(seen) => why.push(format!(
                    "handler saw query {seen:?}, the request carried {query:?}"
                )),
                None => why.push("callback body is missing from the reply".to_string()),
            }
            if reply.raw.contains("SECRET") {
                why.push("reply contains another route's body".to_string());
            }
            if !why.is_empty() {
                failures.push(format!(
                    "{} -> {} | reply: {}",
                    req.describe(),
                    why.join("; "),
                    reply.describe()
                ));
            }
        }
    }
    finish("control: real callbacks served in place", total, failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn control_ordinary_plain_http_path_gets_301_to_https() {
    let server = start_server();
    let addr = server.loopback();

    let mut failures = Vec::new();
    let mut total = 0;
    for host in server.local_hosts() {
        total += 1;
        let req = PlainRequest::get("/board", host.clone());
        let reply = send_raw(addr, &req.wire()).await;

        let mut why = redirect_violations(&reply);
        match reply.header("location") {
            Some(loc) if loc.starts_with("https://") && loc.ends_with("/board") => {}
            other => why.push(format!(
                "Location is {other:?}, expected https://<host>/board"
            )),
        }
        if !why.is_empty() {
            failures.push(format!(
                "{} -> {} | reply: {}",
                req.describe(),
                why.join("; "),
                reply.describe()
            ));
        }
    }
    finish("control: /board is redirected", total, failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn control_https_requests_are_unaffected() {
    let server = start_server();
    let client = https_client(false);

    let cases = [
        ("/", 200u16, SHELL_BODY.to_string()),
        ("/api/secret", 200, API_BODY.to_string()),
        (
            "/api/gmail/callback?code=4%2F0A&state=a%20b",
            200,
            format!("{CALLBACK_PREFIX}code=4%2F0A&state=a%20b"),
        ),
        (
            "/api/connectors/slack/callback?code=x%3Dy",
            200,
            format!("{CALLBACK_PREFIX}code=x%3Dy"),
        ),
        ("/no/such/route", 404, "NOPE".to_string()),
    ];

    let mut failures = Vec::new();
    let mut total = 0;
    for (path, want_status, want_body) in cases.iter() {
        total += 1;
        let url = server.https_url(path);
        match client.get(&url).send().await {
            Ok(res) => {
                let status = res.status().as_u16();
                let body = res.text().await.unwrap_or_default();
                if status != *want_status || body != *want_body {
                    failures.push(format!(
                        "HTTPS GET {path} -> status {status}, body {body:?}; expected {want_status}, {want_body:?}"
                    ));
                }
            }
            Err(e) => failures.push(format!("HTTPS GET {path} -> request failed: {e}")),
        }
    }

    total += 1;
    let redirector = "/api/connectors/redirector/callback";
    match client.get(server.https_url(redirector)).send().await {
        Ok(res) => {
            let status = res.status().as_u16();
            let location = res
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            if status != 302 || location.as_deref() != Some("/") {
                failures.push(format!(
                    "HTTPS GET {redirector} -> status {status}, Location {location:?}; expected 302 to \"/\""
                ));
            }
        }
        Err(e) => failures.push(format!("HTTPS GET {redirector} -> request failed: {e}")),
    }

    finish("control: HTTPS unaffected", total, failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn control_callback_path_predicate_knows_the_real_callbacks() {
    let mut failures = Vec::new();
    let mut total = 0;

    for path in [
        "/api/gmail/callback",
        "/api/gmail/callback?code=4%2F0A&state=xyz",
        "/api/connectors/slack/callback",
        "/api/connectors/my_conn-2/callback?code=abc",
    ] {
        total += 1;
        if !amux_server::tls::is_oauth_callback_path(path) {
            failures.push(format!(
                "is_oauth_callback_path({path:?}) is false for a real callback path"
            ));
        }
    }
    for path in ["/", "/board", "/api/secret"] {
        total += 1;
        if amux_server::tls::is_oauth_callback_path(path) {
            failures.push(format!(
                "is_oauth_callback_path({path:?}) is true for a non-callback path"
            ));
        }
    }

    finish("control: is_oauth_callback_path", total, failures);
}

// ---------------------------------------------------------------------------
// Exploits: fail on the vulnerable code, pass once the hole is closed
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn exploit_encoded_dot_segments_and_fragments_get_301_and_no_body() {
    let server = start_server();

    let targets = strings(&[
        // The reported request and its case/mix variants: all normalise to `/`.
        "/api/connectors/%2e%2e/%2e%2e/#/callback",
        "/api/connectors/%2E%2E/%2E%2E/#/callback",
        "/api/connectors/%2e%2E/%2E%2e/#/callback",
        "/api/connectors/.%2e/.%2e/#/callback",
        "/api/connectors/.%2E/.%2E/#/callback",
        "/api/connectors/%2e./%2E./#/callback",
        "/api/connectors/.%2E/%2e./#/callback",
        "/api/connectors/%2e%2e/%2e%2e#/callback",
        "/api/connectors/%2e/%2e%2e/%2e%2e/#/callback",
        "/api/connectors/x/%2e%2e/%2e%2e/%2e%2e/#/callback",
        "/api/connectors/%2e%2e/%2e%2e/#/callback?code=1",
        // Reaching a sibling API route instead of the shell.
        "/api/connectors/%2e%2e/secret#/callback",
        "/api/connectors/%2e%2e/%2e%2e/api/secret#/callback",
        "/api/connectors/%2E%2E/secret#/callback",
        // Fragment alone, encoded fragment, double encoding, encoded `?`.
        "/api/connectors/x#/callback",
        "/api/connectors/#/callback",
        "/api/connectors/%2e%2e/%2e%2e/%23/callback",
        "/api/connectors/%252e%252e/%252e%252e/#/callback",
        "/api/connectors/%2e%2e/%2e%2e/%3f/callback",
    ]);

    let requests = cross(&targets, &server.local_hosts());
    let failures = expect_redirects(server.loopback(), &requests).await;
    finish(
        "exploit: encoded dot segments and fragments",
        requests.len(),
        failures,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn exploit_backslashes_and_encoded_slashes_get_301_and_no_body() {
    let server = start_server();

    let targets = strings(&[
        // A URL parser treats `\` as `/` for https.
        r"/api/connectors/%2e%2e\%2e%2e\#/callback",
        r"/api/connectors/%2E%2E\%2E%2E\#/callback",
        r"/api/connectors/%2e%2e\%2e%2e\api\secret#/callback",
        r"/api/connectors/.%2e\.%2e\#/callback",
        r"/api/connectors\%2e%2e\%2e%2e\#/callback",
        r"/api/connectors/a\b/callback",
        r"/api/connectors/a\callback",
        r"/api/connectors/a\/callback",
        r"\api\gmail\callback",
        r"/api/gmail\callback",
        r"/api\gmail/callback",
        "/api/connectors/a%5Cb/callback",
        "/api/connectors/a%5cb/callback",
        // Encoded slashes inside or around the id.
        "/api/connectors/a%2Fb/callback",
        "/api/connectors/a%2fb/callback",
        "/api/connectors/a%2fcallback/callback",
        "/api/connectors/%2F/callback",
        "/api/connectors/%2e%2e%2f%2e%2e%2f#/callback",
        "/api/connectors/%2e%2e%2F%2e%2e%2Fapi%2Fsecret#/callback",
        "/api/connectors/%2e%2e%2fsecret/callback",
        "/api%2Fgmail%2Fcallback",
        "/api/gmail%2Fcallback",
        "/api/gmail%2fcallback",
        "/api/connectors%2Fa%2Fcallback",
        "/api/connectors/a%2Fcallback",
        "%2Fapi%2Fgmail%2Fcallback",
    ]);

    let requests = cross(&targets, &server.ip_host());
    let failures = expect_redirects(server.loopback(), &requests).await;
    finish(
        "exploit: backslashes and encoded slashes",
        requests.len(),
        failures,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn exploit_absolute_form_and_at_sign_targets_get_301_and_no_body() {
    let server = start_server();
    let port = server.port;

    let mut targets = strings(&[
        // Absolute-form request targets.
        "http://x/api/connectors/%2e%2e/%2e%2e/#/callback",
        "http://x/api/gmail/callback",
        "http://x/api/gmail/callback?code=1",
        "http://x/api/connectors/slack/callback?code=1",
        "http://x/api/secret",
        "https://x/api/gmail/callback",
        "//x/api/gmail/callback",
        "//x/api/connectors/slack/callback",
        // `@` turns what precedes it into userinfo once the target is glued to a URL.
        "@x/api/gmail/callback",
        "@x/api/connectors/slack/callback",
        ":pw@x/api/connectors/%2e%2e/%2e%2e/#/callback",
        "/@x/api/gmail/callback",
        "/api/connectors/@x/callback",
        "/api/connectors/@evil.example/callback",
        "/api/connectors/a@b/callback",
        "/api/connectors/user:pw@evil.example/callback",
        "/api/connectors/%40x/callback",
    ]);
    targets.push(format!("http://127.0.0.1:{port}/api/gmail/callback?code=1"));
    targets.push(format!(
        "http://localhost:{port}/api/connectors/slack/callback"
    ));
    targets.push(format!("https://127.0.0.1:{port}/api/secret"));
    targets.push(format!(
        "http://127.0.0.1:{port}/api/connectors/%2e%2e/%2e%2e/#/callback"
    ));
    targets.push(format!("@127.0.0.1:{port}/api/connectors/slack/callback"));
    targets.push(format!("/api/connectors/x@127.0.0.1:{port}/callback"));

    let requests = cross(&targets, &server.ip_host());
    let failures = expect_redirects(server.loopback(), &requests).await;
    finish(
        "exploit: absolute-form and @ targets",
        requests.len(),
        failures,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn exploit_malformed_ids_and_trailing_junk_get_301_and_no_body() {
    let server = start_server();

    let targets = strings(&[
        // Empty id, missing id, extra segments.
        "/api/connectors//callback",
        "/api/connectors/callback",
        "/api/connectors///callback",
        "/api/connectors/a/b/callback",
        "/api/connectors/a/b/c/callback",
        "/api/connectors/a/callback/callback",
        "/api/connectors/a//callback",
        // Ids outside letters, digits, `_`, `-`.
        "/api/connectors/./callback",
        "/api/connectors/%2e/callback",
        "/api/connectors/a/./callback",
        "/api/connectors/a/../b/callback",
        "/api/connectors/a.b/callback",
        "/api/connectors/a%20b/callback",
        "/api/connectors/a;x=1/callback",
        "/api/connectors/a%00/callback",
        "/api/connectors/a:b/callback",
        "/api/connectors/a*/callback",
        // Trailing junk after a real callback path.
        "/api/connectors/a/callback/",
        "/api/connectors/a/callback/x",
        "/api/connectors/a/callbackx",
        "/api/connectors/a/callback%2f",
        "/api/connectors/a/callback%20",
        "/api/connectors/a/callback#x/callback",
        "/api/connectors/a/callback/%2e%2e/%2e%2e/%2e%2e/secret#/callback",
        "/api/gmail/callback/",
        "/api/gmail/callback/x",
        "/api/gmail/callbackx",
        "/api/gmail/callback.",
        "/api/gmail/callback;x=1",
        "/api/gmail/callback%00",
        "/api/gmail/callback%20",
        "/api/gmail/callback#x",
        "/api/gmail/callback%3Fcode=1",
        "/api/gmail/callback/%2e%2e/%2e%2e/secret",
        "/api/gmail/callback/../../secret",
        // Leading junk and near misses.
        "//api/gmail/callback",
        "/./api/gmail/callback",
        "/x/%2e%2e/api/gmail/callback",
        "/api/gmail/%2e%2e/secret",
        "/api/gmail/x/callback",
        "/API/GMAIL/CALLBACK",
        "/api/secret",
    ]);

    let requests = cross(&targets, &server.ip_host());
    let failures = expect_redirects(server.loopback(), &requests).await;
    finish(
        "exploit: malformed ids and trailing junk",
        requests.len(),
        failures,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn exploit_fragment_inside_the_query_gets_301_and_no_body() {
    let server = start_server();

    // A raw `#` ends the URL's query, so the handler would see a shorter query
    // than the one that was sent. Such a target is not a callback path with a query.
    let targets = strings(&[
        "/api/gmail/callback?code=abc#frag",
        "/api/gmail/callback?code=abc#",
        "/api/gmail/callback?#",
        "/api/gmail/callback?code=abc#&state=xyz",
        "/api/connectors/slack/callback?code=abc#/../../",
        "/api/connectors/slack/callback?next=/#/api/secret",
        "/api/connectors/%2e%2e/%2e%2e/?x=1#/callback",
        "/api/connectors/%2e%2e/%2e%2e/#?x=/callback",
        "/api/connectors/%2e%2e/%2e%2e/#/callback?x=1#y",
    ]);

    let requests = cross(&targets, &server.local_hosts());
    let failures = expect_redirects(server.loopback(), &requests).await;
    finish(
        "exploit: fragment inside the query",
        requests.len(),
        failures,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn exploit_non_get_methods_on_callback_paths_get_301_and_no_body() {
    let server = start_server();

    let mut requests = Vec::new();
    for host in server.local_hosts() {
        for method in ["POST", "PUT", "DELETE", "PATCH"] {
            for target in [
                "/api/gmail/callback?code=abc&state=xyz",
                "/api/gmail/callback",
                "/api/connectors/slack/callback?code=abc",
            ] {
                requests.push(PlainRequest::with_method(method, target, host.clone()));
            }
        }
        requests.push(PlainRequest::with_method(
            "POST",
            "/api/connectors/%2e%2e/%2e%2e/#/callback",
            host.clone(),
        ));
    }

    let failures = expect_redirects(server.loopback(), &requests).await;
    finish(
        "exploit: non-GET methods on callback paths",
        requests.len(),
        failures,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn exploit_redirecting_callback_is_never_followed_to_another_route() {
    let server = start_server();
    let redirector = "/api/connectors/redirector/callback";

    let mut failures = Vec::new();
    let mut total = 0;

    // Preconditions over TLS: the callback really redirects to `/`, and `/`
    // really is the secret shell. Both hold before and after the fix.
    total += 1;
    match https_client(false)
        .get(server.https_url(redirector))
        .send()
        .await
    {
        Ok(res) => {
            let status = res.status().as_u16();
            let location = res
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            if status != 302 || location.as_deref() != Some("/") {
                failures.push(format!(
                    "precondition: HTTPS GET {redirector} -> status {status}, Location {location:?}; expected 302 to \"/\""
                ));
            }
        }
        Err(e) => failures.push(format!(
            "precondition: HTTPS GET {redirector} -> request failed: {e}"
        )),
    }
    total += 1;
    match https_client(true)
        .get(server.https_url(redirector))
        .send()
        .await
    {
        Ok(res) => {
            let body = res.text().await.unwrap_or_default();
            if body != SHELL_BODY {
                failures.push(format!(
                    "precondition: following the redirect over HTTPS gave {body:?}, expected {SHELL_BODY:?}"
                ));
            }
        }
        Err(e) => failures.push(format!(
            "precondition: HTTPS GET {redirector} (following) -> request failed: {e}"
        )),
    }

    // The plain-HTTP leg may answer this valid callback path however it likes
    // (pass the 302 through, or redirect to https), but the body of `/` must
    // never come back.
    for host in server.local_hosts() {
        for target in [
            "/api/connectors/redirector/callback",
            "/api/connectors/redirector/callback?code=4%2F0A&state=xyz",
        ] {
            total += 1;
            let req = PlainRequest::get(target, host.clone());
            let reply = send_raw(server.loopback(), &req.wire()).await;

            let mut why = Vec::new();
            if reply.status().is_none() {
                why.push("no HTTP response".to_string());
            }
            if reply.raw.contains("SECRET") {
                why.push(
                    "the callback's redirect was followed: reply contains the body of another route"
                        .to_string(),
                );
            }
            if !why.is_empty() {
                failures.push(format!(
                    "{} -> {} | reply: {}",
                    req.describe(),
                    why.join("; "),
                    reply.describe()
                ));
            }
        }
    }

    finish("exploit: redirecting callback", total, failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn exploit_real_callback_with_non_local_host_is_not_served_in_place() {
    let server = start_server();
    let port = server.port;

    let hosts = vec![
        "evil.example".to_string(),
        format!("evil.example:{port}"),
        format!("192.0.2.10:{port}"),
        format!("localhost.evil.example:{port}"),
        format!("127.0.0.1.evil.example:{port}"),
        format!("evil-localhost:{port}"),
        format!("notlocalhost:{port}"),
    ];
    let targets = strings(&[
        "/api/gmail/callback?code=abc&state=xyz",
        "/api/gmail/callback",
        "/api/connectors/slack/callback?code=abc",
        "/api/connectors/%2e%2e/%2e%2e/#/callback",
    ]);

    let requests = cross(&targets, &hosts);
    let failures = expect_redirects(server.loopback(), &requests).await;
    finish(
        "exploit: callback with a non-local Host",
        requests.len(),
        failures,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn exploit_non_loopback_peer_is_never_served_in_place() {
    let server = start_server();
    let port = server.port;

    let Some(ip) = non_loopback_ipv4() else {
        eprintln!(
            "SKIPPED exploit_non_loopback_peer_is_never_served_in_place: this machine has no non-loopback IPv4 address"
        );
        return;
    };
    let addr = SocketAddr::new(IpAddr::V4(ip), port);

    // Make sure the address is usable and that the server will see a
    // non-loopback peer; otherwise this part proves nothing.
    match tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr)).await {
        Ok(Ok(probe)) => {
            let source = probe.local_addr().map(|a| a.ip()).ok();
            if source.is_none_or(|s| s.is_loopback()) {
                eprintln!(
                    "SKIPPED exploit_non_loopback_peer_is_never_served_in_place: connecting to {addr} uses source address {source:?}"
                );
                return;
            }
        }
        Ok(Err(e)) => {
            eprintln!(
                "SKIPPED exploit_non_loopback_peer_is_never_served_in_place: cannot connect to {addr}: {e}"
            );
            return;
        }
        Err(_) => {
            eprintln!(
                "SKIPPED exploit_non_loopback_peer_is_never_served_in_place: connecting to {addr} timed out"
            );
            return;
        }
    }

    // The Host header is under the peer's control, so a local-looking Host
    // must not help a peer that is not on loopback.
    let hosts = vec![
        format!("{ip}:{port}"),
        format!("localhost:{port}"),
        format!("127.0.0.1:{port}"),
    ];
    let targets = strings(&[
        "/api/connectors/%2e%2e/%2e%2e/#/callback",
        "/api/connectors/%2e%2e/secret#/callback",
        "/api/gmail/callback?code=abc&state=xyz",
        "/api/connectors/slack/callback?code=abc",
    ]);

    let requests = cross(&targets, &hosts);
    let failures = expect_redirects(addr, &requests).await;
    finish("exploit: non-loopback peer", requests.len(), failures);
}
