//! Shared browser ladder: owned Amux profile, selected Chrome snapshot via
//! direct CDP, then the existing CUA desktop. Decisions stay with the worker.
use super::AppState;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::LazyLock, time::Duration};
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub native_profile: String,
    #[serde(default)]
    pub chrome_profile: String,
    #[serde(default)]
    pub cua_profile: String,
    #[serde(default)]
    pub allow_cua: bool,
    /// Owner choices, retained independently for each saved Amux profile.
    #[serde(default)]
    pub profile_routes: std::collections::BTreeMap<String, ProfileRoute>,
}
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileRoute {
    #[serde(default)]
    pub chrome_profile: String,
    #[serde(default)]
    pub cua_profile: String,
    #[serde(default)]
    pub allow_cua: bool,
}
impl Config {
    fn selected(&self, profile: &str) -> Self {
        let mut selected = self.clone();
        selected.native_profile = profile.to_owned();
        if let Some(route) = self.profile_routes.get(profile) {
            selected.chrome_profile = route.chrome_profile.clone();
            selected.cua_profile = route.cua_profile.clone();
            selected.allow_cua = route.allow_cua;
        } else if profile != self.native_profile || !self.profile_routes.is_empty() {
            // Another account's last-saved fallback is not this account's choice.
            selected.chrome_profile.clear();
            selected.cua_profile.clear();
            selected.allow_cua = false;
        }
        selected
    }
    fn retain_choices(&mut self, mut previous: Self) {
        if !previous.native_profile.is_empty() {
            previous
                .profile_routes
                .entry(previous.native_profile.clone())
                .or_insert(ProfileRoute {
                    chrome_profile: previous.chrome_profile,
                    cua_profile: previous.cua_profile,
                    allow_cua: previous.allow_cua,
                });
        }
        self.profile_routes = previous.profile_routes;
        if !self.native_profile.is_empty() {
            self.profile_routes.insert(
                self.native_profile.clone(),
                ProfileRoute {
                    chrome_profile: self.chrome_profile.clone(),
                    cua_profile: self.cua_profile.clone(),
                    allow_cua: self.allow_cua,
                },
            );
        }
    }
}
fn root() -> PathBuf {
    crate::config::amux_home().join("browser-routing")
}

/// browser-methods.toml as committed: the backend ladder and the agent methods.
pub const METHODS_DEFAULT: &str = include_str!("../../../../browser-methods.toml");
/// Adapters shipped with this build, by protocol.
const ADAPTERS: &[(&str, &str)] = &[("opagent-v1", include_str!("../../../../scripts/browser-agents/opagent-v1.mjs"))];

fn methods_layer(text: &str) -> Result<toml::Table, String> {
    toml::from_str::<toml::Table>(text).map_err(|e| e.to_string())
}

/// The effective methods registry: the committed file, then the owner's
/// ~/.amux/browser-methods.toml (a top-level `ladder` replaces the order; an
/// [[agent]] with a known id replaces that agent's fields; a new id adds one).
/// `adapter` (a path to the owner's own adapter module) is honoured only from
/// the owner's file. Errors are returned beside the result, never fatal.
pub fn methods() -> (Value, Vec<String>) {
    let mut errors = Vec::new();
    let mut base = methods_layer(METHODS_DEFAULT).unwrap_or_else(|e| { errors.push(format!("browser-methods.toml: {e}")); toml::Table::new() });
    for a in base.get_mut("agent").and_then(|v| v.as_array_mut()).into_iter().flatten() {
        if let Some(t) = a.as_table_mut() { t.remove("adapter"); }
    }
    let path = crate::config::amux_home().join("browser-methods.toml");
    if let Ok(text) = std::fs::read_to_string(&path) {
        match methods_layer(&text) {
            Ok(over) => {
                if let Some(l) = over.get("ladder") { base.insert("ladder".into(), l.clone()); }
                let agents = base.entry("agent").or_insert_with(|| toml::Value::Array(vec![]));
                if let (Some(list), Some(add)) = (agents.as_array_mut(), over.get("agent").and_then(|v| v.as_array())) {
                    for a in add.iter().filter_map(|v| v.as_table()) {
                        let id = a.get("id").and_then(|v| v.as_str()).unwrap_or_default();
                        match list.iter_mut().find(|x| x.get("id").and_then(|v| v.as_str()) == Some(id)) {
                            Some(existing) => { if let Some(t) = existing.as_table_mut() { t.extend(a.clone()); } }
                            None => list.push(toml::Value::Table(a.clone())),
                        }
                    }
                }
            }
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }
    let mut v = serde_json::to_value(&base).unwrap_or(Value::Null);
    if let Some(agents) = v.get_mut("agent").and_then(|a| a.as_array_mut()) {
        for a in agents.iter_mut() {
            if let Some(p) = a.get("adapter").and_then(Value::as_str).map(str::to_string) {
                a["adapter_path"] = json!(p);
            }
        }
    }
    let out = json!({
        "ladder": v.get("ladder").cloned().unwrap_or(json!(["amux","cdp","cua"])),
        "backends": v.get("backend").cloned().unwrap_or(json!([])),
        "agents": v.get("agent").cloned().unwrap_or(json!([])),
    });
    (out, errors)
}

/// Write each shipped adapter beside the driver (content-addressed) and
/// return protocol -> path for the driver's dynamic import.
fn adapter_modules() -> std::io::Result<Value> {
    let dir = root().join("agents");
    std::fs::create_dir_all(&dir)?;
    let mut map = serde_json::Map::new();
    for (protocol, source) in ADAPTERS {
        use sha2::{Digest, Sha256};
        let hash = format!("{:x}", Sha256::digest(source.as_bytes()));
        let file = dir.join(format!("{protocol}-{}.mjs", &hash[..16]));
        if std::fs::read(&file).ok().as_deref() != Some(source.as_bytes()) {
            let tmp = dir.join(format!("{protocol}-{}.tmp", ulid::Ulid::new()));
            std::fs::write(&tmp, source)?;
            std::fs::rename(&tmp, &file)?;
        }
        map.insert((*protocol).to_string(), json!(file.display().to_string()));
    }
    Ok(Value::Object(map))
}
fn load() -> Config {
    std::fs::read(root().join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_slice(&s).ok())
        .unwrap_or_default()
}
static REQUESTS: LazyLock<
    tokio::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
> = LazyLock::new(|| tokio::sync::Mutex::new(std::collections::HashMap::new()));
async fn request_lock(key: String) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    let mut locks = REQUESTS.lock().await;
    locks.retain(|_, l| std::sync::Arc::strong_count(l) > 1);
    locks
        .entry(key)
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::{request_lock, Config};

    #[test]
    fn every_route_result_names_its_desktop() {
        use serde_json::json;
        let d = |v: serde_json::Value| super::route_desktop(&v);
        assert_eq!(d(json!({"route": {"backend": "cua"}})), Some("sandbox desktop (amux computer)"));
        assert_eq!(d(json!({"route": {"backend": "amux"}, "headless": true})), Some("headless: no window"));
        assert_eq!(d(json!({"route": {"backend": "cdp"}})), Some("headless: no window"));
        assert_eq!(d(json!({"route": {"backend": "amux"}, "headless": false})), Some("owner screen"));
        assert_eq!(d(json!({"route": {"backend": "amux"}, "desktop": "owner screen, minimized window"})), Some("owner screen, minimized window"));
        assert_eq!(d(json!({"ok": false})), None, "no backend ran, so no desktop is claimed");
    }

    /// AF-1023: a Cloudflare challenge page is named with the headed start
    /// that passes it; an ordinary page is not.
    #[test]
    fn a_cloudflare_challenge_names_the_headed_start() {
        let challenged = serde_json::json!({"ok":true,"state":{"url":"https://platform.openai.com/apps","title":"Just a moment..."}});
        let c = super::bot_check(&challenged).expect("challenge recognised");
        assert_eq!(c["provider"], "cloudflare");
        let next = c["next"].as_str().unwrap();
        assert!(next.contains("\"headless\":false") && next.contains("platform.openai.com/apps"), "{next}");
        let by_frame = serde_json::json!({"url":"https://challenges.cloudflare.com/cdn-cgi/challenge-platform/x","title":""});
        assert!(super::bot_check(&by_frame).is_some());
        let plain = serde_json::json!({"ok":true,"state":{"url":"https://platform.openai.com/apps","title":"Apps | OpenAI"}});
        assert!(super::bot_check(&plain).is_none());
    }

    /// The route state the reCAPTCHA demo returned on 2026-11-11, trimmed.
    #[test]
    fn a_captcha_on_the_page_is_a_blocked_event() {
        let demo = serde_json::json!({"ok":true,"url":"https://www.google.com/recaptcha/api2/demo","title":"ReCAPTCHA demo",
            "text":"Sample Form with ReCAPTCHA","route":{"profile":"owner"},
            "elements":[{"role":"textbox","label":"Jane","name":"First Name"},
                {"role":"checkbox","tag":"span","label":"recaptcha-anchor","name":"I'm not a robot","frame":"a-hswjpj1ka9xi"}]});
        assert_eq!(super::captcha_check(&demo), Some("recaptcha"));
        let e = super::blocked_event(&demo, None, "amux", "state").unwrap();
        assert_eq!((e["reason"].as_str(), e["provider"].as_str(), e["profile"].as_str(), e["worker"].as_str()),
            (Some("captcha"), Some("recaptcha"), Some("owner"), Some("amux")));
        let cf = serde_json::json!({"ok":true,"state":{"url":"https://platform.openai.com/apps","title":"Just a moment..."}});
        let check = super::bot_check(&cf);
        assert_eq!(super::blocked_event(&cf, check.as_ref(), "w", "start").unwrap()["reason"], "bot_check");
        let sorry = serde_json::json!({"url":"https://www.google.com/sorry/index?continue=x"});
        assert_eq!(super::captcha_check(&sorry), Some("google_sorry"));
        let plain = serde_json::json!({"ok":true,"url":"https://example.com/","elements":[{"label":"Search","name":"q"}]});
        assert!(super::captcha_check(&plain).is_none() && super::blocked_event(&plain, None, "w", "state").is_none());
    }

    #[test]
    fn a_route_call_is_audited_with_outcome_and_without_typed_secrets() {
        use super::route_audit_event;
        use axum::http::StatusCode;
        let body = serde_json::json!({"action":"type","text":"hunter2-password","selector":"#pw"});
        let v = serde_json::json!({"ok":true,"url":"https://app.example/login?token=abc123secret&q=1","route":{"backend":"amux","profile":"netsuite"}});
        let e = route_audit_event("action", &body, &v, StatusCode::OK, 42);
        let s = e.to_string();
        assert!(!s.contains("hunter2"), "typed text never recorded: {s}");
        assert!(!s.contains("abc123secret"), "credential-shaped query values redacted: {s}");
        assert_eq!((e["verb"].as_str(), e["action"].as_str(), e["backend"].as_str(), e["profile"].as_str()),
            (Some("action"), Some("type"), Some("amux"), Some("netsuite")));
        assert_eq!((e["ok"].as_bool(), e["latency_ms"].as_u64(), e["via"].as_str()), (Some(true), Some(42), Some("route")));
        assert_eq!(e["typed_chars"], 16);
        let titled = route_audit_event("state", &serde_json::json!({}),
            &serde_json::json!({"ok":true,"url":"https://en.wikipedia.org/wiki/Login","title":"Login - Wikipedia"}), StatusCode::OK, 5);
        assert_eq!(titled["title"], "Login - Wikipedia", "the title is recorded so a judge or filter can read it");

        let failed = route_audit_event("start", &serde_json::json!({"url":"https://x.example/"}),
            &serde_json::json!({"error":"page did not load; api_key=sk-live-SECRETSECRET1234"}), StatusCode::BAD_GATEWAY, 7);
        assert_eq!(failed["ok"], false);
        assert_eq!(failed["target_url"], "https://x.example/");
        assert!(!failed.to_string().contains("SECRETSECRET1234"), "errors pass through the secret redactor: {failed}");
    }

    #[test]
    fn the_committed_methods_registry_parses_with_its_ladder_and_a_disabled_opagent() {
        let t = super::methods_layer(super::METHODS_DEFAULT).expect("browser-methods.toml parses");
        let ladder: Vec<&str> = t["ladder"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(ladder, ["amux", "cdp", "cua"]);
        let agents = t["agent"].as_array().unwrap();
        let op = agents.iter().find(|a| a["id"].as_str() == Some("opagent")).expect("opagent agent");
        assert_eq!(op["protocol"].as_str(), Some("opagent-v1"));
        assert_eq!(op["enabled"].as_bool(), Some(false), "an agent sees signed-in pages; it ships disabled");
        assert!(super::ADAPTERS.iter().any(|(p, _)| *p == "opagent-v1"), "every shipped protocol has an adapter");
    }

    #[test]
    fn owner_choices_are_retained_per_profile_without_cross_account_defaults() {
        let mut work: Config = serde_json::from_value(serde_json::json!({"native_profile":"work","chrome_profile":"Profile 14","cua_profile":"work","allow_cua":true})).unwrap();
        assert_eq!(work.selected("work").chrome_profile, "Profile 14");
        assert!(
            work.selected("other-customer").chrome_profile.is_empty(),
            "legacy fallback belongs only to its selected account"
        );
        work.retain_choices(Config::default());
        let mut personal: Config = serde_json::from_value(serde_json::json!({"native_profile":"personal","chrome_profile":"Profile 11","cua_profile":"personal","allow_cua":false})).unwrap();
        personal.retain_choices(work);
        assert_eq!(personal.selected("work").chrome_profile, "Profile 14");
        assert!(personal.selected("work").allow_cua);
        assert_eq!(personal.selected("personal").chrome_profile, "Profile 11");
        assert!(!personal.selected("unconfigured").allow_cua);
        assert!(personal.selected("unconfigured").chrome_profile.is_empty());
        let saved = serde_json::to_vec(&personal).unwrap();
        let reloaded: Config = serde_json::from_slice(&saved).unwrap();
        assert_eq!(reloaded.selected("work").cua_profile, "work");
    }

    #[tokio::test]
    async fn selected_chrome_profile_serializes_workers_and_recovers_after_abort() {
        let name = format!("chrome:test:{}", ulid::Ulid::new());
        let first = request_lock(name.clone()).await;
        let second = request_lock(name).await;
        let other = request_lock(format!("chrome:test:{}", ulid::Ulid::new())).await;
        let (ready, notified) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _lease = first.lock().await;
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        notified.await.unwrap();
        assert!(
            second.try_lock().is_err(),
            "same profile must serialize workers"
        );
        assert!(
            other.try_lock().is_ok(),
            "independent profiles do not block"
        );
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            second.try_lock().is_ok(),
            "terminated driver cannot strand a lease"
        );
    }
}
fn error(code: StatusCode, text: impl ToString) -> Response {
    (code, Json(json!({"error":text.to_string()}))).into_response()
}
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/config", get(config).post(save))
        .route("/request", post(request))
}
async fn config() -> Response {
    let chrome_root = crate::integrations::browser::chrome_user_data_dir();
    let v: Value = std::fs::read(chrome_root.join("Local State"))
        .ok()
        .and_then(|s| serde_json::from_slice(&s).ok())
        .unwrap_or(Value::Null);
    let profiles:Vec<Value>=v.pointer("/profile/info_cache").and_then(Value::as_object).map(|cache|cache.iter().map(|(name,m)|json!({"name":name,"label":m.get("name"),"identity":m.get("user_name"),"on_disk":chrome_root.join(name).is_dir()})).collect()).unwrap_or_default();
    Json(json!({"config":load(),"chrome_profiles":profiles,"measured":true,"n_considered":profiles.len(),"ladder":methods().0["ladder"],"methods":methods().0,"methods_errors":methods().1,"note":"CDP uses a persistent isolated copy of the selected Chrome profile. CUA uses the selected saved Amux profile; sandbox transfer currently covers cookies only."})).into_response()
}
async fn save(headers: HeaderMap, Json(mut c): Json<Config>) -> Response {
    // The fallback identity is an owner choice, never a worker's silent edit.
    if headers
        .get("x-amux-session")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty())
    {
        return error(
            StatusCode::FORBIDDEN,
            "only the owner may change the shared browser routing configuration",
        );
    }
    if !c.profile_routes.is_empty() {
        return error(
            StatusCode::BAD_REQUEST,
            "save a route by selecting its native_profile; profile_routes is read-only",
        );
    }
    let chrome = crate::integrations::browser::chrome_user_data_dir();
    if !c.chrome_profile.is_empty()
        && (!crate::integrations::browser::list_chrome_profiles().contains(&c.chrome_profile)
            || !chrome.join(&c.chrome_profile).is_dir())
    {
        return error(
            StatusCode::BAD_REQUEST,
            "select an existing Chrome profile directory",
        );
    }
    let profiles = crate::integrations::browser::list_profiles(&crate::config::amux_home(), false);
    for name in [&c.native_profile, &c.cua_profile] {
        if !name.is_empty() && !profiles.iter().any(|p| &p.name == name && p.on_disk) {
            return error(
                StatusCode::BAD_REQUEST,
                format!("saved profile does not exist: {name}"),
            );
        }
    }
    c.retain_choices(load());
    let out = (|| -> anyhow::Result<()> {
        std::fs::create_dir_all(root())?;
        let temp = root().join(format!("config-{}.tmp", ulid::Ulid::new()));
        std::fs::write(&temp, serde_json::to_vec_pretty(&c)?)?;
        std::fs::rename(temp, root().join("config.json"))?;
        Ok(())
    })();
    match out {
        Ok(()) => {
            tracing::info!(verdict="browser_routing_config_saved",native_profile=%c.native_profile,chrome_profile=%c.chrome_profile,cua_profile=%c.cua_profile,allow_cua=c.allow_cua,"browser route configuration saved");
            Json(json!({"ok":true,"config":c})).into_response()
        }
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    verb: String,
    #[serde(default)]
    body: Value,
    session: String,
}
/// Every route verb, on every backend, leaves one `browser.route.<verb>` event
/// in the session ledger beside the native `browser.*` events: who, which
/// backend and profile, what was asked (through the same redaction as native
/// actions), the page it ended on, the outcome and how long it took. A route
/// was a tracing line only, so "what did this worker click, on which page"
/// had no answer for the main way workers drive a browser (2026-10-27).
async fn request(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(r): Json<Request>,
) -> Response {
    let started = std::time::Instant::now();
    let (session, verb, body) = (r.session.clone(), r.verb.clone(), r.body.clone());
    let owner = super::standing_approvals::is_owner_request(&headers);
    let response = request_inner(State(state.clone()), headers, Json(r)).await;
    let (parts, b) = response.into_parts();
    let bytes = axum::body::to_bytes(b, 256 << 20).await.unwrap_or_default();
    let mut v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    // The Browser tab asks for a picture every second; the switch rides along.
    if owner {
        if let Some(o) = v.as_object_mut() {
            o.insert("control".into(), super::browser_takeover::view(&session));
        }
    }
    let event = route_audit_event(&verb, &body, &v, parts.status, started.elapsed().as_millis() as u64);
    super::browser::record_browser_event(&state, Some(&session), &session, &format!("route.{verb}"), event).await;
    if v.is_null() {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    }
    let check = bot_check(&v);
    if let Some(check) = &check {
        tracing::info!(session = %session, verb = %verb, provider = check["provider"].as_str().unwrap_or(""),
            measured = true, n_considered = 1, verdict = "browser_route_bot_check",
            "route landed on a bot check; the response names the headed start that passes it");
    }
    // A page the worker cannot get past by itself is an event, so an owner
    // or worker subscribed to it hears about it (docs/design/event-subscriptions.md).
    if let Some(blocked) = blocked_event(&v, check.as_ref(), &session, &verb) {
        tracing::info!(session = %session, verb = %verb, reason = blocked["reason"].as_str().unwrap_or(""),
            provider = blocked["provider"].as_str().unwrap_or(""), measured = true, n_considered = 1,
            verdict = "browser_route_blocked", "route landed on a page it cannot pass by itself");
        super::browser::record_browser_event(&state, Some(&session), &session, "blocked", blocked).await;
    }
    if let Some(check) = check {
        if let Some(o) = v.as_object_mut() {
            o.insert("bot_check".into(), check);
        }
    }
    // A route hands back the CDP port of the browser it drove; the raw port
    // is withheld unless the caller says why the route cannot do the job.
    let why = body.get("cdp_reason").and_then(Value::as_str);
    super::cdp_proxy::gate(&state, &session, why, &mut v,
        &[("/cdp_port", "/profile"), ("/route/cdp_port", "/route/profile"), ("/state/cdp_port", "/state/profile")]).await;
    (parts.status, Json(v)).into_response()
}

/// One route verb run in-process, for a server job that reads a page the way
/// a worker would (`runtime_jobs::linkedin_events`). It goes through
/// `request`, so the job gets the same ladder, profile choice, audit event and
/// bot-check reading as a worker's call. Returns the status and the JSON body.
pub(crate) async fn run_verb(state: &AppState, session: &str, verb: &str, body: Value) -> (u16, Value) {
    let r = Request { verb: verb.into(), body, session: session.into() };
    let (parts, b) = request(State(state.clone()), HeaderMap::new(), Json(r)).await.into_parts();
    let bytes = axum::body::to_bytes(b, 64 << 20).await.unwrap_or_default();
    (parts.status.as_u16(), serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// A bot check the route landed on, and the step that gets past it (AF-1023).
///
/// A headless Chrome never clears Cloudflare's managed challenge: the ethan
/// profile sat on "Just a moment..." with a challenges.cloudflare.com
/// turnstile frame on platform.openai.com (2026-10-12 and 10-13), and the
/// worker handed the OpenAI plugin portal (MG-1988) to the owner. A HEADED
/// start was always available (`"headless": false` reaches the native start)
/// and nothing said so. The route now does, on the page where it matters.
fn bot_check(v: &Value) -> Option<Value> {
    let field = |k: &str| {
        ["", "/state", "/data", "/page"].iter().find_map(|p| v.pointer(&format!("{p}/{k}")).and_then(Value::as_str))
    };
    let title = field("title").unwrap_or("").trim().to_ascii_lowercase();
    let url = field("url").unwrap_or("");
    let text = field("text").unwrap_or("");
    let cloudflare = title == "just a moment..."
        || title == "attention required! | cloudflare"
        || url.contains("challenges.cloudflare.com")
        || text.contains("Verify you are human")
        || text.contains("needs to review the security of your connection");
    if !cloudflare {
        return None;
    }
    let target = if url.is_empty() || url.contains("challenges.cloudflare.com") { "<the same url>" } else { url };
    Some(json!({
        "provider": "cloudflare",
        "why": "a headless browser does not pass Cloudflare's managed challenge",
        "next": format!(
            "try a headed window: amux browser route start '{}' (add \"join\":false if another worker holds this profile headless); if it still shows the check, the challenge needs a person",
            json!({"url": target, "headless": false})
        ),
    }))
}

/// The CAPTCHA a route's page shows, if any, read from what the route already
/// returns: the reCAPTCHA checkbox (label `recaptcha-anchor`, "I'm not a
/// robot"), hCaptcha's ("I am human"), a challenge iframe's title, or the
/// text of Google's /sorry/ page. Measured on google.com/recaptcha/api2/demo
/// (2026-11-11): the checkbox is an element in a frame, not in the page text.
pub(crate) fn captcha_check(v: &Value) -> Option<&'static str> {
    let field = |k: &str| {
        ["", "/state", "/data", "/page"].iter().find_map(|p| v.pointer(&format!("{p}/{k}")).and_then(Value::as_str))
    };
    let url = field("url").unwrap_or("");
    let text = field("text").unwrap_or("");
    let elements = ["/elements", "/state/elements", "/data/elements"].iter()
        .find_map(|p| v.pointer(p).and_then(Value::as_array)).cloned().unwrap_or_default();
    for e in &elements {
        let said = format!("{} {} {}", e["label"].as_str().unwrap_or(""), e["name"].as_str().unwrap_or(""), e["title"].as_str().unwrap_or(""))
            .to_ascii_lowercase();
        if said.contains("recaptcha") || said.contains("i'm not a robot") {
            return Some("recaptcha");
        }
        if said.contains("hcaptcha") || said.contains("i am human") {
            return Some("hcaptcha");
        }
        if said.contains("turnstile") || said.contains("cloudflare security challenge") {
            return Some("turnstile");
        }
    }
    if url.contains("google.com/sorry/") || text.contains("Our systems have detected unusual traffic") {
        return Some("google_sorry");
    }
    if url.contains("captcha-delivery.com") {
        return Some("datadome");
    }
    if text.contains("Press & Hold") && text.contains("human") {
        return Some("perimeterx");
    }
    None
}

/// The `browser.blocked` event for a route response, if its page blocks the
/// worker: a CAPTCHA, or a bot check (Cloudflare's managed challenge).
fn blocked_event(v: &Value, check: Option<&Value>, session: &str, verb: &str) -> Option<Value> {
    let (reason, provider) = match captcha_check(v) {
        Some(p) => ("captcha", p.to_string()),
        None => ("bot_check", check?["provider"].as_str().unwrap_or("").to_string()),
    };
    let field = |k: &str| {
        ["", "/state", "/data", "/page", "/route"].iter().find_map(|p| v.pointer(&format!("{p}/{k}")).and_then(Value::as_str))
    };
    Some(json!({
        "reason": reason, "provider": provider,
        "url": super::browser::audit_url(field("url").unwrap_or("")),
        "title": field("title").unwrap_or(""),
        "profile": v.pointer("/route/profile").and_then(Value::as_str).or_else(|| field("profile")).unwrap_or(""),
        "worker": session, "verb": verb,
    }))
}

/// The audit record for one route call. Pure, so redaction is testable.
fn route_audit_event(verb: &str, body: &Value, v: &Value, status: StatusCode, latency_ms: u64) -> Value {
    let first_str = |ptrs: &[&str]| ptrs.iter().find_map(|p| v.pointer(p).and_then(Value::as_str)).map(str::to_string);
    let page = first_str(&["/url", "/data/url", "/state/url", "/page/url", "/launch_url"]).unwrap_or_default();
    let mut ev = if verb == "action" {
        super::browser::action_audit_fields(body, &page)
    } else {
        json!({"url": super::browser::audit_url(&page), "sensitive_values_recorded": false})
    };
    let ok = status.is_success() && v.get("ok").and_then(Value::as_bool) != Some(false) && v.get("error").is_none();
    let error = v.get("error").map(|e| {
        let t = e.as_str().map(str::to_string).unwrap_or_else(|| e.to_string());
        let t = super::session_verbs::redact_secrets(&t);
        t.chars().take(300).collect::<String>()
    });
    if let Some(o) = ev.as_object_mut() {
        o.insert("verb".into(), json!(verb));
        o.insert("url_after".into(), json!(super::browser::audit_url(&page)));
        // The page's title, when the route returned one: a URL alone could not
        // tell a sign-in page from an article about signing in (live judge,
        // 2026-11-11: /wiki/Login read as a login page).
        if let Some(t) = first_str(&["/title", "/data/title", "/state/title", "/page/title"]).filter(|t| !t.is_empty()) {
            o.insert("title".into(), json!(t.chars().take(160).collect::<String>()));
        }
        if let Some(target) = body.get("url").and_then(Value::as_str) {
            o.insert("target_url".into(), json!(super::browser::audit_url(target)));
        }
        o.insert("backend".into(), v.pointer("/route/backend").cloned().unwrap_or(Value::Null));
        o.insert("profile".into(), v.pointer("/route/profile").cloned().unwrap_or(Value::Null));
        o.insert("page_ready".into(), v.get("page_ready").cloned().unwrap_or(Value::Null));
        o.insert("http_status".into(), json!(status.as_u16()));
        o.insert("ok".into(), json!(ok));
        o.insert("error".into(), error.map(Value::from).unwrap_or(Value::Null));
        o.insert("latency_ms".into(), json!(latency_ms));
        if let Some(shot) = first_str(&["/path", "/screenshot_path", "/data/path"]) {
            o.insert("screenshot".into(), json!(shot));
        }
        o.insert("via".into(), json!("route"));
    }
    ev
}

/// Which desktop the route's backend ran on (owner, 12-11: the result says
/// which desktop was used). The amux and cdp backends are headless unless a
/// start asked for a window; cua is the sandbox desktop.
pub(crate) fn route_desktop(v: &Value) -> Option<&'static str> {
    use super::browser::{DESKTOP_HEADLESS, DESKTOP_OWNER_SCREEN, DESKTOP_OWNER_SCREEN_MINIMIZED, DESKTOP_SANDBOX};
    let backend = v.pointer("/route/backend").and_then(Value::as_str)?;
    Some(match backend {
        "cua" => DESKTOP_SANDBOX,
        _ => match v.get("desktop").and_then(Value::as_str) {
            Some(d) if d == DESKTOP_OWNER_SCREEN => DESKTOP_OWNER_SCREEN,
            Some(d) if d == DESKTOP_OWNER_SCREEN_MINIMIZED => DESKTOP_OWNER_SCREEN_MINIMIZED,
            _ if v.get("headless").and_then(Value::as_bool) == Some(false) => DESKTOP_OWNER_SCREEN,
            _ => DESKTOP_HEADLESS,
        },
    })
}

async fn request_inner(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut r): Json<Request>,
) -> Response {
    let verbs = [
        "start",
        "navigate",
        "state",
        "screenshot",
        "action",
        "stop",
        "keepalive",
        "inspect",
        "inspect/clear",
        "status",
        "advance",
        "goal",
    ];
    if !verbs.contains(&r.verb.as_str()) {
        return error(StatusCode::BAD_REQUEST, "unsupported browser route verb");
    }
    if r.session.trim().is_empty() || r.session.contains(['/', '\\', '\0']) {
        return error(StatusCode::BAD_REQUEST, "explicit session required");
    }
    if let Some(h) = headers
        .get("x-amux-session")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
    {
        if h != r.session && !super::standing_approvals::is_owner_request(&headers) {
            return error(
                StatusCode::FORBIDDEN,
                "session differs from caller identity",
            );
        }
    }
    // Refused before the lock and the driver, so it covers every backend.
    let what = r.body.get("action").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    if let Some(refused) = super::browser_takeover::gate(&headers, &r.session, &r.verb, &what) {
        return refused;
    }
    let owner_pass = super::standing_approvals::is_owner_request(&headers).then(super::browser_takeover::Pass::default);
    // Read the receipt under its session lock, so a concurrent start cannot
    // change the selected identity between authorization and execution.
    let lock = request_lock(format!("session:{}", r.session)).await;
    // Status must remain observable while cold CUA provisioning owns the lane.
    // The receipt is atomically published; this read reports pending, never ready.
    let _guard = if r.verb == "status" {
        lock.try_lock().ok()
    } else {
        Some(lock.lock().await)
    };
    let pending = _guard.is_none();
    let mut c = load();
    if c.native_profile.is_empty() {
        c.native_profile = super::browser::default_browser_profile(&r.session).0;
    }
    use sha2::{Digest, Sha256};
    let receipt_key = format!("{:x}", Sha256::digest(r.session.as_bytes()));
    let receipt: Value = std::fs::read(
        root()
            .join("sessions")
            .join(format!("{}.json", &receipt_key[..24])),
    )
    .ok()
    .and_then(|b| serde_json::from_slice(&b).ok())
    .unwrap_or(Value::Null);
    // A start that names no profile gets the profile chosen for its site, by
    // the same selector as `amux browser for` (found 2026-10-17: a route to the
    // Tailspin app opened the saved default `ethan` and hit a sign-in page
    // while `amux browser for` named `ethan-tailspin`). The saved native
    // profile is the fallback when the URL names no public site.
    let named = if r.verb == "start" {
        r.body.get("profile").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
    } else {
        receipt.get("selected_profile").and_then(Value::as_str).map(str::to_owned)
    };
    let mut chosen_by = "named";
    let chosen = match named {
        Some(p) => p,
        None => {
            let url = r.body.get("url").and_then(Value::as_str).unwrap_or("").to_owned();
            let worker = r.session.clone();
            let site_pick = if r.verb == "start" && !url.is_empty() {
                tokio::task::spawn_blocking(move || super::browser::profile_for_url(&worker, &url)).await.ok().flatten()
            } else {
                None
            };
            match site_pick.filter(|c| !c.profile.is_empty()) {
                Some(c) => {
                    chosen_by = "site";
                    tracing::info!(session = %r.session, profile = %c.profile, signed_in = c.signed_in, why = %c.why,
                        measured = true, n_considered = 1, verdict = "browser_route_profile_for_site",
                        "route start named no profile; using the profile chosen for the site");
                    c.profile
                }
                None => {
                    chosen_by = "default";
                    c.native_profile.clone()
                }
            }
        }
    };
    if r.verb == "start" {
        if let Some(o) = r.body.as_object_mut() {
            o.entry("profile").or_insert(json!(chosen));
            o.insert("profile_chosen_by".into(), json!(chosen_by));
        }
    }
    if let Err(denied) = super::browser_scope::profile_allowed(&r.session, &chosen) {
        return denied.response();
    }
    // Replacement includes cleanup of the previous route. Reauthorize that
    // route's original profile just as explicit stop does, before any mutation.
    if r.verb == "start" {
        if let Some(previous) = receipt.get("selected_profile").and_then(Value::as_str) {
            if previous != chosen {
                if let Err(denied) = super::browser_scope::profile_allowed(&r.session, previous) {
                    tracing::warn!(session=%r.session, previous_profile=previous,
                        selected_profile=%chosen, measured=true, n_considered=2,
                        verdict="browser_route_replacement_scope_denied",
                        "replacement refused before cleaning an out-of-scope route");
                    return denied.response();
                }
            }
        }
    }
    c = c.selected(&chosen);
    // Revalidate the actual active fallback, not just the original Amux
    // profile or a newly edited owner choice. Cleanup may close a revoked tab.
    if r.verb != "start"
        && r.verb != "stop"
        && matches!(
            receipt.get("backend").and_then(Value::as_str),
            Some("cdp" | "cua")
        )
    {
        if let Some(active) = receipt.get("profile").and_then(Value::as_str) {
            if let Err(denied) = super::browser_scope::profile_allowed(&r.session, active) {
                return denied.response();
            }
        }
    }
    // One spelling of each action for every backend: `evaluate` is eval,
    // `fill` is input, and `help` lists them (the same table as the native
    // /api/browser/action).
    if r.verb == "action" {
        let canon = super::browser::normalize_action_body(&mut r.body);
        if canon.is_empty() || canon == "help" {
            return Json(super::browser::actions_help(&canon)).into_response();
        }
    }
    // EVERY ROUTE VERB IS USE, `state` and `keepalive` included. The idle
    // reaper read only amux's native verbs and the receipt's mtime, so a worker
    // keeping its browser alive by polling `route state` every 2 minutes lost
    // it after 5 (NetSuite, 2026-10-26). Touched before the verb runs: an
    // attempt is use even when the verb then fails.
    if r.verb != "stop" {
        crate::integrations::browser::touch_verb_for_session(&r.session);
        for p in ["profile", "selected_profile"] {
            if let Some(p) = receipt.get(p).and_then(Value::as_str) {
                crate::integrations::browser::touch_verb(p);
            }
        }
        let path = root().join("sessions").join(format!("{}.json", &receipt_key[..24]));
        if let Ok(f) = std::fs::File::options().append(true).open(&path) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    }
    if pending {
        tracing::info!(session=%r.session, measured=true, n_considered=1,
            verdict="browser_route_request_pending", "route status observed during an in-flight request");
        return (StatusCode::ACCEPTED, Json(json!({
            "ok":true,"pending":true,"running":null,"measured":true,"n_considered":1,
            "note":"A route request is still running. Wait for its background task; cold CUA provisioning can take up to 30 minutes. Do not start another state/action request or kill processes.",
            "route":receipt
        }))).into_response();
    }
    // Serialize publication/launch of the shared Chrome snapshot across workers.
    // Unlike a filesystem lease, this recovers on driver/server termination.
    let mut chrome_profiles = std::collections::BTreeSet::new();
    if !c.chrome_profile.is_empty() {
        chrome_profiles.insert(c.chrome_profile.clone());
    }
    for route in std::iter::once(&receipt).chain(
        receipt
            .get("previous_routes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten(),
    ) {
        if route.get("backend").and_then(Value::as_str) == Some("cdp") {
            if let Some(profile) = route.get("profile").and_then(Value::as_str) {
                chrome_profiles.insert(profile.to_owned());
            }
        }
    }
    let mut chrome_guards = Vec::new();
    for profile in chrome_profiles {
        chrome_guards.push(
            request_lock(format!("chrome:{profile}"))
                .await
                .lock_owned()
                .await,
        );
    }
    let home = crate::config::amux_home();
    let script_source = include_str!("../../../../scripts/browser-route-driver.mjs");
    let script_hash = format!("{:x}", Sha256::digest(script_source.as_bytes()));
    let script = root().join(format!("driver-{}.mjs", &script_hash[..24]));
    if let Err(e) = std::fs::create_dir_all(root()).and_then(|_| {
        let cached = std::fs::read(&script).ok();
        if cached.as_deref() == Some(script_source.as_bytes()) {
            Ok(())
        } else {
            if cached.is_some() {
                tracing::warn!(verdict="browser_routing_driver_cache_repaired",source_hash=%script_hash,"restoring the compiled browser driver before execution");
            }
            let temp = root().join(format!("driver-{}.tmp", ulid::Ulid::new()));
            std::fs::write(&temp, script_source)?;
            std::fs::rename(temp, &script)
        }
    }) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    let port = crate::config::canonical_port().to_string();
    let context = json!({"base":format!("https://127.0.0.1:{port}"),"home":home,"session":r.session,"config":c,"chrome_root":crate::integrations::browser::chrome_user_data_dir(),"chrome_binary":crate::integrations::browser::chrome_binary(),"token":state.auth_token});
    let mut context = context;
    if let Some(p) = &owner_pass {
        context["owner_pass"] = json!(p.0);
    }
    // A worker that started its browser with POST /api/browser/start has no
    // route yet; the Browser tab must still be able to show and drive it.
    if receipt.is_null() && r.verb != "start" {
        if let Some(b) = crate::integrations::browser::running_all().into_iter().find(|b| b.1 == r.session) {
            context["running"] = json!({"backend": "amux", "profile": b.0, "selected_profile": b.0, "attempts": []});
        }
    }
    // An unused fallback must not prevent an allowed native profile from
    // opening. Enforce each fallback's quiet policy verdict when it is tried.
    let policy =
        super::browser_scope::Policy::for_worker(&super::session_verbs::home(), &r.session);
    context["chrome_access"] = json!(policy.decide(&c.chrome_profile));
    context["cua_access"] = json!(policy.decide(if c.cua_profile.is_empty() {
        &chosen
    } else {
        &c.cua_profile
    }));
    let profiles = crate::integrations::browser::list_profiles(&home, false);
    context["identity"] = json!(profiles
        .iter()
        .find(|p| p.name == chosen)
        .map(|p| p.identity.as_str())
        .unwrap_or(""));
    context["cua_identity"] = json!(profiles
        .iter()
        .find(|p| p.name == c.cua_profile)
        .map(|p| p.identity.as_str())
        .unwrap_or(""));
    let chrome_state: Value =
        std::fs::read(crate::integrations::browser::chrome_user_data_dir().join("Local State"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null);
    context["chrome_identity"] = chrome_state
        .pointer("/profile/info_cache")
        .and_then(|v| v.get(&c.chrome_profile))
        .and_then(|v| v.get("user_name"))
        .cloned()
        .unwrap_or(json!(""));
    // Sites where typing sends a message outside: the driver asks
    // /api/outbound/check before a CDP or CUA write there (api/outbound.rs).
    context["outbound_hosts"] = json!(super::outbound::HOSTS);
    let (methods, method_errors) = methods();
    for e in &method_errors {
        tracing::warn!(error = %e, measured = true, n_considered = 1, verdict = "browser_methods_unloadable", "a browser-methods layer did not parse; using the rest");
    }
    context["methods"] = methods;
    if r.verb == "goal" {
        match adapter_modules() {
            Ok(m) => context["agent_modules"] = m,
            Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, format!("could not write the browser agent adapters: {e}")),
        }
    }
    let input = json!({"context":context,"verb":r.verb,"body":r.body});
    let mut child = match tokio::process::Command::new("node")
        .arg(script)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(p) => p,
        Err(e) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Node.js 22+ required for browser routing: {e}"),
            )
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write_all(input.to_string().as_bytes()).await {
            return error(StatusCode::BAD_GATEWAY, e);
        }
    }
    // CUA may provision the exact desktop image (Docker's bounded 30-minute
    // build). An outer 240s limit otherwise repeatedly cancels every cold build.
    // Ordinary driver calls retain their own shorter transport/action limits.
    let deadline_s = if r.verb == "goal" || (c.allow_cua && r.verb != "stop") {
        2700
    } else {
        240
    };
    let result =
        tokio::time::timeout(Duration::from_secs(deadline_s), child.wait_with_output()).await;
    match result {
        Ok(Ok(out)) => match serde_json::from_slice::<Value>(&out.stdout) {
            Ok(mut v) => {
                if let Some(d) = route_desktop(&v) {
                    if let Some(route) = v.get_mut("route").and_then(Value::as_object_mut) {
                        route.insert("desktop".into(), json!(d));
                    }
                }
                let code = v
                    .get("status")
                    .and_then(Value::as_u64)
                    .and_then(|n| StatusCode::from_u16(n as u16).ok())
                    .unwrap_or(StatusCode::OK);
                let backend = v
                    .pointer("/route/backend")
                    .and_then(Value::as_str)
                    .unwrap_or("none");
                tracing::info!(verdict="browser_route_result",session=%r.session,verb=%r.verb,backend,status=code.as_u16(),attempts=?v.get("attempts").or_else(||v.pointer("/route/attempts")),cleanup_verdict=?v.get("cleanup_verdict"),cleanup_events=?v.get("cleanup_events"),"browser ladder request completed");
                (code, Json(v)).into_response()
            }
            Err(e) => {
                // Driver input and output can contain credentials and page
                // data. Retain process/size evidence without logging either.
                tracing::warn!(verdict="browser_route_driver_invalid_json",session=%r.session,verb=%r.verb,exit_code=?out.status.code(),stdout_bytes=out.stdout.len(),stderr_bytes=out.stderr.len(),"browser driver returned invalid JSON");
                error(
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "browser driver did not return JSON (exit {}, stdout {} bytes, stderr {} bytes): {e}",
                        out.status, out.stdout.len(), out.stderr.len()
                    ),
                )
            }
        },
        Ok(Err(e)) => error(StatusCode::BAD_GATEWAY, e),
        Err(_) => error(
            StatusCode::GATEWAY_TIMEOUT,
            format!("browser route exceeded {deadline_s} seconds"),
        ),
    }
}
