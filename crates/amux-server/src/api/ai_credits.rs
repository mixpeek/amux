//! Prepaid AI credits on an amux Cloud server (cloud/start/credits.mjs).
//!
//! The signup gives the server `AMUX_AI_URL` and `AMUX_AI_TOKEN`, a token that can
//! spend only this server's own prepaid balance. Codex reaches the credits through a
//! model provider in its own `config.toml`, so every way of starting Codex uses them.
//! Balance, top-ups and history live with the account, not here: this module reads the
//! balance for Settings and turns the provider on or off.
//!
//! Credits never take over a server that has its own OpenAI key or ChatGPT sign-in:
//! with `AMUX_AI_CREDITS` unset they are on only while Codex has neither.

use std::path::{Path, PathBuf};

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

const OPEN: &str = "# >>> amux AI credits (managed by amux; switch in Settings > AI credits)";
const CLOSE: &str = "# <<< amux AI credits";
const PROVIDER: &str = "amux-credits";
/// The default model on credits: a capable coding model at a fifth of the top one's price.
const DEFAULT_MODEL: &str = "gpt-6.1-terra";

fn amux_home() -> PathBuf {
    std::env::var("AMUX_HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".amux"))
}

fn codex_dir() -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".codex"))
}

struct Account {
    url: String,
    token: String,
}

/// This server's credits account, or `None` on a server without one (self-hosted).
fn account(home: &Path) -> Option<Account> {
    let get = |k| super::settings::effective_env(home, k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let (url, token) = (get("AMUX_AI_URL")?, get("AMUX_AI_TOKEN")?);
    let ok = url.starts_with("https://")
        && !url.contains(['"', '\\', '\n'])
        && token.starts_with("amxk_")
        && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    ok.then(|| Account { url: url.trim_end_matches('/').to_string(), token })
}

/// `on` and `off` are the owner's choice in Settings; otherwise credits fill in only
/// while Codex has no key or sign-in of its own.
fn wanted(choice: Option<&str>, codex_has_own: bool) -> bool {
    match choice.map(str::trim) {
        Some("on") => true,
        Some("off") => false,
        _ => !codex_has_own,
    }
}

fn codex_has_own(home: &Path, codex: &Path) -> bool {
    std::fs::metadata(codex.join("auth.json")).map(|m| m.len() > 2).unwrap_or(false)
        || super::settings::effective_env(home, "OPENAI_API_KEY").is_some_and(|v| !v.trim().is_empty())
}

/// `config.toml` with our two blocks removed, every other byte kept.
fn without_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut inside = false;
    for line in text.split_inclusive('\n') {
        match line.trim_end() {
            OPEN => inside = true,
            CLOSE => inside = false,
            _ if !inside => out.push_str(line),
            _ => {}
        }
    }
    out
}

/// The config with credits on, or why it cannot be: the owner set a provider of their
/// own, or the file is not valid TOML. Top-level keys go first because TOML reads a key
/// after a `[table]` header as part of that table.
fn with_blocks(text: &str, a: &Account) -> Result<String, String> {
    let rest = without_blocks(text);
    let parsed: toml::Table = rest.parse().map_err(|e| format!("Codex's config.toml is not valid TOML: {e}"))?;
    if parsed.contains_key("model_provider") {
        return Err("Codex's config.toml already names a model_provider of its own.".into());
    }
    let model = if parsed.contains_key("model") { String::new() } else { format!("model = \"{DEFAULT_MODEL}\"\n") };
    let gap = if rest.is_empty() || rest.ends_with('\n') { "" } else { "\n" };
    let out = format!(
        "{OPEN}\nmodel_provider = \"{PROVIDER}\"\n{model}{CLOSE}\n{rest}{gap}{OPEN}\n[model_providers.{PROVIDER}]\nname = \"amux AI credits\"\n\
         base_url = \"{}/ai/v1\"\nwire_api = \"responses\"\nhttp_headers = {{ Authorization = \"Bearer {}\" }}\n\
         env_http_headers = {{ \"x-amux-worker\" = \"AMUX_SESSION\" }}\n{CLOSE}\n",
        a.url, a.token
    );
    out.parse::<toml::Table>().map_err(|e| format!("the credits settings do not fit Codex's config.toml: {e}"))?;
    Ok(out)
}

fn write_private(path: &Path, body: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("toml.amux-credits-{}", std::process::id()));
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(&tmp)?.write_all(body.as_bytes())?;
    std::fs::rename(&tmp, path)
}

/// Make Codex's config agree with the switch. Returns whether credits are on, `None`
/// when this server has no credits account. Cheap enough to run before every launch.
pub(crate) fn sync() -> Option<Result<bool, String>> {
    let home = amux_home();
    let a = account(&home)?;
    let codex = codex_dir();
    let choice = super::settings::effective_env(&home, "AMUX_AI_CREDITS");
    Some(sync_in(&codex, &a, wanted(choice.as_deref(), codex_has_own(&home, &codex))))
}

fn sync_in(codex: &Path, a: &Account, on: bool) -> Result<bool, String> {
    let path = codex.join("config.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("Codex's config.toml could not be read: {e}")),
    };
    let next = if on { with_blocks(&text, a) } else { Ok(without_blocks(&text)) }.inspect_err(|e| {
        tracing::warn!(verdict = "ai_credits_config_refused", measured = true, error = %e, "AI credits not switched on for Codex");
    })?;
    if next != text {
        write_private(&path, &next).map_err(|e| format!("Codex's config.toml could not be written: {e}"))?;
        tracing::info!(verdict = if on { "ai_credits_on" } else { "ai_credits_off" }, measured = true, "Codex switched for AI credits");
    }
    Ok(on)
}

fn refuse(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// Money belongs to the person paying: an invited teammate neither sees nor changes it.
fn gate(headers: &HeaderMap) -> Result<Account, Box<Response>> {
    if super::org::is_verified_local_member(headers) {
        return Err(Box::new(refuse(StatusCode::FORBIDDEN, "Only this server's owner can see or change AI credits.")));
    }
    account(&amux_home()).ok_or_else(|| Box::new(refuse(StatusCode::NOT_FOUND, "This server has no AI credits account.")))
}

async fn ask(a: &Account, method: reqwest::Method, path: &str) -> Result<Value, String> {
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)).build().map_err(|e| e.to_string())?;
    let r = client.request(method, format!("{}{path}", a.url)).bearer_auth(&a.token).send().await.map_err(|e| e.without_url().to_string())?;
    let status = r.status();
    let v: Value = r.json().await.map_err(|e| e.without_url().to_string())?;
    if status.is_success() {
        return Ok(v);
    }
    Err(v["error"]["message"].as_str().or(v["error"].as_str()).unwrap_or("the credits service refused").to_string())
}

/// `GET /api/ai-credits`: the balance, and whether Codex workers use it.
pub async fn read(headers: HeaderMap) -> Response {
    let a = match gate(&headers) {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let state = sync();
    match ask(&a, reqwest::Method::GET, "/ai/balance").await {
        Ok(mut v) => {
            v["on"] = json!(matches!(state, Some(Ok(true))));
            v["config_error"] = json!(match state { Some(Err(e)) => Some(e), _ => None });
            Json(v).into_response()
        }
        Err(e) => {
            tracing::warn!(verdict = "ai_credits_unreadable", measured = false, error = %e, "AI credits balance could not be read");
            (StatusCode::BAD_GATEWAY, Json(json!({ "error": e, "measured": false }))).into_response()
        }
    }
}

/// `POST /api/ai-credits {on}`: the owner's switch. Running workers keep what they started with.
pub async fn switch(headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(r) = gate(&headers) {
        return *r;
    }
    let Some(on) = body["on"].as_bool() else {
        return refuse(StatusCode::BAD_REQUEST, "Say on: true or on: false.");
    };
    if let Err(e) = super::settings::set_server_env_key(&amux_home(), "AMUX_AI_CREDITS", if on { "on" } else { "off" }) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    match sync() {
        Some(Ok(on)) => Json(json!({ "ok": true, "on": on })).into_response(),
        Some(Err(e)) => refuse(StatusCode::CONFLICT, &e),
        None => refuse(StatusCode::NOT_FOUND, "This server has no AI credits account."),
    }
}

/// `POST /api/ai-credits/portal`: an hour's link to the page where credit is bought.
pub async fn portal(headers: HeaderMap) -> Response {
    let a = match gate(&headers) {
        Ok(a) => a,
        Err(r) => return *r,
    };
    match ask(&a, reqwest::Method::POST, "/ai/portal").await {
        Ok(v) if v["url"].as_str().is_some_and(|u| u.starts_with("https://")) => Json(json!({ "url": v["url"] })).into_response(),
        Ok(_) => refuse(StatusCode::BAD_GATEWAY, "The credits service sent no link."),
        Err(e) => refuse(StatusCode::BAD_GATEWAY, &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct() -> Account {
        Account { url: "https://cloud.amux.io".into(), token: "amxk_sub_1_abc".into() }
    }

    #[test]
    fn credits_fill_in_only_while_codex_has_nothing_of_its_own() {
        assert!(wanted(None, false));
        assert!(!wanted(None, true), "a ChatGPT sign-in or key wins by default");
        assert!(wanted(Some("on"), true), "the owner's choice wins");
        assert!(!wanted(Some("off"), false));
    }

    #[test]
    fn switching_on_and_off_keeps_the_owners_config_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let own = "personality = \"plain\"\n\n[projects.\"/home/a\"]\ntrust_level = \"trusted\"\n";
        std::fs::write(&path, own).unwrap();
        assert_eq!(sync_in(dir.path(), &acct(), true), Ok(true));
        let on = std::fs::read_to_string(&path).unwrap();
        let t: toml::Table = on.parse().unwrap();
        assert_eq!(t["model_provider"].as_str(), Some(PROVIDER), "top level, not inside a table");
        assert_eq!(t["model"].as_str(), Some(DEFAULT_MODEL));
        assert_eq!(t["model_providers"][PROVIDER]["base_url"].as_str(), Some("https://cloud.amux.io/ai/v1"));
        assert_eq!(t["projects"]["/home/a"]["trust_level"].as_str(), Some("trusted"));
        assert_eq!(sync_in(dir.path(), &acct(), true), Ok(true));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), on, "a second sync changes nothing");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(sync_in(dir.path(), &acct(), false), Ok(false));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), own);
    }

    #[test]
    fn a_trust_table_codex_adds_later_survives_the_switch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        sync_in(dir.path(), &acct(), true).unwrap();
        let mut t = std::fs::read_to_string(&path).unwrap();
        t.push_str("\n[projects.\"/b\"]\ntrust_level = \"trusted\"\n");
        std::fs::write(&path, &t).unwrap();
        sync_in(dir.path(), &acct(), true).unwrap();
        sync_in(dir.path(), &acct(), false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "\n[projects.\"/b\"]\ntrust_level = \"trusted\"\n");
    }

    #[test]
    fn the_owners_own_provider_model_and_broken_files_are_left_alone() {
        assert!(with_blocks("model_provider = \"azure\"\n", &acct()).is_err());
        assert!(with_blocks("model = \n", &acct()).is_err());
        let t: toml::Table = with_blocks("model = \"gpt-6-luna\"", &acct()).unwrap().parse().unwrap();
        assert_eq!(t["model"].as_str(), Some("gpt-6-luna"));
    }

    #[test]
    fn only_a_well_formed_account_counts() {
        let dir = tempfile::tempdir().unwrap();
        let env = |t: &str| {
            std::fs::write(dir.path().join("server.env"), t).unwrap();
            account(dir.path()).is_some()
        };
        assert!(env("AMUX_AI_URL=https://cloud.amux.io\nAMUX_AI_TOKEN=amxk_sub_1_ab\n"));
        assert!(!env("AMUX_AI_URL=http://cloud.amux.io\nAMUX_AI_TOKEN=amxk_sub_1_ab\n"), "never over plain http");
        assert!(!env("AMUX_AI_URL=https://cloud.amux.io\nAMUX_AI_TOKEN=amxk_\"x\n"));
        assert!(!env(""));
    }
}
