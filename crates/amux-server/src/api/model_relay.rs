//! A sealed worker's way to its model, without the key.
//!
//! A worker inside a customer boundary (customer_isolation.rs) used to be given the model key in its environment and the
//! agent CLI's login file, so anything that talked the worker, or an app it started, into it could send either out. Now it
//! gets neither. Its CLI is pointed at this relay, on a loopback port of its own, with the token the server minted for
//! that worker's launch (worker_identity.rs). The relay checks that the token is that worker's, puts the real key on the
//! request and passes the answer back as it comes.
//!
//! - The token opens nothing but this and that worker's own calls to amux, and is replaced at each launch.
//! - The port is loopback only and is not the dashboard's, so the sign-in door never forwards to it.
//! - It speaks to one address, and for the few calls in [`allowed`]. It sends nothing twice: a CLI has its own retries.
//! - The key is the one the worker's settings name (worker, then group, then global), else the server's. It is read for
//!   each request, so a new one takes effect on the next. A subscription's login is never used here: without an API key a
//!   sealed worker has no model, and the relay says so.
//!
//! On wherever workers are sealed. `AMUX_MODEL_RELAY=off` goes back to handing out the key. Each request is one line,
//! `verdict=model_relay_...`, with who asked and never what; counts are in `GET /api/contract/counters` under
//! `customer_isolation`.
use super::{customer_isolation, worker_identity};
use axum::body::Body;
use axum::extract::{Path as UrlPath, RawQuery, State};
use axum::http::{HeaderMap, HeaderName, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::json;
use std::path::{Path, PathBuf};

pub const MODE_ENV: &str = "AMUX_MODEL_RELAY";
const PORT_ENV: &str = "AMUX_MODEL_RELAY_PORT";
const KEY: &str = "ANTHROPIC_API_KEY";
const UPSTREAM: &str = "https://api.anthropic.com";
/// The provider's own limit is 32 MB.
const MAX_BODY: usize = 40 * 1024 * 1024;

/// What an agent CLI signs in with. A sealed worker is given none of these.
pub(crate) const MODEL_KEYS: &[&str] =
    &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN", "OPENAI_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY", "XAI_API_KEY"];

/// Whether sealed workers go through the relay here. Off is a word somebody wrote, never a value that was not understood.
pub(crate) fn wanted() -> bool {
    !matches!(crate::environment::process(MODE_ENV).map(|v| v.trim().trim_matches('"').to_ascii_lowercase()).as_deref(), Some("off" | "0" | "false"))
}

/// Whether this server runs one.
pub(crate) fn on() -> bool {
    wanted() && customer_isolation::mode() == customer_isolation::Mode::Enforce
}

pub(crate) fn port() -> u16 {
    crate::environment::process(PORT_ENV).and_then(|v| v.trim().parse().ok()).unwrap_or_else(|| crate::config::canonical_port().saturating_add(100))
}

/// What goes before a sealed worker's command, inside its boundary: where its model is, and its own token as the key.
/// The token is named, never written here, so no value is in any program's arguments.
pub(crate) fn launch_prefix(lane: &str) -> String {
    let name = worker_identity::TOKEN_ENV;
    format!("export ANTHROPIC_BASE_URL=http://127.0.0.1:{}/{lane} ANTHROPIC_AUTH_TOKEN=\"${name}\"; ", port())
}

#[derive(Clone)]
struct Relay {
    home: PathBuf,
    upstream: String,
    client: reqwest::Client,
}

/// Listen, on a server whose workers are sealed.
pub fn start() {
    if !on() {
        return;
    }
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(600))
        .build()
    {
        Ok(c) => c,
        Err(error) => {
            tracing::error!(%error, measured = true, n_considered = 1, verdict = "model_relay_not_started", "sealed workers have no way to their model");
            return;
        }
    };
    let r = Relay { home: crate::config::amux_home(), upstream: UPSTREAM.into(), client };
    let at = std::net::SocketAddr::from(([127, 0, 0, 1], port()));
    // In the job registry, so /api/system-jobs shows it and a panic brings it back.
    crate::runtime_jobs::registry::spawn_loop(crate::runtime_jobs::registry::ids::MODEL_RELAY, None, move || listen(at, r.clone()));
}

static LISTENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a sealed worker can reach the relay now.
pub(crate) fn listening() -> bool {
    LISTENING.load(std::sync::atomic::Ordering::Relaxed)
}

/// Serve, and again five seconds after it ends for whatever reason: without it no sealed worker has a model.
async fn listen(at: std::net::SocketAddr, r: Relay) {
    /// Down however this ends, a panic included.
    struct Up;
    impl Drop for Up {
        fn drop(&mut self) {
            LISTENING.store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }
    loop {
        let ended = match tokio::net::TcpListener::bind(at).await {
            Ok(l) => {
                let _up = Up;
                LISTENING.store(true, std::sync::atomic::Ordering::Relaxed);
                tracing::info!(%at, measured = true, n_considered = 1, verdict = "model_relay_listening", "sealed workers reach their model through this port");
                axum::serve(l, router(r.clone())).await
            }
            Err(e) => Err(e),
        };
        let why = ended.err().map_or_else(|| "it stopped".to_string(), |e| e.to_string());
        tracing::error!(%at, why, measured = true, n_considered = 1, verdict = "model_relay_down", "sealed workers have no way to their model; trying again in 5 s");
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

fn router(r: Relay) -> Router {
    Router::new().route("/{lane}/{*rest}", axum::routing::any(relay)).with_state(r)
}

/// The calls an agent CLI makes to its model. Nothing that lists, stores or changes something in the account.
fn allowed(m: &Method, path: &str) -> bool {
    match path {
        "v1/messages" | "v1/messages/count_tokens" => m == Method::POST,
        "v1/models" => m == Method::GET,
        p => m == Method::GET && p.strip_prefix("v1/models/").is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) && !id.contains("..")),
    }
}

/// What the CLI says about its request. Never what it signed in with, nor a cookie.
fn passes(h: &HeaderName) -> bool {
    let h = h.as_str();
    ["accept", "content-type", "user-agent", "x-app"].contains(&h) || ["anthropic-", "x-stainless-", "x-claude-code-"].iter().any(|p| h.starts_with(p))
}

fn comes_back(h: &HeaderName) -> bool {
    let h = h.as_str();
    ["content-type", "request-id", "retry-after", "x-should-retry"].contains(&h) || (h.starts_with("anthropic-") && h != "anthropic-organization-id")
}

fn token(h: &HeaderMap) -> Option<&str> {
    let v = |n: &str| h.get(n).and_then(|v| v.to_str().ok());
    v("authorization").and_then(|a| a.strip_prefix("Bearer ")).or_else(|| v("x-api-key")).map(str::trim).filter(|t| !t.is_empty())
}

/// The key this worker's calls are paid with: its own settings, its groups', everyone's, then the server's.
pub(crate) fn key_for(home: &Path, lane: &str) -> Option<String> {
    let clean = |v: String| Some(v.trim().trim_matches('"').to_string()).filter(|v| !v.is_empty());
    crate::environment::scope_env_layers(home, lane).iter().rev()
        .find_map(|p| super::session_verbs::EnvFile::load(p).get(KEY).and_then(|v| clean(v.to_string())))
        .or_else(|| super::settings::effective_env(home, KEY).and_then(clean))
}

/// An answer in the provider's own shape, which the CLI shows as it is.
fn no(status: StatusCode, kind: &str, message: &str) -> Response {
    (status, Json(json!({ "type": "error", "error": { "type": kind, "message": message } }))).into_response()
}

async fn relay(State(r): State<Relay>, UrlPath((lane, rest)): UrlPath<(String, String)>, RawQuery(q): RawQuery, req: axum::extract::Request) -> Response {
    let (head, body) = req.into_parts();
    // Claude Code asks this first, with no token: is anybody there. (Read from its own requests, 12-26.)
    if head.method == Method::HEAD && rest == "api/hello" {
        return StatusCode::OK.into_response();
    }
    let known = super::session_verbs::valid_session_name(&lane)
        && worker_identity::check_with(&r.home, &lane, token(&head.headers), worker_identity::Mode::Enforce) == worker_identity::Check::Valid;
    if !known {
        customer_isolation::counters::bump("relay_refused_caller");
        tracing::warn!(session = %lane.chars().take(64).collect::<String>(), measured = true, n_considered = 1, verdict = "model_relay_caller_refused",
            "a call to a model did not carry that worker's own token");
        return no(StatusCode::UNAUTHORIZED, "authentication_error", "This is not that worker's token. Restart the worker to give it a new one.");
    }
    if !allowed(&head.method, &rest) {
        customer_isolation::counters::bump("relay_refused_call");
        tracing::warn!(session = %lane, method = %head.method, path = %rest.chars().take(80).collect::<String>(), measured = true, n_considered = 1,
            verdict = "model_relay_call_refused", "a sealed worker asked its model's provider for something else than a model call");
        return no(StatusCode::NOT_FOUND, "not_found_error", "A sealed worker may ask for messages, token counts and the list of models.");
    }
    let Some(key) = key_for(&r.home, &lane) else {
        customer_isolation::counters::bump("relay_no_key");
        tracing::warn!(session = %lane, measured = true, n_considered = 1, verdict = "model_relay_no_key", "a sealed worker has no model: this server has no API key for it");
        return no(StatusCode::SERVICE_UNAVAILABLE, "api_error", "This server has no Anthropic API key for this worker. The owner sets one in Settings.");
    };
    let Ok(body) = axum::body::to_bytes(body, MAX_BODY).await else {
        return no(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large", "The request is larger than the model accepts.");
    };
    let started = std::time::Instant::now();
    let url = format!("{}/{rest}{}", r.upstream, q.map(|q| format!("?{q}")).unwrap_or_default());
    let mut out = r.client.request(head.method, url).header("x-api-key", key).body(body);
    for (k, v) in head.headers.iter().filter(|(k, _)| passes(k)) {
        out = out.header(k, v);
    }
    let res = match out.send().await {
        Ok(res) => res,
        Err(e) => {
            customer_isolation::counters::bump("relay_unreachable");
            // Its own words can hold the address, and nothing of the key or the request.
            tracing::warn!(session = %lane, error = %e.without_url(), measured = true, n_considered = 1, verdict = "model_relay_unreachable", "the model's provider did not answer");
            return no(StatusCode::BAD_GATEWAY, "api_error", "The model's provider could not be reached from this server.");
        }
    };
    let status = res.status();
    customer_isolation::counters::bump(if status.is_success() { "relay_answered" } else { "relay_provider_refused" });
    tracing::info!(session = %lane, call = %rest, status = status.as_u16(), first_ms = started.elapsed().as_millis() as u64, measured = true, n_considered = 1,
        verdict = if status.is_success() { "model_relay_answered" } else { "model_relay_provider_refused" }, "a sealed worker's model call");
    let mut back = Response::builder().status(status);
    for (k, v) in res.headers().iter().filter(|(k, _)| comes_back(k)) {
        back = back.header(k, v);
    }
    let chunks = futures::stream::try_unfold(res, |mut res| async move { Ok::<_, reqwest::Error>(res.chunk().await?.map(|c| (c, res))) });
    back.body(Body::from_stream(chunks)).unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    type Seen = Arc<Mutex<Vec<(String, HeaderMap, String)>>>;

    async fn serve(app: Router) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });
        at
    }

    /// A stand-in for the provider: it writes down what it was sent, and streams two events with a pause between them.
    async fn provider() -> (String, Seen) {
        let seen: Seen = Default::default();
        let s = seen.clone();
        let app = Router::new().fallback(move |req: axum::extract::Request| {
            let s = s.clone();
            async move {
                let (h, b) = req.into_parts();
                let b = String::from_utf8(axum::body::to_bytes(b, 1 << 20).await.unwrap().to_vec()).unwrap();
                let slow = b.contains("slow");
                s.lock().unwrap().push((h.uri.to_string(), h.headers, b));
                let events = futures::stream::unfold(0, move |n| async move {
                    if n == 1 && slow {
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    }
                    (n < 2).then(|| (Ok::<_, std::io::Error>(format!("data: {n}\n\n")), n + 1))
                });
                ([("content-type", "text/event-stream"), ("request-id", "req_1"), ("set-cookie", "a=b"), ("anthropic-organization-id", "org-secret")], Body::from_stream(events))
            }
        });
        (serve(app).await, seen)
    }

    async fn fixture() -> (tempfile::TempDir, String, String, Seen) {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("sessions")).unwrap();
        for w in ["one", "two"] {
            std::fs::write(t.path().join(format!("sessions/{w}.env")), "CC_DIR=/tmp\n").unwrap();
        }
        std::fs::write(t.path().join("server.env"), "ANTHROPIC_API_KEY=\"sk-the-servers\"\n").unwrap();
        let tok = worker_identity::mint(t.path(), "one").expect("a token");
        let (upstream, seen) = provider().await;
        let at = serve(router(Relay { home: t.path().to_path_buf(), upstream, client: reqwest::Client::new() })).await;
        (t, at, tok, seen)
    }

    #[tokio::test]
    async fn a_worker_asks_its_model_with_its_own_token_and_never_meets_the_key() {
        let (t, at, tok, seen) = fixture().await;
        let c = reqwest::Client::new();
        let ask = || c.post(format!("{at}/one/v1/messages?beta=true")).bearer_auth(&tok).header("anthropic-version", "2023-06-01").header("cookie", "x=y").header("x-amux-session", "one");
        let r = ask().body("{\"model\":\"m\"}").send().await.unwrap();
        assert_eq!((r.status().as_u16(), r.headers()["request-id"].to_str().unwrap()), (200, "req_1"));
        assert!(r.headers().get("set-cookie").is_none() && r.headers().get("anthropic-organization-id").is_none());
        assert_eq!(r.text().await.unwrap(), "data: 0\n\ndata: 1\n\n");
        let (uri, h, body) = seen.lock().unwrap().remove(0);
        assert_eq!((uri.as_str(), body.as_str()), ("/v1/messages?beta=true", "{\"model\":\"m\"}"));
        assert_eq!((h["x-api-key"].to_str().unwrap(), h["anthropic-version"].to_str().unwrap()), ("sk-the-servers", "2023-06-01"));
        assert!(!format!("{h:?}").contains(&tok), "the worker's own token was sent to the provider");
        assert!(["authorization", "cookie", "x-amux-session"].iter().all(|n| h.get(*n).is_none()), "{h:?}");
        // A key of the worker's own wins, and a changed one counts from the next request.
        std::fs::write(t.path().join("sessions/one.env"), "CC_DIR=/tmp\nANTHROPIC_API_KEY=\"sk-its-own\"\n").unwrap();
        ask().body("{}").send().await.unwrap();
        assert_eq!(seen.lock().unwrap().remove(0).1["x-api-key"], "sk-its-own");
        // An older CLI sends its key under the other name.
        let r = c.get(format!("{at}/one/v1/models")).header("x-api-key", &tok).send().await.unwrap();
        assert_eq!(r.status().as_u16(), 200);
    }

    #[tokio::test]
    async fn nobody_else_and_nothing_else_reaches_the_provider() {
        let (t, at, tok, seen) = fixture().await;
        let c = reqwest::Client::new();
        let two = worker_identity::mint(t.path(), "two").unwrap();
        for (lane, token) in [("one", ""), ("one", "wrong"), ("one", two.as_str()), ("two", tok.as_str()), ("nobody", tok.as_str()), ("one", "sk-the-servers"), ("..%2Fone", tok.as_str())] {
            let r = c.post(format!("{at}/{lane}/v1/messages")).bearer_auth(token).body("{}").send().await.unwrap();
            assert_eq!(r.status().as_u16(), 401, "{lane} {token}");
            let said = r.text().await.unwrap();
            assert!(said.contains("authentication_error") && !said.contains("sk-"), "{said}");
        }
        let old = std::mem::replace(&mut worker_identity::mint(t.path(), "one").unwrap(), String::new());
        assert_eq!(c.post(format!("{at}/one/v1/messages")).bearer_auth(&tok).body("{}").send().await.unwrap().status().as_u16(), 401, "the last launch's token still worked");
        for (m, p) in [("GET", "v1/messages"), ("POST", "v1/files"), ("GET", "v1/files"), ("GET", "v1/organizations/api_keys"), ("POST", "v1/messages/batches"),
            ("GET", "v1/models/..%2F..%2Fv1%2Ffiles"), ("GET", "v1/models/%2e%2e"), ("DELETE", "v1/models/x"), ("POST", "v1/messages%3Fx"), ("GET", "api/oauth/profile")] {
            let r = c.request(m.parse().unwrap(), format!("{at}/one/{p}")).bearer_auth(&old).body("{}").send().await.unwrap();
            assert_eq!(r.status().as_u16(), 404, "{m} {p}");
        }
        std::fs::write(t.path().join("server.env"), "ANTHROPIC_API_KEY=\n").unwrap();
        let r = c.post(format!("{at}/one/v1/messages")).bearer_auth(&old).body("{}").send().await.unwrap();
        assert_eq!(r.status().as_u16(), 503, "a cleared key is no key");
        assert!(seen.lock().unwrap().is_empty(), "something reached the provider");
    }

    #[tokio::test]
    async fn the_clis_first_question_is_answered_here() {
        let (_t, at, _, seen) = fixture().await;
        let r = reqwest::Client::new().head(format!("{at}/one/api/hello")).send().await.unwrap();
        assert_eq!(r.status().as_u16(), 200);
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_answer_comes_as_it_is_written() {
        let (_t, at, tok, _) = fixture().await;
        let from = std::time::Instant::now();
        let mut r = reqwest::Client::new().post(format!("{at}/one/v1/messages")).bearer_auth(&tok).body("slow").send().await.unwrap();
        assert_eq!(r.chunk().await.unwrap().unwrap().as_ref(), b"data: 0\n\n");
        assert!(from.elapsed().as_millis() < 2500, "the first words waited for the last ones");
        assert_eq!(r.chunk().await.unwrap().unwrap().as_ref(), b"data: 1\n\n");
    }

    #[tokio::test]
    async fn it_comes_back_when_its_port_is_free_again_and_says_when_it_is_down() {
        let t = tempfile::tempdir().unwrap();
        let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = taken.local_addr().unwrap();
        let h = tokio::spawn(listen(at, Relay { home: t.path().to_path_buf(), upstream: String::new(), client: reqwest::Client::new() }));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!listening(), "its port is somebody else's");
        drop(taken);
        for _ in 0..80 {
            if listening() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(listening());
        assert_eq!(reqwest::Client::new().head(format!("http://{at}/one/api/hello")).send().await.unwrap().status().as_u16(), 200);
        h.abort();
        let _ = h.await;
        assert!(!listening());
    }

    #[test]
    fn the_launch_names_the_token_and_never_holds_it() {
        let p = launch_prefix("one");
        assert!(p.starts_with("export ANTHROPIC_BASE_URL=http://127.0.0.1:") && p.contains("/one ANTHROPIC_AUTH_TOKEN=\"$AMUX_WORKER_TOKEN\"; "), "{p}");
    }
}
