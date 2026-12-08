//! The social verbs over an API backend (MSG-121175 phase 3,
//! docs/design/social-connectors.md): `POST /api/social/{platform}/{verb}`
//! with `{target, text?, subject?}`.
//!
//! Verbs: `comment` and `reply` (on a post or comment), `dm` (to a person),
//! `like` (a post or comment), `follow` (a person). `post` stays
//! `POST /api/social/posts`.
//!
//! Backend, per call: the platform's API when its connector has every
//! credential (Bluesky: handle and app password; Reddit: a script app), and the
//! browser otherwise. The reply's `backend` says which ran. Browser actions
//! (phase 2) are not built yet, so a call that would need one says so with 501
//! rather than pretending. Bluesky and Reddit need no browser.
//!
//! Guards, as the API pass-through (api/social_api.rs): `comment`, `reply` and
//! `dm` reach people outside, so only the owner runs one here, and a worker's is
//! refused with the approval path (`POST /api/outbound`); `like` and `follow`
//! run for anyone.
//!
//! Verdicts: social_verb_ran (platform, verb, backend), social_verb_refused,
//! social_verb_failed, social_verb_no_backend.

use super::social_api::{platform, Cred};
use axum::extract::Path;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

const OUTWARD: &[&str] = &["comment", "reply", "dm"];
const VERBS: &[&str] = &["comment", "reply", "dm", "like", "follow"];
const UA: &str = "amux/1.0 (by amux connectors)";

/// Where a backend reads its settings: server.env then the process env in
/// production; a map in tests.
pub(crate) type Lookup<'a> = &'a (dyn Fn(&str) -> Option<String> + Sync);

fn env_lookup(key: &str) -> Option<String> {
    let file = crate::config::parse_env_file(&crate::config::amux_home().join("server.env"));
    file.get(key).cloned().or_else(|| std::env::var(key).ok()).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// The API backend for this platform, when its connector has every credential.
fn api_ready(id: &str, get: Lookup) -> bool {
    match platform(id).map(|p| p.cred) {
        Some(Cred::Bluesky { handle, password }) => get(handle).is_some() && get(password).is_some(),
        Some(Cred::Reddit { client_id, secret, user, password }) => [client_id, secret, user, password].iter().all(|k| get(k).is_some()),
        _ => false,
    }
}

pub(crate) async fn verb_route(headers: HeaderMap, Path((platform_id, verb)): Path<(String, String)>, Json(body): Json<Value>) -> Response {
    let out = run(&headers, &platform_id, &verb, &body, &env_lookup).await;
    let code = StatusCode::from_u16(out.0).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (code, Json(out.1)).into_response()
}

pub(crate) async fn run(headers: &HeaderMap, platform_id: &str, verb: &str, body: &Value, get: Lookup<'_>) -> (u16, Value) {
    if !VERBS.contains(&verb) {
        return (404, json!({"error": format!("no verb {verb}"), "verbs": VERBS, "post": "POST /api/social/posts"}));
    }
    let target = body["target"].as_str().unwrap_or("").trim().to_string();
    let text = body["text"].as_str().unwrap_or("").trim().to_string();
    if target.is_empty() {
        return (400, json!({"error": format!("{verb} needs a target: a post or comment URL or id, or a person")}));
    }
    if OUTWARD.contains(&verb) && text.is_empty() {
        return (400, json!({"error": format!("{verb} needs text")}));
    }
    let who = super::social::caller(headers);
    if OUTWARD.contains(&verb) && !super::standing_approvals::is_owner_request(headers) {
        tracing::warn!(target: "amux::social", platform = platform_id, verb, caller = %who, measured = true, n_considered = 1,
            verdict = "social_verb_refused", "a worker's outward social action waits for the owner's approval");
        return (403, json!({
            "error": format!("a {verb} reaches people outside, so it waits for the owner"),
            "code": "outbound_needs_approval",
            "next": "POST /api/outbound with the exact text, where it goes and why; the owner approves it, then it is sent",
            "outbound": {"channel": platform_id, "kind": verb, "to": target, "text": text},
        }));
    }
    if !api_ready(platform_id, get) {
        let api_platform = matches!(platform_id, "bluesky" | "reddit");
        tracing::info!(target: "amux::social", platform = platform_id, verb, measured = true, n_considered = 1,
            verdict = "social_verb_no_backend", "no backend can run this social verb yet");
        return (if api_platform { 412 } else { 501 }, json!({
            "error": if api_platform {
                format!("{platform_id} is not connected: set its credentials (GET /api/connectors/{platform_id}/guide lists them)")
            } else {
                format!("{platform_id} runs this on the browser backend, which is not built yet (docs/design/social-connectors.md, phase 2)")
            },
            "backend": if api_platform { "api" } else { "browser" },
            "code": if api_platform { "no_credential" } else { "backend_not_built" },
        }));
    }
    let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(60)).build().unwrap_or_default();
    let res = match platform_id {
        "bluesky" => bluesky(&http, verb, &target, &text, get).await,
        _ => reddit(&http, verb, &target, &text, body["subject"].as_str().unwrap_or(""), get).await,
    };
    match res {
        Ok(v) => {
            tracing::info!(target: "amux::social", platform = platform_id, verb, backend = "api", caller = %who, measured = true, n_considered = 1,
                verdict = "social_verb_ran", "a social verb ran through the platform's API");
            (200, json!({"platform": platform_id, "verb": verb, "backend": "api", "result": v}))
        }
        Err(e) => {
            tracing::warn!(target: "amux::social", platform = platform_id, verb, backend = "api", error = %e, measured = true, n_considered = 1,
                verdict = "social_verb_failed", "a social verb failed at the platform's API");
            (502, json!({"platform": platform_id, "verb": verb, "backend": "api", "error": e}))
        }
    }
}

async fn json_of(r: reqwest::RequestBuilder) -> Result<Value, String> {
    let resp = r.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(format!("HTTP {}: {}", status.as_u16(), v["message"].as_str().or(v["error"].as_str()).unwrap_or("")));
    }
    Ok(v)
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// AT Protocol: a session, then records in the account's repo.
async fn bluesky(http: &reqwest::Client, verb: &str, target: &str, text: &str, get: Lookup<'_>) -> Result<Value, String> {
    let base = get("AMUX_SOCIAL_API_BASE_BLUESKY").unwrap_or_else(|| "https://bsky.social/xrpc".into());
    let s = json_of(http.post(format!("{base}/com.atproto.server.createSession"))
        .json(&json!({"identifier": get("BLUESKY_HANDLE"), "password": get("BLUESKY_APP_PASSWORD")}))).await?;
    let (jwt, me) = (s["accessJwt"].as_str().unwrap_or("").to_string(), s["did"].as_str().unwrap_or("").to_string());
    let did_of = |who: &str| {
        let who = who.trim_start_matches('@').to_string();
        let base = base.clone();
        async move {
            if who.starts_with("did:") {
                return Ok::<String, String>(who);
            }
            let v = json_of(http.get(format!("{base}/com.atproto.identity.resolveHandle")).query(&[("handle", &who)])).await?;
            v["did"].as_str().map(str::to_string).ok_or_else(|| format!("no did for {who}"))
        }
    };
    // A post: at://did/app.bsky.feed.post/rkey, or https://bsky.app/profile/<who>/post/<rkey>.
    let post_ref = || async {
        let uri = if let Some(rest) = target.strip_prefix("https://bsky.app/profile/") {
            let (who, rkey) = rest.split_once("/post/").ok_or("a bsky.app post URL ends in /post/<id>")?;
            format!("at://{}/app.bsky.feed.post/{}", did_of(who).await?, rkey.trim_end_matches('/'))
        } else {
            target.to_string()
        };
        let v = json_of(http.get(format!("{base}/app.bsky.feed.getPosts")).bearer_auth(&jwt).query(&[("uris", &uri)])).await?;
        let p = &v["posts"][0];
        let cid = p["cid"].as_str().ok_or_else(|| format!("no post at {uri}"))?.to_string();
        let root = p["record"]["reply"]["root"].clone();
        Ok::<(Value, Value), String>((json!({"uri": uri, "cid": cid}), root))
    };
    let create = |collection: &str, record: Value| {
        json_of(http.post(format!("{base}/com.atproto.repo.createRecord")).bearer_auth(&jwt)
            .json(&json!({"repo": me, "collection": collection, "record": record})))
    };
    match verb {
        "comment" | "reply" => {
            let (parent, root) = post_ref().await?;
            let root = if root.is_object() { root } else { parent.clone() };
            create("app.bsky.feed.post", json!({"$type": "app.bsky.feed.post", "text": text, "createdAt": now_rfc3339(),
                "reply": {"root": root, "parent": parent}})).await
        }
        "like" => {
            let (subject, _) = post_ref().await?;
            create("app.bsky.feed.like", json!({"$type": "app.bsky.feed.like", "subject": subject, "createdAt": now_rfc3339()})).await
        }
        "follow" => {
            let did = did_of(target).await?;
            create("app.bsky.graph.follow", json!({"$type": "app.bsky.graph.follow", "subject": did, "createdAt": now_rfc3339()})).await
        }
        _ => {
            let did = did_of(target).await?;
            let proxy = ("atproto-proxy", "did:web:api.bsky.chat#bsky_chat");
            let c = json_of(http.get(format!("{base}/chat.bsky.convo.getConvoForMembers")).bearer_auth(&jwt).header(proxy.0, proxy.1)
                .query(&[("members", &did)])).await?;
            let convo = c["convo"]["id"].as_str().ok_or("no conversation")?.to_string();
            json_of(http.post(format!("{base}/chat.bsky.convo.sendMessage")).bearer_auth(&jwt).header(proxy.0, proxy.1)
                .json(&json!({"convoId": convo, "message": {"text": text}}))).await
        }
    }
}

/// A Reddit fullname from a URL or an id: t3_ for a post, t1_ for a comment.
fn reddit_fullname(target: &str) -> Result<String, String> {
    if target.starts_with("t1_") || target.starts_with("t3_") {
        return Ok(target.to_string());
    }
    // A copied URL carries ?context=3 or #anchor; the ids are in the path.
    let path = target.split(['?', '#']).next().unwrap_or(target);
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let i = parts.iter().position(|p| *p == "comments").ok_or("a Reddit target is a t3_/t1_ id or a /comments/ URL")?;
    match (parts.get(i + 1), parts.get(i + 3)) {
        (_, Some(c)) if c.len() > 3 => Ok(format!("t1_{c}")),
        (Some(p), _) => Ok(format!("t3_{p}")),
        _ => Err("no post id in that URL".into()),
    }
}

async fn reddit(http: &reqwest::Client, verb: &str, target: &str, text: &str, subject: &str, get: Lookup<'_>) -> Result<Value, String> {
    let base = get("AMUX_SOCIAL_API_BASE_REDDIT").unwrap_or_else(|| "https://oauth.reddit.com".into());
    let token_url = get("AMUX_SOCIAL_API_TOKEN_REDDIT").unwrap_or_else(|| "https://www.reddit.com/api/v1/access_token".into());
    let (id, secret, user, pw) = (get("REDDIT_CLIENT_ID").unwrap_or_default(), get("REDDIT_CLIENT_SECRET"), get("REDDIT_USERNAME").unwrap_or_default(), get("REDDIT_PASSWORD").unwrap_or_default());
    let t = json_of(http.post(token_url).basic_auth(id, secret).header("User-Agent", UA)
        .form(&[("grant_type", "password"), ("username", user.as_str()), ("password", pw.as_str())])).await?;
    let token = t["access_token"].as_str().ok_or("no Reddit token")?.to_string();
    let post = |path: &str, form: Vec<(&str, String)>| {
        json_of(http.post(format!("{base}{path}")).bearer_auth(&token).header("User-Agent", UA).form(&form))
    };
    let v = match verb {
        "comment" | "reply" => post("/api/comment", vec![("api_type", "json".into()), ("thing_id", reddit_fullname(target)?), ("text", text.into())]).await?,
        "like" => post("/api/vote", vec![("id", reddit_fullname(target)?), ("dir", "1".into())]).await?,
        "follow" => post("/api/subscribe", vec![("action", "sub".into()), ("sr_name", format!("u_{}", target.trim_start_matches("u/").trim_start_matches('@')))]).await?,
        _ => {
            let subj = if subject.is_empty() { text.chars().take(60).collect::<String>() } else { subject.to_string() };
            post("/api/compose", vec![("api_type", "json".into()), ("to", target.trim_start_matches("u/").into()), ("subject", subj), ("text", text.into())]).await?
        }
    };
    // Reddit answers 200 with its errors inside.
    if let Some(errs) = v["json"]["errors"].as_array().filter(|e| !e.is_empty()) {
        return Err(format!("Reddit refused it: {}", Value::Array(errs.clone())));
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    type Seen = Arc<Mutex<Vec<(String, String)>>>;

    async fn fake() -> (String, Seen) {
        let seen: Seen = Arc::default();
        let s = seen.clone();
        let app = Router::new().fallback(move |req: Request<Body>| {
            let s = s.clone();
            async move {
                let path = req.uri().path().to_string();
                let q = req.uri().query().unwrap_or("").to_string();
                let b = axum::body::to_bytes(req.into_body(), 1 << 20).await.unwrap_or_default();
                s.lock().unwrap().push((path.clone(), format!("{q}|{}", String::from_utf8_lossy(&b))));
                let v = match path.as_str() {
                    "/xrpc/com.atproto.server.createSession" => json!({"accessJwt": "jwt", "did": "did:plc:me"}),
                    "/xrpc/com.atproto.identity.resolveHandle" => json!({"did": "did:plc:them"}),
                    "/xrpc/app.bsky.feed.getPosts" => json!({"posts": [{"cid": "cid1", "record": {}}]}),
                    "/xrpc/chat.bsky.convo.getConvoForMembers" => json!({"convo": {"id": "c1"}}),
                    "/token" => json!({"access_token": "rtok"}),
                    _ => json!({"ok": true, "json": {"errors": []}}),
                };
                Json(v)
            }
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    fn owner() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("x-amux-approver", "dashboard".parse().unwrap());
        h
    }

    fn worker() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("x-amux-session", "social-media".parse().unwrap());
        h
    }

    #[tokio::test]
    async fn bluesky_verbs_run_on_the_api_and_say_so() {
        let (base, seen) = fake().await;
        let m: HashMap<&str, String> = HashMap::from([
            ("BLUESKY_HANDLE", "amux.bsky.social".into()), ("BLUESKY_APP_PASSWORD", "pw".into()),
            ("AMUX_SOCIAL_API_BASE_BLUESKY", format!("{base}/xrpc")),
        ]);
        let get = |k: &str| m.get(k).cloned();
        let (st, v) = run(&worker(), "bluesky", "like", &json!({"target": "https://bsky.app/profile/them.bsky.social/post/abc"}), &get).await;
        assert_eq!((st, v["backend"].as_str()), (200, Some("api")), "{v}");
        let calls = seen.lock().unwrap().clone();
        let like = calls.iter().find(|(p, _)| p == "/xrpc/com.atproto.repo.createRecord").expect("a record was created");
        assert!(like.1.contains("app.bsky.feed.like") && like.1.contains("at://did:plc:them/app.bsky.feed.post/abc") && like.1.contains("cid1"), "{like:?}");

        // A worker's reply waits for the owner, and nothing is sent.
        seen.lock().unwrap().clear();
        let (st, v) = run(&worker(), "bluesky", "reply", &json!({"target": "at://did:plc:them/app.bsky.feed.post/abc", "text": "hi"}), &get).await;
        assert_eq!((st, v["code"].as_str()), (403, Some("outbound_needs_approval")), "{v}");
        assert!(seen.lock().unwrap().is_empty());

        // The owner's reply is a post with reply refs; a DM goes through the chat proxy.
        let (st, _) = run(&owner(), "bluesky", "reply", &json!({"target": "at://did:plc:them/app.bsky.feed.post/abc", "text": "hi"}), &get).await;
        assert_eq!(st, 200);
        let (st, _) = run(&owner(), "bluesky", "dm", &json!({"target": "them.bsky.social", "text": "hello"}), &get).await;
        assert_eq!(st, 200);
        let calls = seen.lock().unwrap().clone();
        assert!(calls.iter().any(|(p, b)| p == "/xrpc/com.atproto.repo.createRecord" && b.contains("\"reply\"") && b.contains("\"text\":\"hi\"")), "{calls:?}");
        assert!(calls.iter().any(|(p, b)| p == "/xrpc/chat.bsky.convo.sendMessage" && b.contains("\"convoId\":\"c1\"")), "{calls:?}");
    }

    #[tokio::test]
    async fn reddit_verbs_run_on_the_api_and_an_unconnected_platform_says_why() {
        let (base, seen) = fake().await;
        let m: HashMap<&str, String> = HashMap::from([
            ("REDDIT_CLIENT_ID", "id".into()), ("REDDIT_CLIENT_SECRET", "s".into()), ("REDDIT_USERNAME", "amux".into()), ("REDDIT_PASSWORD", "pw".into()),
            ("AMUX_SOCIAL_API_BASE_REDDIT", base.clone()), ("AMUX_SOCIAL_API_TOKEN_REDDIT", format!("{base}/token")),
        ]);
        let get = |k: &str| m.get(k).cloned();
        let (st, v) = run(&worker(), "reddit", "like", &json!({"target": "https://www.reddit.com/r/rust/comments/abc123/a_title/"}), &get).await;
        assert_eq!((st, v["backend"].as_str()), (200, Some("api")), "{v}");
        let (st, _) = run(&owner(), "reddit", "comment", &json!({"target": "t3_abc123", "text": "nice"}), &get).await;
        assert_eq!(st, 200);
        let calls = seen.lock().unwrap().clone();
        assert!(calls.iter().any(|(p, b)| p == "/api/vote" && b.contains("id=t3_abc123") && b.contains("dir=1")), "{calls:?}");
        assert!(calls.iter().any(|(p, b)| p == "/api/comment" && b.contains("thing_id=t3_abc123") && b.contains("text=nice")), "{calls:?}");

        let none = |_: &str| None;
        let (st, v) = run(&worker(), "reddit", "like", &json!({"target": "t3_x"}), &none).await;
        assert_eq!((st, v["code"].as_str(), v["backend"].as_str()), (412, Some("no_credential"), Some("api")), "{v}");
        let (st, v) = run(&worker(), "x", "like", &json!({"target": "123"}), &none).await;
        assert_eq!((st, v["code"].as_str(), v["backend"].as_str()), (501, Some("backend_not_built"), Some("browser")), "{v}");
        let (st, _) = run(&worker(), "reddit", "nope", &json!({"target": "t3_x"}), &none).await;
        assert_eq!(st, 404);
    }

    #[test]
    fn reddit_targets_become_fullnames() {
        assert_eq!(reddit_fullname("https://www.reddit.com/r/rust/comments/abc123/title/").unwrap(), "t3_abc123");
        assert_eq!(reddit_fullname("https://www.reddit.com/r/rust/comments/abc123/title/def456/").unwrap(), "t1_def456");
        assert_eq!(reddit_fullname("https://www.reddit.com/r/rust/comments/abc123/title/def456/?context=3").unwrap(), "t1_def456", "a query is not the comment id");
        assert_eq!(reddit_fullname("https://www.reddit.com/r/rust/comments/abc123/title/def456?context=3").unwrap(), "t1_def456");
        assert_eq!(reddit_fullname("https://www.reddit.com/r/rust/comments/abc123/title/?utm_source=share").unwrap(), "t3_abc123");
        assert_eq!(reddit_fullname("t1_zz").unwrap(), "t1_zz");
        assert!(reddit_fullname("https://example.com/x").is_err());
    }
}
