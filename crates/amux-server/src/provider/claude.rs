//! Claude Code adapter (RR-0043).
//!
//! Usage comes from the Claude subscription OAuth usage endpoint — a port of
//! the Python probe (`_claude_oauth_token` / `_fetch_claude_usage` in
//! amux-server.py, ~line 3160): read the OAuth token from the macOS keychain
//! (fallback `~/.claude/.credentials.json`), then GET
//! `https://api.anthropic.com/api/oauth/usage`. STRICTLY read-only: one GET,
//! no token refresh. A credential-scoped usage snapshot is cached locally.
//!
//! Invariant 20 discipline: every failure — no token, expired token, spawn
//! error, HTTP error, unparseable body — collapses to
//! [`ProviderUsage::unknown`]. The adapter records what Anthropic reported
//! (utilization percentages) in the unit it was reported in; it never
//! converts a percentage into invented token counts.
//!
//! That collapse is right for CAPACITY ROUTING (which can only act on a
//! number it has) and wrong for a human staring at the Settings meter, so the
//! probe itself is factored out as [`probe_usage_raw`] and returns a
//! DISCRIMINATING [`UsageProbe`]. Two consumers, one probe:
//!
//! The same OAuth token also answers the PUBLIC list-models endpoint
//! ([`probe_models_raw`]) — a separate fact from the usage endpoint above,
//! and the reason `provider::live_catalog` needs no `ANTHROPIC_API_KEY` to
//! keep the Claude model catalog live for an ordinary subscription.
//!
//! - [`ProviderAdapter::usage`] maps `Ok(body)` to windows and every other
//!   variant to `unknown` — Invariant 20 unchanged;
//! - `api/usage.rs` turns each variant into its own reason string and passes
//!   `Ok(body)` through verbatim, because the SPA reads provider-specific
//!   fields (`limits[].scope.model.display_name`, `limits[].group`) that the
//!   normalized `UsageWindow` deliberately discards.
//!
//! Why that split matters: this endpoint answered HTTP 429 during
//! development (2026-08-09, a host running ~95 Claude Code processes), and a
//! rate-limited probe is indistinguishable from a missing credential once
//! both have collapsed to "unknown" — which is exactly how a transient,
//! self-healing condition read as a broken install (ethos rule 4).
//!
//! SECRET DISCIPLINE: the token is read, put in one `Authorization` header,
//! and dropped. It is never logged, never returned, and no [`UsageProbe`]
//! variant can carry it — failures carry a status code or a fixed transport
//! word, never a response body or a `reqwest::Error`'s `Display` (which
//! renders the request URL).

use std::path::PathBuf;
use std::time::Duration;

use amux_core::provider::{
    ProviderCapabilities, ProviderId, ProviderUsage, UsageConfidence, UsageProvenance, UsageWindow,
    UsageWindowKind,
};
use async_trait::async_trait;

use super::{PromptMode, ProviderAdapter};
mod usage_cache;

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// Keychain service name Claude Code stores its credentials under.
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
/// One budget for every external step (keychain subprocess, HTTP call).
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
pub struct ClaudeAdapter;

impl ClaudeAdapter {
    pub fn new() -> Self {
        Self
    }

    fn provider_id() -> ProviderId {
        ProviderId::new("claude-code")
    }
}

#[async_trait]
impl ProviderAdapter for ClaudeAdapter {
    fn id(&self) -> ProviderId {
        Self::provider_id()
    }

    /// Claude Code compacts inside its agent loop and continues the task.
    /// https://code.claude.com/docs/en/how-claude-code-works#when-context-fills-up
    /// AMUX-4366: pasted /compact reminders accumulated in the native input
    /// queue while context kept falling. A submitted message is not compaction.
    fn compaction(&self) -> crate::provider::Compaction {
        crate::provider::Compaction::Automatic
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            // `/model` switches models mid-session without a restart.
            hot_model_switch: true,
            // The OAuth usage endpoint below (UsageProvenance::Api).
            reports_usage: true,
            // stream-json + --include-hook-events (docs/provider-coverage.csv).
            structured_events: true,
            // Stop/UserPromptSubmit/PreToolUse/PostToolUse lifecycle hooks.
            hooks: true,
        }
    }

    async fn usage(&self) -> ProviderUsage {
        // Invariant 20: routing can only act on numbers, so every
        // discriminated failure collapses to `unknown` HERE. The distinctions
        // survive for the human-facing endpoint, which calls the same probe.
        match probe_usage_raw().await.exact_body() {
            Some(body) => ProviderUsage::new(self.id(), map_usage_response(body)),
            None => ProviderUsage::unknown(self.id()),
        }
    }

    async fn models(&self) -> Vec<String> {
        // The subscription OAuth token DOES list models (probe_models_raw,
        // corrected 2026-09-23 — this comment used to claim otherwise); a
        // configured ANTHROPIC_API_KEY is an equally valid fallback credential
        // when it doesn't. live_catalog::worker_model_ids reads whatever the
        // periodic refresh last cached and falls back to the same typed,
        // dated static list this used to call directly when neither
        // credential is available or the last probe failed.
        crate::provider::live_catalog::worker_model_ids("claude")
    }

    fn build_command(&self, prompt_mode: PromptMode) -> Vec<String> {
        match prompt_mode {
            // The fleet-standard interactive launch (backend::SessionSpec's
            // own doc example).
            PromptMode::Interactive => vec!["claude".into()],
            // Headless with structured lifecycle events, per the OpenCode
            // spike (docs/opencode-spike-results.md): stream-json in and out
            // (prompts arrive over stdin), --verbose is REQUIRED by the CLI
            // for stream-json output in print mode.
            PromptMode::HeadlessStructured => vec![
                "claude".into(),
                "--print".into(),
                "--input-format".into(),
                "stream-json".into(),
                "--output-format".into(),
                "stream-json".into(),
                "--verbose".into(),
            ],
        }
    }
}

// ---------------------------------------------------------------------------
// The probe (read-only) — one implementation, two consumers
// ---------------------------------------------------------------------------

/// The outcome of ONE read-only probe of the OAuth usage endpoint.
///
/// Each variant is a distinct cause with a distinct remedy, which is the
/// entire reason this type exists: collapsing them lost the difference
/// between "you are not logged in" (fix your install) and "HTTP 429" (wait,
/// it heals itself), and the Settings meter showed the former for both.
///
/// No variant can carry the token or a response body. `Http` carries the
/// status code only; `Transport` carries a fixed word from a closed set.
#[derive(Debug, Clone, PartialEq)]
pub enum UsageProbe {
    /// 2xx with a JSON body — passed through exactly as Anthropic sent it.
    Ok(serde_json::Value),
    /// No credential in the keychain, and none at `~/.claude/.credentials.json`.
    NoToken,
    /// A credential exists but `expiresAt` is in the past. Any `claude`
    /// command refreshes it; the probe deliberately does not (read-only).
    Expired,
    /// Anthropic answered non-2xx. Status code only.
    Http(u16),
    /// The request never completed: timeout, DNS, TLS, offline.
    Transport(&'static str),
    /// 2xx, but the body was not JSON we could read.
    BadShape,
    /// The only credential is the subscription token the dashboard's "Sign in
    /// with Claude" saved (`claude setup-token`). Anthropic's usage endpoint
    /// refuses that token (401, measured live on a Cloud server 2026-10-21),
    /// so it is not asked: the sign-in works for workers, the plan usage is
    /// simply not reported for it.
    SubscriptionTokenOnly,
    /// A dated reading, possibly historical. Routing accepts only failure=None.
    Snapshot {
        body: serde_json::Value,
        observed_at: i64,
        retry_at: i64,
        failure: Option<Box<UsageProbe>>,
    },
    /// No reading yet; the shared probe has scheduled its next attempt.
    Deferred {
        failure: Box<UsageProbe>,
        retry_at: i64,
    },
}
impl UsageProbe {
    pub(crate) fn exact_body(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Ok(body)
            | Self::Snapshot {
                body,
                failure: None,
                ..
            } => Some(body),
            _ => None,
        }
    }
}

/// One read-only GET of the subscription usage endpoint, with the cause of
/// any failure preserved. Port of Python's `_fetch_claude_usage`, minus the
/// shaping (callers shape) — same URL, same three headers, same
/// keychain-then-file credential order, same expiry check.
pub async fn probe_usage_raw() -> UsageProbe {
    use sha2::{Digest, Sha256};
    static CACHE: tokio::sync::Mutex<Option<usage_cache::UsageCache>> =
        tokio::sync::Mutex::const_new(None);
    // Hold the lock through the request: dashboard, routing and reserve share
    // the same in-flight result rather than issuing competing account probes.
    let mut guard = CACHE.lock().await;
    let Some(token) = oauth_token().await else {
        return UsageProbe::NoToken;
    };
    if token.from_env {
        return UsageProbe::SubscriptionTokenOnly;
    }
    if token.expires_at_ms > 0 && chrono::Utc::now().timestamp_millis() > token.expires_at_ms {
        return UsageProbe::Expired;
    }
    let credential = format!("{:x}", Sha256::digest(token.access_token.as_bytes()));
    let now = chrono::Utc::now().timestamp();
    let path = usage_cache::cache_path();
    if guard
        .as_ref()
        .is_none_or(|c| !c.credential_matches(&credential))
    {
        *guard = Some(usage_cache::UsageCache::load(&path, &credential, now));
    }
    let cache = guard.as_mut().expect("initialized usage cache");
    cache.refresh(&path, now, || fetch_usage(&token)).await
}

async fn fetch_usage(token: &OauthToken) -> (UsageProbe, Option<u64>) {
    let Ok(client) = reqwest::Client::builder().timeout(PROBE_TIMEOUT).build() else {
        return (UsageProbe::Transport("client"), None);
    };
    let resp = client
        .get(USAGE_URL)
        .header("Authorization", format!("Bearer {}", token.access_token))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("anthropic-version", "2023-06-01")
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) if e.is_timeout() => return (UsageProbe::Transport("timeout"), None),
        Err(e) if e.is_connect() => return (UsageProbe::Transport("connect"), None),
        Err(_) => return (UsageProbe::Transport("request"), None),
    };
    let status = resp.status();
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.parse::<u64>().ok().or_else(|| {
                chrono::DateTime::parse_from_rfc2822(v)
                    .ok()
                    .map(|at| (at.timestamp() - chrono::Utc::now().timestamp()).max(0) as u64)
            })
        });
    if !status.is_success() {
        return (UsageProbe::Http(status.as_u16()), retry_after);
    }
    match resp.json::<serde_json::Value>().await {
        Ok(body) if !map_usage_response(&body).is_empty() => (UsageProbe::Ok(body), None),
        _ => (UsageProbe::BadShape, None),
    }
}

const MODELS_URL: &str = "https://api.anthropic.com/v1/models?limit=1000";

/// One read-only GET of the PUBLIC list-models endpoint, using the SAME
/// subscription OAuth token [`probe_usage_raw`] already reads. This is a
/// separate, undocumented fact from what the module doc above claims
/// ("Subscription OAuth has no listing endpoint") — that claim was checked
/// against the OAuth *usage* endpoint only. Verified live 2026-09-23: the
/// bearer token this crate already holds for every Claude Code subscription
/// answers HTTP 200 here too, and included `claude-opus-5-5` ("Claude Opus
/// 5.5") the same day it shipped. `live_catalog` prefers this over a
/// standalone `ANTHROPIC_API_KEY` for exactly that reason: it needs no setup
/// beyond the subscription every user already has.
///
/// Same SECRET DISCIPLINE as [`fetch_usage`]: the token goes into one header
/// and is dropped; every error is a fixed word or a status code, never a
/// body or a `reqwest::Error`'s `Display`.
pub(crate) async fn probe_models_raw() -> Result<Vec<String>, String> {
    let Some(token) = oauth_token().await else {
        return Err("no_token".to_string());
    };
    if token.expires_at_ms > 0 && chrono::Utc::now().timestamp_millis() > token.expires_at_ms {
        return Err("expired".to_string());
    }
    let Ok(client) = reqwest::Client::builder().timeout(PROBE_TIMEOUT).build() else {
        return Err("client".to_string());
    };
    let resp = client
        .get(MODELS_URL)
        .header("Authorization", format!("Bearer {}", token.access_token))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("anthropic-version", "2023-06-01")
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) if e.is_timeout() => return Err("timeout".to_string()),
        Err(e) if e.is_connect() => return Err("connect".to_string()),
        Err(_) => return Err("request".to_string()),
    };
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("http_{}", status.as_u16()));
    }
    let body: serde_json::Value = resp.json().await.map_err(|_| "bad_shape".to_string())?;
    let ids: Vec<String> = body
        .get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(str::to_string))
                .collect()
        })
        .ok_or("bad_shape".to_string())?;
    if ids.is_empty() {
        return Err("empty".to_string());
    }
    Ok(ids)
}

// ---------------------------------------------------------------------------
// OAuth token (read-only)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct OauthToken {
    access_token: String,
    /// Unix ms; 0 = the credential did not say.
    expires_at_ms: i64,
    /// Read from CLAUDE_CODE_OAUTH_TOKEN (the dashboard sign-in), not from
    /// the keychain or ~/.claude.
    from_env: bool,
}

/// Both credential stores hold the same JSON shape:
/// `{"claudeAiOauth": {"accessToken": "...", "expiresAt": 1234567890123}}`.
fn parse_credentials_json(raw: &str) -> Option<OauthToken> {
    let v: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    let oauth = v.get("claudeAiOauth")?;
    let access_token = oauth.get("accessToken")?.as_str()?.to_string();
    if access_token.is_empty() {
        return None;
    }
    let expires_at_ms = oauth.get("expiresAt").and_then(|e| e.as_i64()).unwrap_or(0);
    Some(OauthToken {
        access_token,
        expires_at_ms,
        from_env: false,
    })
}

/// macOS keychain, the primary store. On hosts without `security` (Linux CI)
/// the spawn fails and we fall through to the file — same presence/absence
/// logic as the Python probe, no platform branch.
async fn keychain_token() -> Option<OauthToken> {
    keychain_token_at(KEYCHAIN_SERVICE).await
}

async fn keychain_token_at(service: &str) -> Option<OauthToken> {
    let out = tokio::time::timeout(
        PROBE_TIMEOUT,
        tokio::process::Command::new("security")
            .args(["find-generic-password", "-s", service, "-w"])
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_credentials_json(std::str::from_utf8(&out.stdout).ok()?)
}

fn file_token() -> Option<OauthToken> {
    let home = std::env::var_os("HOME")?;
    let path = PathBuf::from(home)
        .join(".claude")
        .join(".credentials.json");
    parse_credentials_json(&std::fs::read_to_string(path).ok()?)
}

async fn oauth_token() -> Option<OauthToken> {
    if let Some(t) = keychain_token().await {
        return Some(t);
    }
    file_token().or_else(|| env_token(crate::api::settings::effective_env(&crate::config::amux_home(), "CLAUDE_CODE_OAUTH_TOKEN")))
}

// ---------------------------------------------------------------------------
// Claude profiles: one login per CLAUDE_CONFIG_DIR
// ---------------------------------------------------------------------------

/// The keychain service Claude Code stores a config folder's login under.
/// With `CLAUDE_CONFIG_DIR` unset it is [`KEYCHAIN_SERVICE`]; with it set,
/// Claude Code appends the first 8 hex digits of the SHA-256 of the folder
/// string exactly as the variable held it (measured 2026-12-18:
/// `~/.claude-team` → `Claude Code-credentials-440743c1`, which is
/// `sha256("/Users/javan/.claude-team")[..8]`). A wrapper that routes repos to
/// a second account this way (owner's Teams login under ~/Repos/watrfall)
/// leaves the default entry untouched, so the usage probe above never saw it.
pub fn keychain_service_for(config_dir: &str) -> String {
    use sha2::{Digest, Sha256};
    let dir = config_dir.trim();
    if dir.is_empty() {
        return KEYCHAIN_SERVICE.to_string();
    }
    let hex = format!("{:x}", Sha256::digest(dir.as_bytes()));
    format!("{KEYCHAIN_SERVICE}-{}", &hex[..8])
}

/// One read-only usage probe for the login of a non-default config folder:
/// its own keychain entry, else `<dir>/.credentials.json` (Linux). Each folder
/// keeps its own credential-scoped cache, in memory and on disk, so probing a
/// second profile never evicts the default one's reading or backoff.
pub async fn probe_usage_for_config_dir(config_dir: &str) -> UsageProbe {
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::sync::Arc;
    type Slot = Arc<tokio::sync::Mutex<Option<usage_cache::UsageCache>>>;
    static SLOTS: std::sync::Mutex<Option<HashMap<String, Slot>>> = std::sync::Mutex::new(None);
    let service = keychain_service_for(config_dir);
    let slot = {
        let mut slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        slots.get_or_insert_with(HashMap::new).entry(service.clone()).or_default().clone()
    };
    // Held through the request, as the default probe does: concurrent readers
    // of one profile share one in-flight result.
    let mut guard = slot.lock().await;
    let token = match keychain_token_at(&service).await {
        Some(t) => Some(t),
        None => std::fs::read_to_string(PathBuf::from(config_dir.trim()).join(".credentials.json"))
            .ok()
            .and_then(|raw| parse_credentials_json(&raw)),
    };
    let Some(token) = token else {
        return UsageProbe::NoToken;
    };
    if token.expires_at_ms > 0 && chrono::Utc::now().timestamp_millis() > token.expires_at_ms {
        return UsageProbe::Expired;
    }
    let credential = format!("{:x}", Sha256::digest(token.access_token.as_bytes()));
    let now = chrono::Utc::now().timestamp();
    let suffix = service.rsplit('-').next().unwrap_or("profile");
    let path = crate::config::amux_home().join(format!("cache/claude-usage-{suffix}.json"));
    if guard.as_ref().is_none_or(|c| !c.credential_matches(&credential)) {
        *guard = Some(usage_cache::UsageCache::load(&path, &credential, now));
    }
    let cache = guard.as_mut().expect("initialized usage cache");
    cache.refresh(&path, now, || fetch_usage(&token)).await
}

/// The subscription token the dashboard's "Sign in with Claude" saves
/// (`claude setup-token`, CLAUDE_CODE_OAUTH_TOKEN in server.env). Without this
/// a server signed in that way read "No Claude subscription token on this host"
/// in Settings forever. Its expiry is not stored, so 0 (the endpoint decides).
fn env_token(value: Option<String>) -> Option<OauthToken> {
    let v = value?.trim().to_string();
    (!v.is_empty()).then_some(OauthToken { access_token: v, expires_at_ms: 0, from_env: true })
}

// ---------------------------------------------------------------------------
// Response mapping (pure — this is what the unit tests exercise)
// ---------------------------------------------------------------------------

/// Map the OAuth usage response into normalized windows. Two shapes exist in
/// the wild:
///
/// - primary shape: top-level `five_hour` / `seven_day` / `seven_day_opus`
///   objects, each `{utilization, resets_at}` (live-verified 2026-08-09; an
///   absent/null window like `seven_day_opus` on a non-Opus plan simply maps
///   to no window);
/// - the `limits[]` array (what the Python dashboard's `loadUsage()`
///   consumes): entries of `{kind, percent, resets_at, ...}` where
///   `kind == "session"` (live) / `"worker"` (older) is the 5-hour window and
///   weekly/`weekly_scoped` entries are 7-day windows.
///
/// The live endpoint currently returns BOTH at once, describing the same
/// facts — so `limits[]` is a FALLBACK, consumed only when the primary shape
/// yields nothing; mapping both would record each window twice.
///
/// Anthropic reports UTILIZATION PERCENTAGES, not token counts — so the
/// window records exactly that: `used` = reported percent, `limit` = 100
/// (definitional for a percentage, not invented). `used >= limit` means the
/// window is exhausted; over 100 is legal (over-limit is a real state).
/// Entries whose kind we cannot classify are SKIPPED, never guessed into a
/// window kind they might not be (Invariant 20).
fn map_usage_response(v: &serde_json::Value) -> Vec<UsageWindow> {
    let mut windows = Vec::new();

    for (key, kind) in [
        ("five_hour", UsageWindowKind::Rolling),
        ("seven_day", UsageWindowKind::Weekly),
        ("seven_day_opus", UsageWindowKind::Weekly),
    ] {
        if let Some(obj) = v.get(key) {
            if let Some(w) = window_from_percent(obj.get("utilization"), obj.get("resets_at"), kind)
            {
                windows.push(w);
            }
        }
    }
    if !windows.is_empty() {
        return windows;
    }

    if let Some(limits) = v.get("limits").and_then(|l| l.as_array()) {
        for entry in limits {
            let kind_str = entry.get("kind").and_then(|k| k.as_str()).unwrap_or("");
            let group = entry.get("group").and_then(|g| g.as_str()).unwrap_or("");
            let kind = if kind_str == "session" || kind_str == "worker" {
                UsageWindowKind::Rolling
            } else if kind_str.starts_with("weekly") || group == "weekly" {
                UsageWindowKind::Weekly
            } else {
                continue; // unclassifiable: skip, never guess
            };
            if let Some(w) = window_from_percent(entry.get("percent"), entry.get("resets_at"), kind)
            {
                windows.push(w);
            }
        }
    }

    windows
}

/// One window from a reported percent + optional ISO-8601 reset time.
/// No numeric percent -> no window (a window with nothing reported would be
/// `Unknown`, and the aggregate already expresses that with zero windows).
fn window_from_percent(
    percent: Option<&serde_json::Value>,
    resets_at: Option<&serde_json::Value>,
    kind: UsageWindowKind,
) -> Option<UsageWindow> {
    let pct = percent?.as_f64()?;
    if !pct.is_finite() || pct < 0.0 {
        return None;
    }
    let resets_at = resets_at
        .and_then(|r| r.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&chrono::Utc));
    Some(UsageWindow {
        window_kind: kind,
        used: Some(pct.round() as u64),
        limit: Some(100),
        resets_at,
        confidence: UsageConfidence::Exact, // the provider reported it directly
        provenance: UsageProvenance::Api,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The suffix Claude Code itself wrote on this Mac for `~/.claude-team`
    /// (keychain entry `Claude Code-credentials-440743c1`, 2026-12-18). A
    /// different hash or length finds no credential and reads "no token".
    #[test]
    fn a_config_folder_login_is_read_from_its_own_keychain_entry() {
        assert_eq!(keychain_service_for("/Users/javan/.claude-team"), "Claude Code-credentials-440743c1");
        assert_eq!(keychain_service_for(""), "Claude Code-credentials");
        assert_eq!(keychain_service_for("  "), "Claude Code-credentials");
    }

    #[test]
    fn a_saved_subscription_token_is_a_usage_credential() {
        let t = env_token(Some(" sk-ant-oat01-fake-token \n".into())).expect("token");
        assert_eq!((t.access_token.as_str(), t.expires_at_ms, t.from_env), ("sk-ant-oat01-fake-token", 0, true));
        assert!(env_token(Some("  ".into())).is_none());
        assert!(env_token(None).is_none());
    }

    // -- response mapping (the network-free contract) ----------------------

    #[test]
    fn maps_documented_probe_shape() {
        let fixture = serde_json::json!({
            "five_hour":      {"utilization": 34.4, "resets_at": "2026-08-09T18:00:00Z"},
            "seven_day":      {"utilization": 71.6, "resets_at": "2026-08-12T00:00:00+00:00"},
            "seven_day_opus": {"utilization": 0,    "resets_at": null},
        });
        let windows = map_usage_response(&fixture);
        assert_eq!(windows.len(), 3);

        assert_eq!(windows[0].window_kind, UsageWindowKind::Rolling);
        assert_eq!(windows[0].used, Some(34));
        assert_eq!(windows[0].limit, Some(100));
        assert_eq!(
            windows[0].resets_at.unwrap().to_rfc3339(),
            "2026-08-09T18:00:00+00:00"
        );

        assert_eq!(windows[1].window_kind, UsageWindowKind::Weekly);
        assert_eq!(windows[1].used, Some(72)); // rounded, not truncated
        assert_eq!(windows[2].window_kind, UsageWindowKind::Weekly);
        assert_eq!(windows[2].used, Some(0)); // a REPORTED zero, kept as such
        assert_eq!(windows[2].resets_at, None);

        for w in &windows {
            assert_eq!(w.confidence, UsageConfidence::Exact);
            assert_eq!(w.provenance, UsageProvenance::Api);
        }
    }

    #[test]
    fn maps_live_limits_array_shape_as_fallback() {
        // The limits[] shape alone (no top-level windows): session
        // (kind="session" live / "worker" older), weekly-all, and per-model
        // weekly_scoped entries.
        let fixture = serde_json::json!({
            "limits": [
                {"kind": "session", "percent": 12, "resets_at": "2026-08-09T20:00:00Z"},
                {"kind": "worker", "percent": 9, "resets_at": "2026-08-09T20:00:00Z"},
                {"kind": "weekly_all", "group": "weekly", "percent": 55,
                 "resets_at": "2026-08-13T07:00:00Z"},
                {"kind": "weekly_scoped", "percent": 103,
                 "scope": {"model": {"display_name": "Opus"}},
                 "resets_at": "2026-08-13T07:00:00Z"},
                {"kind": "mystery_future_kind", "percent": 5},
                {"kind": "weekly_all", "group": "weekly"}
            ]
        });
        let windows = map_usage_response(&fixture);
        // mystery kind skipped (never guessed); percent-less entry skipped
        // (nothing reported -> no window, not a fabricated one).
        assert_eq!(windows.len(), 4);
        assert_eq!(windows[0].window_kind, UsageWindowKind::Rolling);
        assert_eq!(windows[0].used, Some(12));
        assert_eq!(windows[1].window_kind, UsageWindowKind::Rolling);
        assert_eq!(windows[1].used, Some(9));
        assert_eq!(windows[2].window_kind, UsageWindowKind::Weekly);
        assert_eq!(windows[2].used, Some(55));
        // Over-limit stays visible: 103/100, remaining saturates to 0.
        assert_eq!(windows[3].used, Some(103));
        assert_eq!(windows[3].remaining(), Some(0));
        assert_eq!(windows[3].overage(), Some(3));
    }

    #[test]
    fn both_shapes_present_maps_primary_only() {
        // The live endpoint (verified 2026-08-09) carries BOTH shapes
        // describing the same facts; mapping both would record each window
        // twice, and a doubled window is a small lie about what was reported.
        let fixture = serde_json::json!({
            "five_hour": {"utilization": 58.0, "resets_at": "2026-08-09T19:00:00+00:00"},
            "seven_day": {"utilization": 12.0, "resets_at": "2026-08-16T01:00:00+00:00"},
            "seven_day_opus": null, // absent window on this plan: no window, not a zero
            "limits": [
                {"kind": "session", "percent": 58, "resets_at": "2026-08-09T19:00:00Z"},
                {"kind": "weekly_all", "percent": 12, "resets_at": "2026-08-16T01:00:00Z"},
                {"kind": "weekly_scoped", "percent": 20, "resets_at": "2026-08-16T01:00:00Z"}
            ]
        });
        let windows = map_usage_response(&fixture);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].window_kind, UsageWindowKind::Rolling);
        assert_eq!(windows[0].used, Some(58));
        assert_eq!(windows[1].window_kind, UsageWindowKind::Weekly);
        assert_eq!(windows[1].used, Some(12));
    }

    #[test]
    fn unparseable_or_empty_bodies_yield_zero_windows() {
        for fixture in [
            serde_json::json!({}),
            serde_json::json!({"available": false, "reason": "no token"}),
            serde_json::json!({"five_hour": {"resets_at": "2026-08-09T18:00:00Z"}}),
            serde_json::json!({"five_hour": {"utilization": "lots"}}),
            serde_json::json!({"five_hour": {"utilization": -3}}),
            serde_json::json!({"limits": "not-an-array"}),
            serde_json::json!([1, 2, 3]),
        ] {
            let windows = map_usage_response(&fixture);
            assert!(
                windows.is_empty(),
                "expected no windows for {fixture}, got {windows:?}"
            );
            // Zero windows -> headline Unknown: the honest aggregate.
            let usage = ProviderUsage::new(ClaudeAdapter::provider_id(), windows);
            assert_eq!(usage.confidence(), UsageConfidence::Unknown);
        }
    }

    #[test]
    fn bad_reset_timestamps_drop_the_timestamp_not_the_window() {
        let fixture = serde_json::json!({
            "five_hour": {"utilization": 50, "resets_at": "not-a-date"},
        });
        let windows = map_usage_response(&fixture);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used, Some(50));
        assert_eq!(windows[0].resets_at, None);
    }

    // -- credential parsing ------------------------------------------------

    #[test]
    fn parses_credentials_json_shape() {
        let raw = r#"{"claudeAiOauth": {"accessToken": "sk-ant-oat-xyz",
                       "expiresAt": 1791234567000}}"#;
        let tok = parse_credentials_json(raw).unwrap();
        assert_eq!(tok.access_token, "sk-ant-oat-xyz");
        assert_eq!(tok.expires_at_ms, 1791234567000);

        // Missing expiresAt is legal (0 = did not say), missing/empty token
        // is not a credential at all.
        let tok = parse_credentials_json(r#"{"claudeAiOauth":{"accessToken":"t"}}"#).unwrap();
        assert_eq!(tok.expires_at_ms, 0);
        assert!(parse_credentials_json(r#"{"claudeAiOauth":{"accessToken":""}}"#).is_none());
        assert!(parse_credentials_json(r#"{"somethingElse":{}}"#).is_none());
        assert!(parse_credentials_json("not json").is_none());
    }

    // -- adapter surface ---------------------------------------------------

    #[test]
    fn capabilities_are_the_full_set() {
        let caps = ClaudeAdapter::new().capabilities();
        assert!(caps.hooks);
        assert!(caps.structured_events);
        assert!(caps.hot_model_switch);
        assert!(caps.reports_usage);
    }

    #[test]
    fn commands_are_well_formed() {
        let a = ClaudeAdapter::new();
        let interactive = a.build_command(PromptMode::Interactive);
        assert_eq!(interactive[0], "claude");
        assert!(!interactive.contains(&"--dangerously-skip-permissions".to_string()));
        let headless = a.build_command(PromptMode::HeadlessStructured);
        assert_eq!(headless[0], "claude");
        // stream-json output in print mode requires --verbose, or the CLI
        // rejects the invocation — a session that dies at spawn.
        assert!(headless.contains(&"--verbose".to_string()));
        assert!(headless.contains(&"stream-json".to_string()));
        assert!(!headless.contains(&"--dangerously-skip-permissions".to_string()));
    }

    // -- live probe (network + keychain) -----------------------------------

    /// Real read-only probe against api.anthropic.com using this host's
    /// credentials. #[ignore] because CI has no keychain and no token; run
    /// manually with: cargo test -p amux-server provider -- --ignored
    ///
    /// This test used to assert only over `usage.windows`, which is vacuous
    /// when the probe fails: zero windows iterates zero times, so it passed
    /// green for the entire period the meter was dark. It now asserts the
    /// DISCRIMINATOR — a host that has a credential must never report
    /// `NoToken` — which is the specific claim the old version could not make.
    #[tokio::test]
    #[ignore]
    async fn live_usage_probe_is_honest() {
        let probe = probe_usage_raw().await;
        // The cause, never the credential.
        let tag = match &probe {
            UsageProbe::Ok(_) => "ok".to_string(),
            UsageProbe::NoToken => "no_token".into(),
            UsageProbe::Expired => "expired".into(),
            UsageProbe::Http(c) => format!("http_{c}"),
            UsageProbe::Transport(w) => format!("transport_{w}"),
            UsageProbe::BadShape => "bad_shape".into(),
            UsageProbe::SubscriptionTokenOnly => "subscription_token_only".into(),
            UsageProbe::Snapshot { failure, .. } => if failure.is_some() {
                "last_known"
            } else {
                "fresh"
            }
            .into(),
            UsageProbe::Deferred { .. } => "retry_scheduled".into(),
        };
        eprintln!("live probe outcome: {tag}");

        // The assertion that would have caught the original defect: if this
        // host HAS a credential, "no token" is a lie.
        if oauth_token().await.is_some() {
            assert!(
                !matches!(probe, UsageProbe::NoToken),
                "a credential exists but the probe reported NoToken"
            );
        }
        if let Some(body) = probe.exact_body() {
            let windows = map_usage_response(body);
            // A 2xx body that maps to nothing means the response shape moved
            // under us — the failure mode a pass-through endpoint hides.
            assert!(
                !windows.is_empty(),
                "2xx body produced no windows: response shape drift"
            );
            for w in &windows {
                assert_eq!(w.confidence, UsageConfidence::Exact);
                assert_eq!(w.provenance, UsageProvenance::Api);
                assert!(w.used.is_some() && w.limit == Some(100));
            }
        }
        // Full conformance, network included, belongs here and only here.
        super::super::conformance(&ClaudeAdapter::new()).await;
    }
}
