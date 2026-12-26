//! Which MCP servers a worker starts with, for every way amux starts one.
//!
//! Two sources, and a worker needs both:
//!
//! - its CLI's own (Claude's `~/.claude.json`, plugins and claude.ai connectors,
//!   Codex's `config.toml`). amux passes nothing that turns them off, so the CLI
//!   loads them itself;
//! - amux's registry, `~/.amux/mcp.json`, which amux has to hand over at launch.
//!
//! Measured 2026-12-25 with the Mixpeek server as the test (owner: "make sure it
//! is able to inherit all the mcp capabilities of the underlying models so users
//! workflows arent disrupted"): only a Claude terminal got the registry. A Chat
//! tab got none of it, Codex got `craft` alone, and a Home Work task got nothing.
//! And where both sources named a server, the registry's replaced the user's own,
//! in Claude and in Codex, with no message.
//!
//! So one resolver, with three rules:
//!
//! 1. The user's own server wins its name ([`claude_native`], [`codex_native`]).
//! 2. A Chat turn does not start a server whose `${VAR}` is set to nothing. It
//!    cannot sign in, and a headless Claude turn waits its full 30s for it:
//!    `gdocs`, with three blank keys, took a one-word turn from 8s to 36s. A
//!    variable no amux file mentions is left alone, because the shell profile
//!    may set it. A terminal connects in the background, so it starts them all.
//! 3. No credential goes in a command line. Codex takes its config in argv, so
//!    it is given variable NAMES; a server that cannot be said that way is
//!    withheld and logged.
//!
//! Gemini has no flag for a server list, and ignores a system settings file root
//! does not own, so its settings carry the registry switched off, and a worker's
//! launch switches it on ([`gemini_launch`]).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::session_verbs::{claude_home, env_flag_on, home, scope_env_layers, sh_quote, EnvFile};

/// The connect limit for a Chat turn, unless the owner set `MCP_TIMEOUT`. A turn
/// starts its servers afresh, so one dead server would otherwise add Claude's
/// 30s default to every message.
pub(crate) const CHAT_CONNECT_LIMIT: &str = "export MCP_TIMEOUT=\"${MCP_TIMEOUT:-8000}\"; ";

/// Whether this worker is handed the registry.
///
/// `CC_MCP=off` always wins. An isolated worker made as a raw CLI was promised
/// "no MCP tools" when it was created, so it gets them only with `CC_MCP=on`. A
/// Home Work task is isolated only so peers cannot message it (owner,
/// 2026-12-21: "isolated just means it cant communicate with other workers"),
/// so it has the owner's servers like any other worker.
pub(crate) fn wanted(cfg: &EnvFile) -> bool {
    let v = cfg.get_or("CC_MCP", "").trim().to_lowercase();
    match v.as_str() {
        "off" | "none" | "0" => false,
        "on" | "1" => true,
        _ => !env_flag_on(cfg.get("CC_ISOLATED")) || env_flag_on(cfg.get("CC_WORK")),
    }
}

fn registry() -> Map<String, Value> {
    let path = home().join("mcp.json");
    let Ok(text) = std::fs::read_to_string(&path) else { return Map::new() };
    match serde_json::from_str::<Value>(&text) {
        Ok(v) => v.get("mcpServers").and_then(Value::as_object).cloned().unwrap_or_default(),
        Err(error) => {
            tracing::warn!(verdict = "mcp_registry_unreadable", %error, measured = false, n_considered = 0,
                "~/.amux/mcp.json is not JSON, so this worker starts without its servers");
            Map::new()
        }
    }
}

/// `${VAR}` references in one string: (name, has a `:-default`).
fn refs(s: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(at) = rest.find("${") {
        rest = &rest[at + 2..];
        let Some(end) = rest.find('}') else { break };
        let (name, default) = match rest[..end].split_once(":-") {
            Some((n, _)) => (n, true),
            None => (&rest[..end], false),
        };
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            out.push((name.to_string(), default));
        }
        rest = &rest[end + 1..];
    }
    out
}

fn all_refs(v: &Value, out: &mut Vec<(String, bool)>) {
    match v {
        Value::String(s) => out.extend(refs(s)),
        Value::Array(a) => a.iter().for_each(|x| all_refs(x, out)),
        Value::Object(o) => o.values().for_each(|x| all_refs(x, out)),
        _ => {}
    }
}

/// Variables this worker's amux env files leave blank, the last file winning as
/// it does in the shell that sources them. `set_later` names the ones the launch
/// fills in after those files.
pub(crate) fn blank_vars(name: &str, set_later: impl Fn(&str) -> bool) -> BTreeSet<String> {
    let mut all: BTreeMap<String, String> = BTreeMap::new();
    for f in scope_env_layers(&home(), name) {
        all.extend(crate::config::parse_env_file(&f));
    }
    all.into_iter().filter(|(k, v)| v.trim().is_empty() && !set_later(k)).map(|(k, _)| k).collect()
}

/// The registry minus what this worker should not start, and why each was left out.
fn resolve(
    registry: Map<String, Value>,
    native: &BTreeSet<String>,
    blank: &BTreeSet<String>,
) -> (Map<String, Value>, Vec<(String, String)>) {
    let mut keep = Map::new();
    let mut left = Vec::new();
    for (name, cfg) in registry {
        if native.contains(&name) {
            left.push((name, "the user's own server has this name".to_string()));
            continue;
        }
        let mut vars = Vec::new();
        all_refs(&cfg, &mut vars);
        match vars.iter().find(|(v, default)| !default && blank.contains(v)) {
            Some((v, _)) => left.push((name, format!("{v} is blank"))),
            None => {
                keep.insert(name, cfg);
            }
        }
    }
    (keep, left)
}

fn report(session: &str, provider: &str, kept: usize, left: &[(String, String)]) {
    let left_out = left.iter().map(|(n, why)| format!("{n}: {why}")).collect::<Vec<_>>().join("; ");
    tracing::info!(session, provider, kept, left_out = %left_out, measured = true,
        n_considered = kept + left.len(), verdict = "mcp_registry_resolved",
        "amux registry servers handed to this launch, and any left out");
}

fn read_json(p: &Path) -> Value {
    std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

/// `dir` and its parents up to the repository root; `dir` alone outside one.
fn up_to_repo_root(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for d in dir.ancestors() {
        out.push(d.to_path_buf());
        if d.join(".git").exists() {
            return out;
        }
    }
    vec![dir.to_path_buf()]
}

/// Servers Claude loads by itself in `dir`: the user's, the project's private
/// ones, and those of a `.mcp.json` the user approved. One waiting for approval
/// does not load, so it does not count.
fn claude_native(config_dir: &Path, user_home: &Path, dir: &Path) -> BTreeSet<String> {
    let doc = if config_dir == user_home.join(".claude") {
        read_json(&user_home.join(".claude.json"))
    } else {
        read_json(&config_dir.join(".claude.json"))
    };
    let names = |v: &Value| v.as_object().into_iter().flatten().map(|(k, _)| k.clone()).collect::<Vec<_>>();
    let list = |v: &Value| {
        v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>()
    };
    let mut out: BTreeSet<String> = names(&doc["mcpServers"]).into_iter().collect();
    let dirs = up_to_repo_root(dir);
    let mut settings = vec![read_json(&config_dir.join("settings.json"))];
    let mut off = Vec::new();
    for d in [dirs.first(), dirs.last()].into_iter().flatten() {
        let project = &doc["projects"][d.to_string_lossy().as_ref()];
        out.extend(names(&project["mcpServers"]));
        off.extend(list(&project["disabledMcpServers"]));
        settings.push(project.clone());
        settings.push(read_json(&d.join(".claude").join("settings.local.json")));
    }
    let all = settings.iter().any(|s| s["enableAllProjectMcpServers"] == Value::Bool(true));
    let approved: Vec<String> = settings.iter().flat_map(|s| list(&s["enabledMcpjsonServers"])).collect();
    let refused: Vec<String> = settings.iter().flat_map(|s| list(&s["disabledMcpjsonServers"])).collect();
    for d in &dirs {
        out.extend(
            names(&read_json(&d.join(".mcp.json"))["mcpServers"])
                .into_iter()
                .filter(|n| (all || approved.contains(n)) && !refused.contains(n)),
        );
    }
    out.retain(|n| !off.contains(n));
    out
}

/// Servers Codex loads by itself in `dir`, from the user's and the project's config.
fn codex_native(codex_home: &Path, dir: &Path) -> BTreeSet<String> {
    let mut files = vec![codex_home.join("config.toml")];
    files.extend(up_to_repo_root(dir).iter().map(|d| d.join(".codex/config.toml")));
    let mut out = BTreeSet::new();
    for t in files.iter().filter_map(|f| std::fs::read_to_string(f).ok()) {
        if let Ok(t) = toml::from_str::<toml::Table>(&t) {
            out.extend(t.get("mcp_servers").and_then(|m| m.as_table()).into_iter().flat_map(|m| m.keys().cloned()));
        }
    }
    out
}

fn user_home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

/// The `--mcp-config` file for a Claude launch: the registry itself, or this
/// worker's own copy when a server had to be left out. `None` when it gets none.
pub(crate) fn claude_config(session: &str, cfg: &EnvFile, dir: &str, blank: &BTreeSet<String>) -> Option<PathBuf> {
    let path = home().join("mcp.json");
    if !wanted(cfg) || !path.exists() {
        return None;
    }
    let native = claude_native(&claude_home(), &user_home(), Path::new(dir));
    let (keep, left) = resolve(registry(), &native, blank);
    report(session, "claude", keep.len(), &left);
    if left.is_empty() {
        return Some(path);
    }
    if keep.is_empty() {
        return None;
    }
    let file = home().join("mcp-resolved").join(format!("{}.json", session.replace(['/', '\\'], "_")));
    match write_private(&file, &json!({ "mcpServers": keep }).to_string()) {
        Ok(()) => Some(file),
        Err(error) => {
            tracing::warn!(session, %error, measured = true, n_considered = 1, verdict = "mcp_resolved_unwritten",
                "this worker's MCP file could not be written; it gets the whole registry");
            Some(path)
        }
    }
}

/// Owner-only from its first byte, since a registry entry may hold a literal key,
/// and renamed into place so a starting worker never reads half of it.
fn write_private(file: &Path, body: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension(format!("{}.tmp", ulid::Ulid::new()));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?
        .write_all(body.as_bytes())?;
    std::fs::rename(&tmp, file)
}

/// The `-c` values that give a Codex launch the registry's servers.
pub(crate) fn codex_overrides(session: &str, cfg: &EnvFile, dir: &str, blank: &BTreeSet<String>) -> Vec<String> {
    if !wanted(cfg) {
        return Vec::new();
    }
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home().join(".codex"));
    let (keep, mut left) = resolve(registry(), &codex_native(&codex_home, Path::new(dir)), blank);
    let mut out = Vec::new();
    for (name, server) in &keep {
        match codex_server(name, server) {
            Ok(v) => out.push(v),
            Err(why) => left.push((name.clone(), why)),
        }
    }
    report(session, "codex", out.len(), &left);
    out
}

/// One registry entry as a Codex override, or why it cannot be one.
///
/// Codex expands no `${VAR}` and gives a tool server almost no environment, so
/// variables are forwarded by name. `craft` alone is pre-approved: workers launch
/// with `-a never`, where Codex refuses a call that would ask (2026-12-19), and
/// the Craft proxy confines each app to the worker's folders. Any other server
/// keeps Codex's own rule: under `-a never` only a tool its server marks
/// `readOnlyHint` runs, and the rest need the worker's full-access setting
/// (measured 2026-12-25).
fn codex_server(name: &str, server: &Value) -> Result<String, String> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("Codex allows letters, digits, - and _ in a server name".into());
    }
    let mut f: Vec<String> = Vec::new();
    if let Some(url) = server["url"].as_str() {
        if server["type"].as_str() == Some("sse") {
            return Err("Codex has no SSE transport".into());
        }
        if url.contains("${") || url.contains('?') || url.contains('@') {
            return Err("its address may carry a sign-in, which would show in the process list".into());
        }
        f.push(format!("url={}", json!(url)));
        // The variable a value is, when it is exactly one `${VAR}`.
        let whole = |s: &str| match refs(s).as_slice() {
            [(var, false)] if s == format!("${{{var}}}") => Some(var.clone()),
            _ => None,
        };
        let mut from_env = Vec::new();
        for (header, v) in server["headers"].as_object().into_iter().flatten() {
            let v = v.as_str().unwrap_or("");
            let bearer = v.strip_prefix("Bearer ").filter(|_| header.eq_ignore_ascii_case("authorization"));
            if let Some(var) = whole(v) {
                from_env.push(format!("{}={}", json!(header), json!(var)));
            } else if let Some(var) = bearer.and_then(whole) {
                f.push(format!("bearer_token_env_var={}", json!(var)));
            } else {
                return Err(format!("its {header} header is not a ${{VAR}}, so it would show in the process list"));
            }
        }
        if !from_env.is_empty() {
            f.push(format!("env_http_headers={{{}}}", from_env.join(",")));
        }
    } else if let Some(command) = server["command"].as_str() {
        let args: Vec<&str> = server["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if command.contains("${") || args.iter().any(|a| a.contains("${")) {
            return Err("Codex does not expand ${VAR} in a command".into());
        }
        let mut vars: Vec<String> = Vec::new();
        for (k, v) in server["env"].as_object().into_iter().flatten() {
            if v.as_str() != Some(format!("${{{k}}}").as_str()) {
                return Err(format!("its {k} is not ${{{k}}}, so it would show in the process list"));
            }
            vars.push(k.clone());
        }
        f.push(format!("command={}", json!(command)));
        f.push(format!("args={}", json!(args)));
        if name == "craft" {
            vars.extend(
                [
                    "AMUX_SESSION", "AMUX_HOME", "AMUX_CRAFT_DIR", "AMUX_CRAFT_ROOTS", "AMUX_TOOLS_ROOT",
                    "AMUX_TOOLS_IDLE_S", "AMUX_TOOLS_CALL_TIMEOUT_S", "TMPDIR",
                ]
                .map(String::from),
            );
        }
        f.push(format!("env_vars={}", json!(vars)));
        if name == "craft" {
            f.push("tool_timeout_sec=600".into());
            f.push("default_tools_approval_mode=\"approve\"".into());
        }
    } else {
        return Err("it has neither a url nor a command".into());
    }
    // A JSON string is a valid TOML basic string.
    Ok(format!("mcp_servers.{name}={{{}}}", f.join(",")))
}

/// How every variable that switches one of amux's Gemini servers on begins.
const GEMINI_SWITCH: &str = "AMUX_MCP_";

fn gemini_switch(server: &str) -> String {
    server.chars().fold(GEMINI_SWITCH.to_string(), |out, c| match c {
        c if c.is_ascii_alphanumeric() => format!("{out}{c}"),
        '-' => out + "_",
        c => format!("{out}_{:X}", c as u32),
    })
}

/// Whether amux wrote this entry of Gemini's settings.
fn gemini_ours(server: &Value) -> bool {
    let ours = format!("${{{GEMINI_SWITCH}");
    ["httpUrl", "url", "command"].iter().any(|k| server[*k].as_str().is_some_and(|v| v.starts_with(&ours)))
}

/// One registry entry as Gemini writes it (a plain `url` there means SSE), with
/// its address or command behind `switch`, and the value that turns it on.
fn gemini_server(server: &Value, switch: &str) -> Result<(Value, String), String> {
    let mut o = server.as_object().cloned().ok_or("it is not an object")?;
    let sse = o.remove("type").is_some_and(|t| t == "sse");
    let (from, to) = match (o.contains_key("url"), sse) {
        (true, true) => ("url", "url"),
        (true, false) => ("url", "httpUrl"),
        (false, _) => ("command", "command"),
    };
    let on = match o.remove(from) {
        Some(Value::String(v)) if !v.is_empty() => v,
        _ => return Err("it has neither a url nor a command".into()),
    };
    if on.contains("${") || (from == "url" && (on.contains('?') || on.contains('@'))) {
        return Err("its address may carry a sign-in, which would show in the process list".into());
    }
    o.insert(to.into(), json!(format!("${{{switch}:-}}")));
    Ok((Value::Object(o), on))
}

/// Gemini's settings, or why amux must leave them alone. Gemini allows comments,
/// which a rewrite would lose, so a file that is not plain JSON is not touched.
fn gemini_settings(file: &Path) -> Result<Value, String> {
    let text = match std::fs::read_to_string(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        read => read.map_err(|e| e.to_string())?,
    };
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let servers = v.get("mcpServers");
    if v.is_object() && servers.is_none_or(Value::is_object) {
        Ok(v)
    } else {
        Err("not the shape Gemini documents".into())
    }
}

/// The registry in the user's Gemini settings, switched on for this launch by
/// the exports returned (a prefix for its command line). `None` when it gets none.
///
/// Gemini has no flag for a server list. It skips a server with an empty address
/// without a word, so each entry reads `${AMUX_MCP_x:-}`: nothing in a Gemini the
/// user starts, the server in one amux starts. The user's own entry keeps its name.
///
/// The first version was an extension. Gemini signs those with a key from the
/// keychain, or from a file when the keychain takes over 2s. On a Mac at load 75
/// it took 2.2 to 4.1s, so the key changed and Gemini dropped the extension
/// (2026-12-26). `mcp.excluded` is no switch either: it also denies the tools.
pub(crate) fn gemini_launch(session: &str, cfg: &EnvFile, gemini_dir: &Path, blank: &BTreeSet<String>) -> Option<String> {
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let servers = registry();
    if !wanted(cfg) || servers.is_empty() {
        return None;
    }
    let _one_at_a_time = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let count = servers.len();
    let unusable = |error: String| {
        tracing::warn!(session, %error, measured = true, n_considered = count, verdict = "mcp_gemini_settings_unusable",
            "Gemini's settings could not take the MCP registry; this worker starts without amux's servers");
    };
    let file = gemini_dir.join("settings.json");
    let mut settings = gemini_settings(&file).map_err(unusable).ok()?;
    let before = settings["mcpServers"].as_object().cloned().unwrap_or_default();
    let mut after = before.clone();
    after.retain(|_, s| !gemini_ours(s));
    let native: BTreeSet<String> = after.keys().cloned().collect();
    let (on, mut left) = resolve(servers.clone(), &native, blank);
    let mut exports = Vec::new();
    for (name, server) in servers.iter().filter(|(n, _)| !native.contains(*n)) {
        let switch = gemini_switch(name);
        match gemini_server(server, &switch) {
            Ok((entry, value)) => {
                after.insert(name.clone(), entry);
                if on.contains_key(name) {
                    exports.push(format!("{switch}={}", sh_quote(&value)));
                }
            }
            Err(why) if on.contains_key(name) => left.push((name.clone(), why)),
            Err(_) => {}
        }
    }
    if after != before {
        settings["mcpServers"] = Value::Object(after);
        super::native_status::write_settings(&file, &settings).map_err(|e| unusable(e.to_string())).ok()?;
    }
    report(session, "gemini", exports.len(), &left);
    (!exports.is_empty()).then(|| format!("export {} && ", exports.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    fn reg() -> Map<String, Value> {
        json!({
            "craft": {"command": "python3", "args": ["/h/o me/mcp_proxy.py"]},
            "gdocs": {"command": "npx", "args": ["-y", "g"], "env": {"G_ID": "${G_ID}"}},
            "mixpeek": {"type": "http", "url": "https://mcp.mixpeek.com/mcp",
                "headers": {"Authorization": "Bearer ${MIXPEEK_API_KEY}"}},
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn the_users_own_server_wins_and_a_blank_key_is_not_started() {
        let (keep, left) = resolve(reg(), &set(&["mixpeek"]), &set(&["G_ID"]));
        assert_eq!(keep.keys().collect::<Vec<_>>(), ["craft"]);
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(left.iter().any(|(n, why)| n == "gdocs" && why == "G_ID is blank"), "{left:?}");
        // A variable no file mentions may come from the shell profile.
        assert_eq!(resolve(reg(), &set(&[]), &set(&[])).0.len(), 3);
        let with_default = json!({"a": {"url": "https://${H:-x}/m"}}).as_object().unwrap().clone();
        assert_eq!(resolve(with_default, &set(&[]), &set(&["H"])).0.len(), 1);
    }

    #[test]
    fn who_gets_the_registry() {
        let on = |pairs: &[(&str, &str)]| {
            let mut c = EnvFile::default();
            pairs.iter().for_each(|(k, v)| c.set(k, v));
            wanted(&c)
        };
        assert!(on(&[]));
        assert!(!on(&[("CC_ISOLATED", "1")]), "a raw CLI was promised no MCP tools");
        assert!(on(&[("CC_ISOLATED", "1"), ("CC_WORK", "1")]), "a Home Work task has the owner's servers");
        assert!(on(&[("CC_ISOLATED", "1"), ("CC_MCP", "on")]));
        for off in ["off", "None", "0"] {
            assert!(!on(&[("CC_MCP", off), ("CC_WORK", "1")]), "CC_MCP={off}");
        }
    }

    #[test]
    fn codex_gets_every_server_and_no_credential() {
        let r = reg();
        let craft = codex_server("craft", &r["craft"]).unwrap();
        assert!(craft.contains(r#"args=["/h/o me/mcp_proxy.py"]"#) && craft.contains("AMUX_CRAFT_ROOTS"), "{craft}");
        assert!(craft.contains(r#"default_tools_approval_mode="approve""#), "unusable under -a never without it: {craft}");
        assert_eq!(
            codex_server("mixpeek", &r["mixpeek"]).unwrap(),
            r#"mcp_servers.mixpeek={url="https://mcp.mixpeek.com/mcp",bearer_token_env_var="MIXPEEK_API_KEY"}"#
        );
        let g = codex_server("gdocs", &r["gdocs"]).unwrap();
        assert!(g.contains(r#"env_vars=["G_ID"]"#) && !g.contains("approve"), "{g}");
        let key = codex_server("k", &json!({"url": "https://x", "headers": {"X-Key": "${K}"}})).unwrap();
        assert!(key.contains(r#"env_http_headers={"X-Key"="K"}"#), "{key}");
        for v in [&craft, &g, &key] {
            assert!(toml::from_str::<toml::Table>(v).is_ok(), "Codex must be able to parse it: {v}");
        }
        for bad in [
            json!({"url": "https://x", "headers": {"Authorization": "Bearer SECRET"}}),
            json!({"url": "https://x/?key=SECRET"}),
            json!({"command": "c", "env": {"K": "SECRET"}}),
            json!({"command": "c", "args": ["${K}"]}),
        ] {
            let why = codex_server("s", &bad).unwrap_err();
            assert!(!why.contains("SECRET"), "{why}");
        }
    }

    #[test]
    fn native_servers_are_read_where_each_cli_keeps_them() {
        let t = tempfile::tempdir().unwrap();
        let (h, repo) = (t.path(), t.path().join("repo"));
        let sub = repo.join("a/b");
        for d in [&sub, &repo.join(".git"), &repo.join(".codex"), &h.join(".claude"), &h.join(".codex")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let project = json!({"mcpServers": {"private": {}, "off": {}}, "enabledMcpjsonServers": ["yes"],
            "disabledMcpServers": ["off"]});
        let doc = json!({"mcpServers": {"mine": {}}, "projects": {
            repo.to_string_lossy().as_ref(): project,
            h.to_string_lossy().as_ref(): {"mcpServers": {"another_folder": {}}}}});
        std::fs::write(h.join(".claude.json"), doc.to_string()).unwrap();
        std::fs::write(repo.join(".mcp.json"), r#"{"mcpServers":{"yes":{},"waiting":{}}}"#).unwrap();
        assert_eq!(claude_native(&h.join(".claude"), h, &sub), set(&["mine", "private", "yes"]));
        std::fs::write(h.join(".codex/config.toml"), "[mcp_servers.one]\ncommand=\"x\"\n").unwrap();
        std::fs::write(repo.join(".codex/config.toml"), "[mcp_servers.two]\ncommand=\"x\"\n").unwrap();
        assert_eq!(codex_native(&h.join(".codex"), &sub), set(&["one", "two"]));
    }

    #[test]
    fn gemini_settings_hold_the_registry_switched_off() {
        let t = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(t.path());
        let (cfg, g, none) = (EnvFile::default(), t.path().join("g"), set(&[]));
        let file = g.join("settings.json");
        assert_eq!(gemini_launch("w", &cfg, &g, &none), None, "no registry, nothing to add");
        let mut servers = reg();
        servers.insert("old".into(), json!({"type": "sse", "url": "https://x/sse"}));
        servers.insert("mine".into(), json!({"command": "amux"}));
        servers.insert("secret".into(), json!({"url": "https://x/?key=SECRET"}));
        let write = |s: &Map<String, Value>| {
            std::fs::write(t.path().join("mcp.json"), json!({"mcpServers": s}).to_string()).unwrap()
        };
        write(&servers);
        std::fs::create_dir_all(&g).unwrap();
        std::fs::write(&file, r#"{"theme":"x","mcpServers":{"mine":{"command":"my own"}}}"#).unwrap();

        let on = gemini_launch("w", &cfg, &g, &set(&["G_ID"])).unwrap();
        assert!(on.starts_with("export ") && on.ends_with(" && "), "{on}");
        assert!(on.contains("AMUX_MCP_mixpeek=") && on.contains("https://mcp.mixpeek.com/mcp"), "{on}");
        assert!(!on.contains("AMUX_MCP_gdocs"), "a blank key is not started: {on}");
        assert!(!on.contains("SECRET") && !on.contains("AMUX_MCP_mine"), "{on}");
        let got = read_json(&file);
        assert_eq!(got["theme"], "x");
        let m = &got["mcpServers"];
        assert_eq!(m["mine"], json!({"command": "my own"}), "the user's own server keeps its name");
        assert_eq!(m["mixpeek"]["httpUrl"], "${AMUX_MCP_mixpeek:-}", "empty, so skipped, in a Gemini the user starts");
        assert_eq!(m["mixpeek"]["headers"]["Authorization"], "Bearer ${MIXPEEK_API_KEY}");
        assert_eq!(m["craft"], json!({"command": "${AMUX_MCP_craft:-}", "args": ["/h/o me/mcp_proxy.py"]}));
        assert_eq!(m["old"], json!({"url": "${AMUX_MCP_old:-}"}));
        assert!(m["secret"].is_null() && !m["gdocs"].is_null(), "{m}");

        let at = || std::fs::metadata(&file).unwrap().modified().unwrap();
        let first = at();
        gemini_launch("w", &cfg, &g, &none).unwrap();
        assert_eq!(at(), first, "nothing new, nothing written");
        servers.remove("old");
        write(&servers);
        gemini_launch("w", &cfg, &g, &none).unwrap();
        let m = read_json(&file)["mcpServers"].clone();
        assert!(m["old"].is_null() && !m["mine"].is_null(), "only amux's own entry goes with the registry's: {m}");

        let commented = "{ // mine\n}";
        std::fs::write(&file, commented).unwrap();
        assert_eq!(gemini_launch("w", &cfg, &g, &none), None);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), commented, "a file amux cannot read is left alone");
        let mut off = EnvFile::default();
        off.set("CC_MCP", "off");
        assert_eq!(gemini_launch("w", &off, &g, &none), None);
        assert_ne!(gemini_switch("a.b"), gemini_switch("a-b"));
    }

    #[test]
    fn a_claude_launch_gets_the_registry_or_its_own_private_copy() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(t.path());
        let cfg = EnvFile::default();
        let dir = t.path().to_string_lossy().into_owned();
        assert_eq!(claude_config("w", &cfg, &dir, &set(&[])), None, "no registry, no flag");
        let reg = json!({"mcpServers": {"amux-t-a": {"command": "a"},
            "amux-t-b": {"command": "b", "env": {"K": "${AMUX_T_BLANK}"}}}});
        std::fs::write(t.path().join("mcp.json"), reg.to_string()).unwrap();
        assert_eq!(claude_config("w", &cfg, &dir, &set(&[])), Some(t.path().join("mcp.json")));
        std::fs::write(t.path().join("amux.env"), "AMUX_T_BLANK=\n").unwrap();
        assert!(blank_vars("w", |k| k == "AMUX_T_BLANK").is_empty(), "filled in later");
        let f = claude_config("w", &cfg, &dir, &blank_vars("w", |_| false)).unwrap();
        assert_eq!(f, t.path().join("mcp-resolved/w.json"));
        let got = read_json(&f);
        assert_eq!(got["mcpServers"].as_object().unwrap().keys().collect::<Vec<_>>(), ["amux-t-a"]);
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
    }
    /// The eval, against the real Mixpeek server with this machine's registry
    /// and CLIs (owner, 2026-12-25: "use the mixpeek mcp as ur eval"). Each CLI
    /// is started with the servers this module hands it, as a Chat turn is, and
    /// must get data back from a read. Costs two short model turns:
    /// `cargo test -p amux-server --lib mixpeek_answers -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a Mixpeek key, both CLIs and the network"]
    fn mixpeek_answers_through_claude_and_codex() {
        let name = "mcp-eval";
        let cfg = EnvFile::default();
        // A home of its own, holding copies: a test must never write to, or
        // install anything in, the home the fleet runs on.
        let real = user_home().join(".amux");
        let t = tempfile::tempdir().unwrap();
        for f in ["mcp.json", "amux.env"] {
            std::fs::copy(real.join(f), t.path().join(f)).unwrap();
        }
        let _home = crate::api::settings::test_env::set_home(t.path());
        let dir = t.path().to_string_lossy().into_owned();
        let blank = blank_vars(name, |_| false);
        let ask = "Use only MCP tools, never the shell. Call the mixpeek server's list_namespaces tool once with limit 1. \
            Reply with the namespace_id it returned and nothing else, or MCP_FAIL and the reason.";
        let file = claude_config(name, &cfg, &dir, &blank).expect("the registry reaches Claude");
        let claude: Vec<String> = ["-p", "--model", "haiku", "--dangerously-skip-permissions"]
            .map(String::from)
            .into_iter()
            .chain([format!("--mcp-config={}", file.to_string_lossy()), ask.to_string()])
            .collect();
        let servers = codex_overrides(name, &cfg, &dir, &blank);
        assert!(servers.iter().any(|s| s.starts_with("mcp_servers.mixpeek=")), "the registry reaches Codex: {servers:?}");
        let codex: Vec<String> = ["exec", "--skip-git-repo-check", "--dangerously-bypass-approvals-and-sandbox"]
            .map(String::from)
            .into_iter()
            .chain(servers.into_iter().flat_map(|v| ["-c".to_string(), v]))
            .chain([ask.to_string()])
            .collect();
        let runs = [("claude", claude), ("codex", codex)].map(|(cli, args)| {
            let script = format!("set -a; . ./amux.env; set +a; {CHAT_CONNECT_LIMIT}exec perl -e 'alarm 180; exec @ARGV' {cli}\"$@\"");
            let mut c = std::process::Command::new("bash");
            c.args(["-c", &script, "eval"]).args(args).current_dir(&dir).stdin(std::process::Stdio::null());
            std::thread::spawn(move || {
                let at = std::time::Instant::now();
                (cli, c.output().unwrap(), at.elapsed())
            })
        });
        for run in runs {
            let (cli, out, took) = run.join().unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            println!("{cli}: {}s: {}", took.as_secs(), text.trim());
            assert!(text.contains("ns_") && !text.contains("MCP_FAIL"), "{cli}: {text}");
        }
    }
}
