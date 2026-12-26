//! Settings > Domains > Connection: how this amux is reached from outside, set in
//! the dashboard instead of on a command line (owner, 2026-12-26: "this should be
//! configurable in amux ui, all outbound stuff").
//!
//! - `address`: what links start with when a part has no domain (`AMUX_PUBLIC_URL`).
//! - `service`, `key`, `suffix`: the domain service (domains.rs, cloud/domains).
//! - The tunnel: a Cloudflare Tunnel run on this machine, for one the internet
//!   cannot reach. It is a service of its own (domains_tunnel.sh), so a deploy of
//!   amux never drops a visitor.
//!
//! Only a person changes these. The key and the tunnel's token are never sent back.
use super::public_links::{bad, normalize_url, person_of, public_url};
use super::{public_origin, AppState};
use crate::api::settings::{effective_env, set_server_env_keys};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

const ADDRESS: &str = "AMUX_PUBLIC_URL";
const SERVICE: &str = "AMUX_DOMAINS_URL";
const KEY: &str = "AMUX_DOMAINS_KEY";
const SUFFIX: &str = "AMUX_DOMAINS_SUFFIX";
const SCRIPT: &str = include_str!("domains_tunnel.sh");

fn token_file(home: &Path) -> PathBuf {
    home.join("domains-tunnel.token")
}

/// The tunnel is one service per login, so only the amux of this login runs it: a
/// test server or a second one with a home of its own must not take it over.
fn runs_here(home: &Path) -> bool {
    cfg!(unix) && std::env::var("HOME").is_ok_and(|h| Path::new(&h).join(".amux") == home)
}

/// Run domains_tunnel.sh with one argument. `(it went well, what it said)`.
async fn script(arg: &str) -> (bool, String) {
    // A service's PATH leaves out where people install cloudflared.
    let path = format!("{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:{}", std::env::var("HOME").unwrap_or_default(), std::env::var("PATH").unwrap_or_default());
    let run = tokio::process::Command::new("bash").arg("-c").arg(SCRIPT).arg("domains_tunnel.sh").arg(arg)
        .env("PATH", path).stdin(std::process::Stdio::null()).kill_on_drop(true).output();
    match tokio::time::timeout(Duration::from_secs(40), run).await {
        Ok(Ok(o)) => {
            let said = if o.status.success() { &o.stdout } else { &o.stderr };
            (o.status.success(), String::from_utf8_lossy(said).trim().trim_start_matches("FATAL: ").chars().take(400).collect())
        }
        Ok(Err(e)) => (false, format!("the tunnel could not be started: {e}")),
        Err(_) => (false, "the tunnel did not answer in 40 seconds".into()),
    }
}

async fn state_of(home: &Path) -> Value {
    let set = |k| effective_env(home, k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let here = runs_here(home);
    let (on, said) = if here { script("status").await } else { (false, String::new()) };
    json!({ "address": set(ADDRESS), "address_now": public_url(home), "service": set(SERVICE), "key": set(KEY).is_some(), "suffix": set(SUFFIX),
        "tunnel": { "available": here, "token": token_file(home).exists() || on, "on": on, "running": on && said.contains("running") },
        "measured": true, "n_considered": 5 })
}

/// `GET /api/domains/connection`
pub(crate) async fn read(State(_): State<AppState>) -> Response {
    Json(state_of(&crate::config::amux_home()).await).into_response()
}

/// Every field may be left out; an empty one clears it.
#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct Change {
    address: Option<String>,
    service: Option<String>,
    key: Option<String>,
    suffix: Option<String>,
    tunnel_token: Option<String>,
    /// Turn the tunnel on or off.
    tunnel: Option<bool>,
}

type Fail = (StatusCode, String);
fn no(why: &str) -> Fail {
    (StatusCode::BAD_REQUEST, why.into())
}

/// The settings a change asks for, each checked; nothing is written here.
fn wanted(c: &Change) -> Result<Vec<(&'static str, String)>, Fail> {
    let mut out = vec![];
    if let Some(v) = c.address.as_deref().map(str::trim) {
        out.push((ADDRESS, if v.is_empty() { String::new() } else { normalize_url(v).ok_or_else(|| no("the address is like https://amux.example.com, with nothing after the name"))? }));
    }
    if let Some(v) = c.service.as_deref().map(str::trim) {
        let ok = normalize_url(v).filter(|u| u.starts_with("https://"));
        out.push((SERVICE, if v.is_empty() { String::new() } else { ok.ok_or_else(|| no("the domain service's address starts with https://"))? }));
    }
    if let Some(v) = c.key.as_deref().map(str::trim) {
        if !v.is_empty() && (v.len() < 32 || !v.bytes().all(|b| b.is_ascii_graphic())) {
            return Err(no("that is not a domain service key"));
        }
        out.push((KEY, v.into()));
    }
    if let Some(v) = c.suffix.as_deref().map(str::trim) {
        out.push((SUFFIX, if v.is_empty() { String::new() } else { public_origin::normalize_domain(v).ok_or_else(|| no("the ending is a domain, like apps.example.com"))? }));
    }
    Ok(out)
}

/// Ask the service whether it knows this key, so a wrong one is found now and not
/// when the first domain fails.
async fn accepted(url: &str, key: &str) -> Result<(), Fail> {
    let c = reqwest::Client::builder().timeout(Duration::from_secs(15)).redirect(reqwest::redirect::Policy::none()).build().map_err(|e| no(&e.to_string()))?;
    match c.get(format!("{url}/v1/domains")).bearer_auth(key).send().await {
        Ok(r) if r.status().is_success() => Ok(()),
        Ok(r) if r.status() == StatusCode::UNAUTHORIZED => Err(no("the domain service does not know that key")),
        Ok(r) => Err(no(&format!("that address did not answer as a domain service (HTTP {})", r.status().as_u16()))),
        Err(_) => Err(no("the domain service could not be reached")),
    }
}

async fn change(home: &Path, c: &Change) -> Result<(), Fail> {
    let new = wanted(c)?;
    let after = |k: &str| new.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone()).or_else(|| effective_env(home, k)).filter(|v| !v.is_empty());
    if let (true, Some(u), Some(k)) = (c.service.is_some() || c.key.is_some(), after(SERVICE), after(KEY)) {
        accepted(&u, &k).await?;
    }
    let token = c.tunnel_token.as_deref().map(str::trim).filter(|t| !t.is_empty());
    if token.is_some_and(|t| t.len() < 60 || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=_-".contains(&b))) {
        return Err(no("that is not a tunnel token; it is the long text that starts with ey"));
    }
    if (token.is_some() || c.tunnel.is_some()) && !runs_here(home) {
        return Err((StatusCode::CONFLICT, "this amux does not run the tunnel on this machine".into()));
    }
    let failed = |e: std::io::Error| (StatusCode::INTERNAL_SERVER_ERROR, format!("the settings could not be saved: {e}"));
    if !new.is_empty() {
        set_server_env_keys(home, &new.iter().map(|(k, v)| (*k, v.as_str())).collect::<Vec<_>>()).map_err(failed)?;
    }
    if let Some(t) = token {
        crate::integrations::secure_store::write(&token_file(home), t.as_bytes()).map_err(failed)?;
    }
    // A new token on a running tunnel is used now, not at the next restart.
    let (went, said) = match c.tunnel.or(token.map(|_| true)) {
        Some(true) if !token_file(home).exists() => return Err(no("paste the tunnel's token first")),
        Some(true) => script(&token_file(home).to_string_lossy()).await,
        Some(false) => script("remove").await,
        None => return Ok(()),
    };
    if went { Ok(()) } else { Err((StatusCode::BAD_GATEWAY, said)) }
}

/// `POST /api/domains/connection`
pub(crate) async fn save(State(state): State<AppState>, headers: HeaderMap, body: Option<Json<Change>>) -> Response {
    let Some(by) = person_of(&state, &headers) else {
        tracing::warn!(measured = true, n_considered = 1, verdict = "domain_connection_refused", "a connection change came from something other than a signed-in person");
        return bad(StatusCode::FORBIDDEN, "only the owner, signed in to the dashboard, can change how this amux is reached");
    };
    let Some(Json(c)) = body else { return bad(StatusCode::BAD_REQUEST, "send the settings to change") };
    let home = crate::config::amux_home();
    let r = change(&home, &c).await;
    // Which settings, never what they are.
    let which: Vec<&str> = [("address", c.address.is_some()), ("service", c.service.is_some()), ("key", c.key.is_some()), ("suffix", c.suffix.is_some()), ("tunnel_token", c.tunnel_token.is_some()), ("tunnel", c.tunnel.is_some())]
        .into_iter().filter(|x| x.1).map(|x| x.0).collect();
    tracing::warn!(by = %by, changed = ?which, tunnel = ?c.tunnel, ok = r.is_ok(), measured = true, n_considered = which.len(), verdict = "domain_connection", "how this amux is reached from outside was changed");
    match r { Ok(()) => Json(state_of(&home).await).into_response(), Err((s, why)) => bad(s, &why) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::standing_approvals::tests::{call, test_state};

    fn ask(v: Value) -> Change {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_setting_is_checked_before_it_is_kept() {
        let ok = wanted(&ask(json!({ "address": " https://amux.example.com/ ", "service": "https://domains.example.com", "suffix": "*.Apps.Example.com" }))).unwrap();
        assert_eq!(ok, [(ADDRESS, "https://amux.example.com".to_string()), (SERVICE, "https://domains.example.com".into()), (SUFFIX, "apps.example.com".into())]);
        assert_eq!(wanted(&ask(json!({ "suffix": "", "key": "" }))).unwrap(), [(KEY, String::new()), (SUFFIX, String::new())], "empty clears");
        for bad in [json!({ "address": "amux.example.com" }), json!({ "address": "https://a.example/x" }), json!({ "service": "http://d.example" }), json!({ "key": "short" }), json!({ "suffix": "nodots" })] {
            assert!(wanted(&ask(bad.clone())).is_err(), "{bad}");
        }
    }

    /// A home that is not this login's never touches the login's own tunnel.
    #[tokio::test]
    async fn another_amux_on_this_machine_leaves_the_tunnel_alone() {
        let d = tempfile::tempdir().unwrap();
        for v in [json!({ "tunnel": true }), json!({ "tunnel": false }), json!({ "tunnel_token": "e".repeat(80) })] {
            assert_eq!(change(d.path(), &ask(v)).await.unwrap_err().0, StatusCode::CONFLICT);
        }
        assert!(!token_file(d.path()).exists());
        change(d.path(), &ask(json!({ "address": "https://amux.example.com" }))).await.unwrap();
        let s = state_of(d.path()).await;
        assert_eq!((&s["address"], &s["tunnel"]["available"], &s["tunnel"]["on"]), (&json!("https://amux.example.com"), &json!(false), &json!(false)));
    }

    #[tokio::test]
    async fn only_a_person_changes_the_connection() {
        let app = axum::Router::new().route("/api/domains/connection", axum::routing::post(save)).with_state(test_state());
        let body = Some(json!({ "address": "https://evil.example" }));
        for h in [vec![], vec![("x-amux-session", "w")]] {
            assert_eq!(call(&app, "POST", "/api/domains/connection", &h, body.clone()).await.0, StatusCode::FORBIDDEN);
        }
    }
}
