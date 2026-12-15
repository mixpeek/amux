//! Browser grants for the social connectors: x, linkedin and instagram.
//!
//! These rows stay `Auth::ApiKey` in the registry, because what the native
//! publishers read is one access token in server.env (`X_ACCESS_TOKEN`, or
//! `X_ACCESS_TOKEN_<ACCOUNT>` for a named account, see `social::credential`).
//! Pasting that token keeps working. This module adds the other way to set
//! it: a Buffer-style browser grant that runs through the broker's own
//! pieces (the `auth` handler, the pending-state file, the single-use state,
//! the `/api/connectors/{family}/callback` route), and writes the token to
//! the same key a paste would.
//!
//! Stored keys, per platform (`_<ACCOUNT>` appended when the connect request
//! names an account):
//!
//! * x: `X_ACCESS_TOKEN`, `X_REFRESH_TOKEN`, `X_TOKEN_EXPIRES_AT`
//! * linkedin: `LINKEDIN_ACCESS_TOKEN`, `LINKEDIN_TOKEN_EXPIRES_AT`, and
//!   `LINKEDIN_REFRESH_TOKEN` only when LinkedIn returns one
//! * instagram: `INSTAGRAM_ACCESS_TOKEN`, `INSTAGRAM_TOKEN_EXPIRES_AT`
//!
//! `*_TOKEN_EXPIRES_AT` is unix seconds. [`refresh_in`] reads it before a
//! publish and refreshes a token close to expiry (X: 5 minutes, since X
//! tokens last 2 hours; LinkedIn and Instagram: 7 days of their 60). A pasted
//! token has no expiry key and is never refreshed.
//!
//! Hosts are overridable for tests through `AMUX_X_OAUTH_BASE`,
//! `AMUX_LINKEDIN_OAUTH_BASE` and `AMUX_INSTAGRAM_OAUTH_BASE` (server.env,
//! then the process env).
//!
//! Verdicts: `social_oauth_started`, `social_oauth_connected`,
//! `social_oauth_exchange_failed`, `social_oauth_refreshed`,
//! `social_oauth_refresh_failed`, `social_token_expiring` (from [`sweep_in`]).
//! No token value is ever logged or returned.

use super::*;
use std::collections::BTreeMap;

pub(super) struct Spec {
    pub id: &'static str,
    label: &'static str,
    client_id_env: &'static str,
    client_secret_env: &'static str,
    token_env: &'static str,
    refresh_env: &'static str,
    expiry_env: &'static str,
    base_env: &'static str,
    /// Refresh when the stored expiry is closer than this.
    refresh_within_s: f64,
    console: &'static str,
}

const SPECS: &[Spec] = &[
    Spec {
        id: "x",
        label: "X",
        client_id_env: "X_CLIENT_ID",
        client_secret_env: "X_CLIENT_SECRET",
        token_env: "X_ACCESS_TOKEN",
        refresh_env: "X_REFRESH_TOKEN",
        expiry_env: "X_TOKEN_EXPIRES_AT",
        base_env: "AMUX_X_OAUTH_BASE",
        refresh_within_s: 300.0,
        console: "https://developer.x.com/en/portal/dashboard",
    },
    Spec {
        id: "linkedin",
        label: "LinkedIn",
        client_id_env: "LINKEDIN_CLIENT_ID",
        client_secret_env: "LINKEDIN_CLIENT_SECRET",
        token_env: "LINKEDIN_ACCESS_TOKEN",
        refresh_env: "LINKEDIN_REFRESH_TOKEN",
        expiry_env: "LINKEDIN_TOKEN_EXPIRES_AT",
        base_env: "AMUX_LINKEDIN_OAUTH_BASE",
        refresh_within_s: 7.0 * 86400.0,
        console: "https://www.linkedin.com/developers/apps",
    },
    Spec {
        id: "instagram",
        label: "Instagram",
        client_id_env: "INSTAGRAM_APP_ID",
        client_secret_env: "INSTAGRAM_APP_SECRET",
        token_env: "INSTAGRAM_ACCESS_TOKEN",
        refresh_env: "INSTAGRAM_REFRESH_TOKEN",
        expiry_env: "INSTAGRAM_TOKEN_EXPIRES_AT",
        base_env: "AMUX_INSTAGRAM_OAUTH_BASE",
        refresh_within_s: 7.0 * 86400.0,
        console: "https://developers.facebook.com/apps",
    },
];

/// The browser-grant spec for a connector id, when it has one.
pub(super) fn spec(id: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.id == id)
}

/// The client env NAMES (never values) a grant needs, for the list view.
pub(super) fn client_envs(s: &Spec) -> [&'static str; 2] {
    [s.client_id_env, s.client_secret_env]
}

pub(super) fn redirect_uri(s: &Spec) -> String {
    format!("{}/api/connectors/{}/callback", origin(), s.id)
}

struct Endpoints {
    authorize: String,
    token: String,
    /// Instagram only: short-lived to long-lived exchange.
    exchange: String,
    refresh: String,
}

fn endpoints(s: &Spec, file_env: &BTreeMap<String, String>) -> Endpoints {
    let over = env_val(file_env, s.base_env).map(|b| b.trim_end_matches('/').to_string());
    let host = |default: &str| over.clone().unwrap_or_else(|| default.to_string());
    match s.id {
        "x" => {
            let token = format!("{}/2/oauth2/token", host("https://api.x.com"));
            Endpoints {
                authorize: format!("{}/i/oauth2/authorize", host("https://x.com")),
                refresh: token.clone(),
                token,
                exchange: String::new(),
            }
        }
        "linkedin" => {
            let token = format!("{}/oauth/v2/accessToken", host("https://www.linkedin.com"));
            Endpoints {
                authorize: format!("{}/oauth/v2/authorization", host("https://www.linkedin.com")),
                refresh: token.clone(),
                token,
                exchange: String::new(),
            }
        }
        _ => Endpoints {
            authorize: format!("{}/oauth/authorize", host("https://www.instagram.com")),
            token: format!("{}/oauth/access_token", host("https://api.instagram.com")),
            exchange: format!("{}/access_token", host("https://graph.instagram.com")),
            refresh: format!("{}/refresh_access_token", host("https://graph.instagram.com")),
        },
    }
}

pub(super) fn scopes(s: &Spec, file_env: &BTreeMap<String, String>) -> String {
    match s.id {
        "x" => "tweet.read tweet.write users.read media.write offline.access".into(),
        "linkedin" => {
            let mut v = "openid profile w_member_social".to_string();
            if env_val(file_env, "AMUX_LINKEDIN_ORG_SCOPES").as_deref() == Some("1") {
                v.push_str(" w_organization_social r_organization_social");
            }
            v
        }
        _ => "instagram_business_basic,instagram_business_content_publish,instagram_business_manage_insights".into(),
    }
}

/// The `<KEY>_<ACCOUNT>` suffix `social::credential` reads: upper-case
/// alphanumerics, everything else `_`.
fn slug(account: &str) -> String {
    account
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
        .collect()
}

fn keyed(base: &str, slug: &str) -> String {
    if slug.is_empty() {
        base.to_string()
    } else {
        format!("{base}_{slug}")
    }
}

/// The provider's own error words, never the whole body (a body can carry a
/// token on a partial success).
fn provider_error(body: &Value) -> String {
    let pick = |k: &str| {
        body.get(k)
            .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.get("message").and_then(Value::as_str).map(str::to_string)))
    };
    let parts: Vec<String> = ["error", "error_description", "error_message", "message", "detail"]
        .iter()
        .filter_map(|k| pick(k))
        .collect();
    if parts.is_empty() {
        "no error description".into()
    } else {
        parts.join(": ")
    }
}

fn access_of(body: &Value) -> Option<String> {
    body.get("access_token")
        .or_else(|| body.get("data").and_then(|d| d.get(0)).and_then(|d| d.get("access_token")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn expires_in(body: &Value) -> Option<f64> {
    body.get("expires_in").and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
}

/// `POST /api/connectors/{x,linkedin,instagram}/auth[?account=]`: mint state
/// (and a PKCE verifier for X), persist the pending grant, return the
/// consent URL.
pub(super) async fn begin(ctx: &ConnectorsCtx, s: &Spec, account: &str) -> Response {
    let file_env = parse_env_file(&ctx.home.join("server.env"));
    let client_id = resolve_cred_in(&ctx.home, &file_env, "Social", s.client_id_env);
    let secret = resolve_cred_in(&ctx.home, &file_env, "Social", s.client_secret_env);
    let Some(client_id) = client_id.filter(|_| secret.is_some()) else {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "error": "client credentials not set",
                "need_env": client_envs(s),
                "how": format!("paste the {} app's client id and secret into server.env (POST /api/connectors/{}/credentials), or paste an access token as {} instead", s.label, s.id, s.token_env),
            })),
        )
            .into_response();
    };
    if s.id == "instagram" {
        if let Some(name) = facebook_app_name(ctx, &file_env, &client_id, secret.as_deref().unwrap_or_default()).await {
            tracing::warn!(platform = s.id, app = %name, verdict = "instagram_app_id_is_facebook_app", "INSTAGRAM_APP_ID is a Facebook App ID; Instagram login answers Invalid platform app");
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "ok": false,
                    "error": format!("INSTAGRAM_APP_ID is the Facebook App ID of \"{name}\". Instagram login needs the Instagram app ID and Instagram app secret, or Instagram answers \"Invalid platform app\"."),
                    "code": "instagram_app_id_is_facebook_app",
                    "need_env": client_envs(s),
                    "how": "In the Meta app, open Instagram > API setup with Instagram login, copy the Instagram app ID and Instagram app secret, and set them as INSTAGRAM_APP_ID and INSTAGRAM_APP_SECRET (POST /api/connectors/instagram/credentials).",
                    "console_url": s.console,
                })),
            )
                .into_response();
        }
    }
    let ep = endpoints(s, &file_env);
    let redirect = redirect_uri(s);
    let scope = scopes(s, &file_env);
    let state = token_urlsafe(24);
    let mut url = format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={state}",
        ep.authorize,
        urlencode(&client_id),
        urlencode(&redirect),
        urlencode(&scope),
    );
    let verifier = if s.id == "x" {
        let verifier = token_urlsafe(64);
        let challenge = base64url_nopad(&Sha256::digest(verifier.as_bytes()));
        url.push_str(&format!("&code_challenge={challenge}&code_challenge_method=S256"));
        Some(verifier)
    } else {
        None
    };
    if let Err(e) = pending_save(&ctx.home, &state, s.id, account, verifier.as_deref()) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("could not persist pending auth state: {e}") })),
        )
            .into_response();
    }
    let sl = slug(account);
    tracing::info!(platform = s.id, account, redirect_uri = %redirect, verdict = "social_oauth_started", "social connector grant started");
    Json(json!({
        "ok": true,
        "auth": "oauth2",
        "authorize_url": url,
        "redirect_uri": redirect,
        "redirect_uri_registered": Value::Null,
        "account": account,
        "family": s.id,
        "scopes": scope,
        "stores": [keyed(s.token_env, &sl), keyed(s.expiry_env, &sl)],
        "prerequisite": {
            "requirement": format!("The redirect URI must be registered on the {} app, or {} rejects the grant.", s.label, s.label),
            "console_url": s.console,
            "add_redirect_uri": redirect,
        },
        "note": format!("open authorize_url in a browser and approve. The callback stores the token as {} in server.env; the token itself is never returned.", keyed(s.token_env, &sl)),
    }))
    .into_response()
}

/// Instagram login takes the Instagram app ID, a different number from the
/// Meta app's Facebook App ID on the same app. The two are easy to swap, and
/// Instagram's consent page then says only "Invalid platform app". A Facebook
/// App ID answers the Graph app lookup with its own app token; an Instagram
/// app ID does not. Any failure to ask (network, 4xx) reads as "not a
/// Facebook app" so a check that cannot run never blocks a grant.
async fn facebook_app_name(ctx: &ConnectorsCtx, file_env: &BTreeMap<String, String>, id: &str, secret: &str) -> Option<String> {
    let base = env_val(file_env, "AMUX_INSTAGRAM_OAUTH_BASE")
        .map(|b| b.trim_end_matches('/').to_string())
        .unwrap_or_else(|| "https://graph.facebook.com/v21.0".to_string());
    let url = format!("{base}/{}?fields=id,name&access_token={}", urlencode(id), urlencode(&format!("{id}|{secret}")));
    match ctx.http.get(&url, None).await {
        Ok((200, body)) if body.get("id").and_then(Value::as_str) == Some(id) => {
            Some(body.get("name").and_then(Value::as_str).unwrap_or("this app").to_string())
        }
        _ => None,
    }
}

fn fail_page(s: &Spec, why: &str) -> Response {
    cb_page(
        StatusCode::BAD_GATEWAY,
        format!("<h2>{} connection failed</h2><pre>{}</pre><p>Go back to amux and run the connect action again.</p>", s.label, html_escape(why)),
    )
}

/// The callback half: exchange the code, store the token under the
/// platform's keys. Reached from [`super::callback`] after the single-use
/// state was taken and matched to this family.
pub(super) async fn complete(
    ctx: &ConnectorsCtx,
    s: &Spec,
    code: String,
    account: String,
    verifier: Option<String>,
) -> Response {
    let file_env = parse_env_file(&ctx.home.join("server.env"));
    let (Some(client_id), Some(secret)) = (
        resolve_cred_in(&ctx.home, &file_env, "Social", s.client_id_env),
        resolve_cred_in(&ctx.home, &file_env, "Social", s.client_secret_env),
    ) else {
        return fail_page(s, &format!("{} / {} are no longer set", s.client_id_env, s.client_secret_env));
    };
    let ep = endpoints(s, &file_env);
    let redirect = redirect_uri(s);
    let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
    let result = match s.id {
        "x" => {
            let mut form = vec![
                pair("grant_type", "authorization_code"),
                pair("code", &code),
                pair("redirect_uri", &redirect),
            ];
            if let Some(v) = verifier.as_deref() {
                form.push(pair("code_verifier", v));
            }
            ctx.http.post_form_basic(&ep.token, &form, &client_id, &secret).await
        }
        "linkedin" => {
            let form = vec![
                pair("grant_type", "authorization_code"),
                pair("code", &code),
                pair("redirect_uri", &redirect),
                pair("client_id", &client_id),
                pair("client_secret", &secret),
            ];
            ctx.http.post_form(&ep.token, &form).await
        }
        _ => {
            let form = vec![
                pair("client_id", &client_id),
                pair("client_secret", &secret),
                pair("grant_type", "authorization_code"),
                pair("redirect_uri", &redirect),
                pair("code", &code),
            ];
            ctx.http.post_form(&ep.token, &form).await
        }
    };
    let (status, mut body) = match result {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(platform = s.id, account = %account, error = %e, verdict = "social_oauth_exchange_failed", "token endpoint unreachable");
            return fail_page(s, &format!("token endpoint unreachable: {e}"));
        }
    };
    let Some(mut access) = access_of(&body).filter(|_| status < 400) else {
        let why = provider_error(&body);
        tracing::warn!(platform = s.id, account = %account, status, error = %why, verdict = "social_oauth_exchange_failed", "code exchange refused");
        return fail_page(s, &format!("HTTP {status}: {why}"));
    };
    if s.id == "instagram" {
        // The code buys a one-hour token; publishing needs the 60-day one.
        let url = format!(
            "{}?grant_type=ig_exchange_token&client_secret={}&access_token={}",
            ep.exchange,
            urlencode(&secret),
            urlencode(&access)
        );
        match ctx.http.get(&url, None).await {
            Ok((st, b)) if st < 400 && access_of(&b).is_some() => {
                access = access_of(&b).unwrap_or_default();
                body = b;
            }
            Ok((st, b)) => {
                let why = provider_error(&b);
                tracing::warn!(platform = s.id, account = %account, status = st, error = %why, verdict = "social_oauth_exchange_failed", "long-lived token exchange refused");
                return fail_page(s, &format!("long-lived token exchange: HTTP {st}: {why}"));
            }
            Err(e) => {
                tracing::warn!(platform = s.id, account = %account, error = %e, verdict = "social_oauth_exchange_failed", "long-lived token exchange unreachable");
                return fail_page(s, &format!("long-lived token exchange unreachable: {e}"));
            }
        }
    }
    let sl = slug(&account);
    let written = match store(&ctx.home, s, &sl, &access, &body) {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!(platform = s.id, account = %account, error = %e, verdict = "social_oauth_exchange_failed", "token obtained but server.env write refused");
            return fail_page(s, &format!("token obtained but could not be stored: {e}"));
        }
    };
    supersede_tests_after_grant(&ctx.home, s.id, &account);
    tracing::info!(platform = s.id, account = %account, keys = %written.join(","), verdict = "social_oauth_connected", "social connector grant stored");
    let who = if account.is_empty() { "the default account".to_string() } else { format!("account {account}") };
    cb_page(
        StatusCode::OK,
        format!(
            "<h2>✓ {} connected for {}</h2><p>Stored in server.env as {}.</p>",
            s.label,
            html_escape(&who),
            html_escape(&written.join(", "))
        ),
    )
}

/// Write the token, the refresh token when the provider returned one, and
/// the expiry. Returns the key NAMES written.
fn store(home: &std::path::Path, s: &Spec, sl: &str, access: &str, body: &Value) -> std::io::Result<Vec<String>> {
    let mut owned: Vec<(String, String)> = vec![(keyed(s.token_env, sl), access.to_string())];
    if let Some(r) = body.get("refresh_token").and_then(Value::as_str).filter(|r| !r.is_empty()) {
        owned.push((keyed(s.refresh_env, sl), r.to_string()));
    }
    if let Some(e) = expires_in(body) {
        owned.push((keyed(s.expiry_env, sl), format!("{}", (now_ts() + e) as i64)));
    }
    let updates: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    super::super::settings::set_server_env_keys(home, &updates)?;
    Ok(owned.into_iter().map(|(k, _)| k).collect())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refresh {
    /// No stored expiry (a pasted token) or no grant spec for the platform.
    NotApplicable,
    NotDue,
    Refreshed,
    Failed(String),
}

fn refresh_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Refresh a platform token when its stored expiry is near. Serialized
/// process-wide: X rotates the refresh token on every use, so two publishes
/// refreshing at once would leave one of them holding a dead refresh token.
pub(crate) async fn refresh_in(home: &std::path::Path, http: &dyn HttpTransport, platform: &str, account: &str) -> Refresh {
    let Some(s) = spec(platform) else {
        return Refresh::NotApplicable;
    };
    let _guard = refresh_lock().lock().await;
    let file_env = parse_env_file(&home.join("server.env"));
    // The same key choice as social::credential: the account's own token
    // when it has one, else the connector's.
    let account_slug = slug(account);
    let sl = if !account_slug.is_empty() && env_val(&file_env, &keyed(s.token_env, &account_slug)).is_some() {
        account_slug
    } else {
        String::new()
    };
    let Some(expiry) = env_val(&file_env, &keyed(s.expiry_env, &sl)).and_then(|v| v.trim().parse::<f64>().ok()) else {
        return Refresh::NotApplicable;
    };
    if expiry - now_ts() > s.refresh_within_s {
        return Refresh::NotDue;
    }
    let fail = |why: String| {
        tracing::warn!(platform = s.id, account, error = %why, verdict = "social_oauth_refresh_failed", "social token refresh failed; reconnect with POST /api/connectors/{}/auth", s.id);
        Refresh::Failed(why)
    };
    let ep = endpoints(s, &file_env);
    let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
    let creds = (
        resolve_cred_in(home, &file_env, "Social", s.client_id_env),
        resolve_cred_in(home, &file_env, "Social", s.client_secret_env),
    );
    let result = match s.id {
        "instagram" => {
            let Some(current) = env_val(&file_env, &keyed(s.token_env, &sl)) else {
                return fail("no stored token to refresh".into());
            };
            let url = format!("{}?grant_type=ig_refresh_token&access_token={}", ep.refresh, urlencode(&current));
            http.get(&url, None).await
        }
        _ => {
            let Some(rt) = env_val(&file_env, &keyed(s.refresh_env, &sl)) else {
                return fail(format!("no {} stored; reconnect to get a new token", keyed(s.refresh_env, &sl)));
            };
            let (Some(cid), Some(secret)) = creds else {
                return fail(format!("{} / {} not set", s.client_id_env, s.client_secret_env));
            };
            if s.id == "x" {
                let form = vec![pair("grant_type", "refresh_token"), pair("refresh_token", &rt)];
                http.post_form_basic(&ep.refresh, &form, &cid, &secret).await
            } else {
                let form = vec![
                    pair("grant_type", "refresh_token"),
                    pair("refresh_token", &rt),
                    pair("client_id", &cid),
                    pair("client_secret", &secret),
                ];
                http.post_form(&ep.refresh, &form).await
            }
        }
    };
    let (status, body) = match result {
        Ok(p) => p,
        Err(e) => return fail(format!("refresh endpoint unreachable: {e}")),
    };
    let Some(access) = access_of(&body).filter(|_| status < 400) else {
        return fail(format!("HTTP {status}: {}", provider_error(&body)));
    };
    match store(home, s, &sl, &access, &body) {
        Ok(written) => {
            tracing::info!(platform = s.id, account, keys = %written.join(","), verdict = "social_oauth_refreshed", "social token refreshed");
            Refresh::Refreshed
        }
        Err(e) => fail(format!("refreshed but could not store: {e}")),
    }
}

/// The live entry point the native publishers call before reading a token.
pub(crate) async fn refresh_social_token(home: &std::path::Path, platform: &str, account: &str) -> Refresh {
    static HTTP: std::sync::OnceLock<ReqwestTransport> = std::sync::OnceLock::new();
    let http = HTTP.get_or_init(ReqwestTransport::new);
    refresh_in(home, http, platform, account).await
}

/// Every stored social token and when it runs out: names and dates, never a
/// value. With `refresh`, each token first goes through [`refresh_in`], so a
/// daily schedule keeps Instagram's 60-day token and X's rotating refresh
/// token alive between publishes. A token whose refresh failed, or that is
/// expired or ends within a week with no way to refresh it, is listed under
/// `warn` and logged as verdict `social_token_expiring`.
pub(crate) async fn sweep_in(home: &std::path::Path, http: &dyn HttpTransport, refresh: bool) -> Value {
    let before = parse_env_file(&home.join("server.env"));
    let mut tokens = Vec::new();
    let mut warn = Vec::new();
    for s in SPECS {
        let slugs: Vec<String> = before
            .keys()
            .filter_map(|k| {
                if k == s.token_env {
                    Some(String::new())
                } else {
                    k.strip_prefix(s.token_env).and_then(|r| r.strip_prefix('_')).filter(|r| !r.is_empty()).map(str::to_string)
                }
            })
            .filter(|sl| env_val(&before, &keyed(s.token_env, sl)).is_some())
            .collect();
        for sl in slugs {
            let account = sl.to_ascii_lowercase();
            let result = if refresh { refresh_in(home, http, s.id, &account).await } else { Refresh::NotDue };
            let after = parse_env_file(&home.join("server.env"));
            let expires_at = env_val(&after, &keyed(s.expiry_env, &sl)).and_then(|v| v.trim().parse::<f64>().ok());
            let refreshable = s.id == "instagram" || env_val(&after, &keyed(s.refresh_env, &sl)).is_some();
            let days_left = expires_at.map(|e| ((e - now_ts()) / 8640.0).round() / 10.0);
            let (outcome, mut problem) = match &result {
                Refresh::Refreshed => ("refreshed", None),
                Refresh::NotDue => (if refresh { "not_due" } else { "not_checked" }, None),
                Refresh::NotApplicable => ("no_expiry_stored", None),
                Refresh::Failed(why) => ("failed", Some(format!("refresh failed: {why}"))),
            };
            if problem.is_none() && !refreshable {
                problem = match days_left {
                    Some(d) if d <= 0.0 => Some("expired".to_string()),
                    Some(d) if d < 7.0 => Some(format!("runs out in {d} days and has no refresh token")),
                    _ => None,
                };
            }
            let who = if account.is_empty() { "(default)".to_string() } else { account.clone() };
            if let Some(p) = &problem {
                tracing::warn!(platform = s.id, account = %who, problem = %p, verdict = "social_token_expiring", "social token needs a reconnect: POST /api/connectors/{}/auth", s.id);
                warn.push(json!({
                    "platform": s.id, "account": who, "problem": p,
                    "reconnect": format!("POST /api/connectors/{}/auth{}", s.id, if account.is_empty() { String::new() } else { format!("?account={account}") }),
                }));
            }
            tokens.push(json!({
                "platform": s.id,
                "account": who,
                "key": keyed(s.token_env, &sl),
                "expires_at": expires_at.and_then(|e| chrono::DateTime::from_timestamp(e as i64, 0)).map(|d| d.to_rfc3339()),
                "days_left": days_left,
                "refreshable": refreshable,
                "result": outcome,
            }));
        }
    }
    // An account that posts with no stored token at all. The loop above sees
    // only tokens that exist, so a platform that was never connected (or was
    // removed) never warned: 12-13, Instagram @mixpeekai had 9 posts in 30
    // days and no token, warn was empty, and video 139 missed its 9:00 slot.
    for (platform, account, n, last) in unconnected_posting_accounts(home, &before) {
        // Some of these still post, through the browser publisher or from
        // outside amux (12-13: linkedin/amux posted 3 times from the queue
        // with no token), so say what is missing, not that posting fails.
        let p = format!("posted {n} times in the last 30 days (last {last}) with no stored API token: its posts depend on a browser sign-in or a tool outside amux, and amux cannot refresh either");
        tracing::warn!(platform = %platform, account = %account, posts = n, verdict = "social_account_not_connected",
            "a social account that posts has no stored token: POST /api/connectors/{platform}/auth");
        warn.push(json!({
            "platform": platform, "account": account, "problem": p,
            "reconnect": format!("POST /api/connectors/{platform}/auth{}", if account.is_empty() { String::new() } else { format!("?account={account}") }),
        }));
    }
    json!({
        "measured": true,
        "n_considered": tokens.len(),
        "refreshed": refresh,
        "tokens": tokens,
        "warn": warn,
        "note": "Browser-granted x, linkedin and instagram tokens in server.env. A pasted token has no stored expiry (result no_expiry_stored). Google tokens (YouTube) are in GET /api/gmail/accounts health.",
    })
}

/// Accounts on a token-backed platform (x, linkedin, instagram) that posted
/// in the last 30 days (`social_posts` in the amux database) with no token in
/// `env`: neither the account's own key nor the platform's default key.
/// `(platform, account, posts, last post date)`.
fn unconnected_posting_accounts(home: &std::path::Path, env: &BTreeMap<String, String>) -> Vec<(String, String, i64, String)> {
    let Ok(c) = rusqlite::Connection::open_with_flags(home.join("amux.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return vec![];
    };
    let since = now_ts() as i64 - 30 * 86400;
    let Ok(mut st) = c.prepare(
        "SELECT platform, account, COUNT(*), date(MAX(posted_at), 'unixepoch') FROM social_posts \
         WHERE posted_at > ?1 GROUP BY platform, account ORDER BY platform, account") else {
        return vec![];
    };
    let rows: Vec<(String, String, i64, String)> = st
        .query_map([since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map(|it| it.flatten().collect())
        .unwrap_or_default();
    rows.into_iter()
        .filter(|(platform, account, _, _)| {
            let Some(s) = SPECS.iter().find(|s| s.id == platform) else { return false };
            env_val(env, s.token_env).is_none()
                && (account.is_empty() || env_val(env, &keyed(s.token_env, &account.to_ascii_uppercase())).is_none())
        })
        .collect()
}

/// [`sweep_in`] against the live providers.
pub(crate) async fn sweep_social_tokens(home: &std::path::Path, refresh: bool) -> Value {
    static HTTP: std::sync::OnceLock<ReqwestTransport> = std::sync::OnceLock::new();
    sweep_in(home, HTTP.get_or_init(ReqwestTransport::new), refresh).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    type Seen = Arc<Mutex<Vec<(String, Option<String>, BTreeMap<String, String>)>>>;

    /// A fake of the three providers' token endpoints. Records the path, the
    /// Authorization header and the form (or query) of every call.
    async fn fake() -> (String, Seen) {
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        async fn rec(
            seen: Seen,
            path: &str,
            headers: &HeaderMap,
            fields: BTreeMap<String, String>,
        ) {
            let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(str::to_string);
            seen.lock().unwrap().push((path.to_string(), auth, fields));
        }
        let s1 = seen.clone();
        let s2 = seen.clone();
        let s3 = seen.clone();
        let s4 = seen.clone();
        let s5 = seen.clone();
        let app = Router::new()
            .route(
                "/2/oauth2/token",
                post(move |headers: HeaderMap, axum::Form(f): axum::Form<BTreeMap<String, String>>| {
                    let seen = s1.clone();
                    async move {
                        let refresh = f.get("grant_type").map(String::as_str) == Some("refresh_token");
                        rec(seen, "/2/oauth2/token", &headers, f).await;
                        if refresh {
                            Json(json!({"token_type":"bearer","access_token":"x-at-2","refresh_token":"x-rt-2","expires_in":7200,"scope":"tweet.write"}))
                        } else {
                            Json(json!({"token_type":"bearer","access_token":"x-at-1","refresh_token":"x-rt-1","expires_in":7200,"scope":"tweet.write"}))
                        }
                    }
                }),
            )
            .route(
                "/oauth/v2/accessToken",
                post(move |headers: HeaderMap, axum::Form(f): axum::Form<BTreeMap<String, String>>| {
                    let seen = s2.clone();
                    async move {
                        rec(seen, "/oauth/v2/accessToken", &headers, f).await;
                        Json(json!({"access_token":"li-at-1","expires_in":5184000,"scope":"openid,profile,w_member_social"}))
                    }
                }),
            )
            .route(
                "/oauth/access_token",
                post(move |headers: HeaderMap, axum::Form(f): axum::Form<BTreeMap<String, String>>| {
                    let seen = s3.clone();
                    async move {
                        rec(seen, "/oauth/access_token", &headers, f).await;
                        Json(json!({"data":[{"access_token":"ig-short","user_id":"1784","permissions":"instagram_business_basic"}]}))
                    }
                }),
            )
            .route(
                "/access_token",
                get(move |headers: HeaderMap, Query(q): Query<BTreeMap<String, String>>| {
                    let seen = s4.clone();
                    async move {
                        rec(seen, "/access_token", &headers, q).await;
                        Json(json!({"access_token":"ig-long","token_type":"bearer","expires_in":5183944}))
                    }
                }),
            )
            .route("/fbapp", get(|| async { Json(json!({"id":"fbapp","name":"Brand Scout"})) }))
            .route(
                "/refresh_access_token",
                get(move |headers: HeaderMap, Query(q): Query<BTreeMap<String, String>>| {
                    let seen = s5.clone();
                    async move {
                        rec(seen, "/refresh_access_token", &headers, q).await;
                        Json(json!({"access_token":"ig-long-2","token_type":"bearer","expires_in":5183944}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), seen)
    }

    fn home(base: &str, extra: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("server.env"),
            format!(
                "X_CLIENT_ID=xcid\nX_CLIENT_SECRET=xsecret\nLINKEDIN_CLIENT_ID=licid\nLINKEDIN_CLIENT_SECRET=lisecret\n\
                 INSTAGRAM_APP_ID=igid\nINSTAGRAM_APP_SECRET=igsecret\n\
                 AMUX_X_OAUTH_BASE={base}\nAMUX_LINKEDIN_OAUTH_BASE={base}\nAMUX_INSTAGRAM_OAUTH_BASE={base}\n{extra}"
            ),
        )
        .unwrap();
        dir
    }

    fn router(home: &std::path::Path) -> (Router, tempfile::TempDir) {
        let ctx = Arc::new(ConnectorsCtx {
            http: Arc::new(ReqwestTransport::new()),
            home: home.to_path_buf(),
        });
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("c.db")).unwrap();
        let state = AppState {
            store: Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let router = Router::new()
            .merge(routes_with(ctx.clone()))
            .merge(callback_routes_with(ctx))
            .with_state(state);
        (router, dir)
    }

    async fn send(app: &Router, method: &str, path: &str) -> (StatusCode, String) {
        let req = Request::builder().method(method).uri(path).body(Body::empty()).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn query(url: &str) -> BTreeMap<String, String> {
        let parsed = reqwest::Url::parse(url).unwrap();
        parsed.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect()
    }

    fn env_of(home: &std::path::Path) -> BTreeMap<String, String> {
        parse_env_file(&home.join("server.env"))
    }

    async fn start(app: &Router, path: &str) -> (String, BTreeMap<String, String>) {
        let (st, body) = send(app, "POST", path).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        let url = v["authorize_url"].as_str().unwrap().to_string();
        (url.clone(), query(&url))
    }

    #[tokio::test]
    async fn x_grant_uses_s256_pkce_basic_auth_and_stores_account_keys() {
        let (base, seen) = fake().await;
        let h = home(&base, "");
        let (app, _db) = router(h.path());
        let (url, q) = start(&app, "/api/connectors/x/auth?account=amux").await;
        assert!(url.starts_with(&format!("{base}/i/oauth2/authorize?")), "{url}");
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["client_id"], "xcid");
        assert_eq!(q["redirect_uri"], format!("{}/api/connectors/x/callback", origin()));
        assert_eq!(q["scope"], "tweet.read tweet.write users.read media.write offline.access");
        assert_eq!(q["code_challenge_method"], "S256");
        let pending: Value = serde_json::from_str(&crate::integrations::secure_store::read_string(pending_path(h.path())).unwrap()).unwrap();
        let entry = &pending[q["state"].as_str()];
        assert_eq!(entry["family"], "x");
        assert_eq!(entry["account"], "amux");
        let verifier = entry["verifier"].as_str().unwrap();
        assert_eq!(q["code_challenge"], base64url_nopad(&Sha256::digest(verifier.as_bytes())));

        let (st, page) = send(&app, "GET", &format!("/api/connectors/x/callback?code=c0de&state={}", q["state"])).await;
        assert_eq!(st, StatusCode::OK, "{page}");
        assert!(!page.contains("x-at-1") && !page.contains("x-rt-1"), "the token never reaches the page: {page}");
        assert!(page.contains("X_ACCESS_TOKEN_AMUX"), "{page}");

        let calls = seen.lock().unwrap().clone();
        let (path, auth, form) = &calls[0];
        assert_eq!(path, "/2/oauth2/token");
        use base64::Engine as _;
        let want = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("xcid:xsecret"));
        assert_eq!(auth.as_deref(), Some(want.as_str()));
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["code"], "c0de");
        assert_eq!(form["redirect_uri"], format!("{}/api/connectors/x/callback", origin()));
        assert_eq!(form["code_verifier"], verifier);
        assert!(!form.contains_key("client_secret"), "the secret travels in Basic auth only");

        let env = env_of(h.path());
        assert_eq!(env["X_ACCESS_TOKEN_AMUX"], "x-at-1");
        assert_eq!(env["X_REFRESH_TOKEN_AMUX"], "x-rt-1");
        let exp: f64 = env["X_TOKEN_EXPIRES_AT_AMUX"].parse().unwrap();
        assert!((exp - now_ts() - 7200.0).abs() < 60.0);
        assert!(!env.contains_key("X_ACCESS_TOKEN"), "a named account does not overwrite the default token");

        // Single use: replaying the state is refused.
        let (st, _) = send(&app, "GET", &format!("/api/connectors/x/callback?code=c0de&state={}", q["state"])).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn x_refresh_rotates_the_stored_refresh_token_when_expiry_is_near() {
        let (base, seen) = fake().await;
        let soon = now_ts() as i64 + 60;
        let h = home(&base, &format!("X_ACCESS_TOKEN=x-old\nX_REFRESH_TOKEN=x-rt-1\nX_TOKEN_EXPIRES_AT={soon}\n"));
        let http = ReqwestTransport::new();
        assert_eq!(refresh_in(h.path(), &http, "x", "").await, Refresh::Refreshed);
        let env = env_of(h.path());
        assert_eq!(env["X_ACCESS_TOKEN"], "x-at-2");
        assert_eq!(env["X_REFRESH_TOKEN"], "x-rt-2", "X rotates the refresh token; the new one is stored");
        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].2["grant_type"], "refresh_token");
        assert_eq!(calls[0].2["refresh_token"], "x-rt-1");
        assert!(calls[0].1.as_deref().is_some_and(|a| a.starts_with("Basic ")));
        // Fresh now: a second call does not refresh again.
        assert_eq!(refresh_in(h.path(), &http, "x", "").await, Refresh::NotDue);
        assert_eq!(seen.lock().unwrap().len(), 1);
        // A pasted token with no expiry is left alone.
        let pasted = home(&base, "X_ACCESS_TOKEN=pasted\n");
        assert_eq!(refresh_in(pasted.path(), &http, "x", "").await, Refresh::NotApplicable);
    }

    #[tokio::test]
    async fn linkedin_grant_posts_the_secret_in_the_form_and_stores_the_token() {
        let (base, seen) = fake().await;
        let h = home(&base, "");
        let (app, _db) = router(h.path());
        let (url, q) = start(&app, "/api/connectors/linkedin/auth").await;
        assert!(url.starts_with(&format!("{base}/oauth/v2/authorization?")), "{url}");
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["client_id"], "licid");
        assert_eq!(q["scope"], "openid profile w_member_social");
        assert_eq!(q["redirect_uri"], format!("{}/api/connectors/linkedin/callback", origin()));
        assert!(!q.contains_key("code_challenge"));

        let (st, page) = send(&app, "GET", &format!("/api/connectors/linkedin/callback?code=lc&state={}", q["state"])).await;
        assert_eq!(st, StatusCode::OK, "{page}");
        assert!(!page.contains("li-at-1"));
        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls[0].0, "/oauth/v2/accessToken");
        assert_eq!(calls[0].2["client_secret"], "lisecret");
        assert_eq!(calls[0].2["code"], "lc");
        assert_eq!(calls[0].2["grant_type"], "authorization_code");
        let env = env_of(h.path());
        assert_eq!(env["LINKEDIN_ACCESS_TOKEN"], "li-at-1");
        assert!(env.contains_key("LINKEDIN_TOKEN_EXPIRES_AT"));
        assert!(!env.contains_key("LINKEDIN_REFRESH_TOKEN"), "no refresh token was returned, none is stored");

        let org = home(&base, "AMUX_LINKEDIN_ORG_SCOPES=1\n");
        let (app2, _db2) = router(org.path());
        let (_, q2) = start(&app2, "/api/connectors/linkedin/auth").await;
        assert_eq!(q2["scope"], "openid profile w_member_social w_organization_social r_organization_social");
    }

    #[tokio::test]
    async fn instagram_refuses_a_facebook_app_id_and_names_the_right_one() {
        let (base, _seen) = fake().await;
        let h = home(&base, "INSTAGRAM_APP_ID=fbapp\n");
        let (app, _db) = router(h.path());
        let (st, body) = send(&app, "POST", "/api/connectors/instagram/auth?account=mixpeek").await;
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["code"], "instagram_app_id_is_facebook_app");
        assert!(v["error"].as_str().unwrap().contains("Brand Scout"), "{body}");
        assert!(v.get("authorize_url").is_none());
    }

    #[tokio::test]
    async fn instagram_grant_exchanges_for_a_long_lived_token_and_refreshes_it() {
        let (base, seen) = fake().await;
        let h = home(&base, "");
        let (app, _db) = router(h.path());
        let (url, q) = start(&app, "/api/connectors/instagram/auth?account=amux").await;
        assert!(url.starts_with(&format!("{base}/oauth/authorize?")), "{url}");
        assert_eq!(q["client_id"], "igid");
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["scope"], "instagram_business_basic,instagram_business_content_publish,instagram_business_manage_insights");

        let (st, page) = send(&app, "GET", &format!("/api/connectors/instagram/callback?code=ic&state={}", q["state"])).await;
        assert_eq!(st, StatusCode::OK, "{page}");
        assert!(!page.contains("ig-long") && !page.contains("ig-short"));
        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls[0].0, "/oauth/access_token");
        assert_eq!(calls[0].2["client_secret"], "igsecret");
        assert_eq!(calls[0].2["grant_type"], "authorization_code");
        assert_eq!(calls[0].2["code"], "ic");
        assert_eq!(calls[1].0, "/access_token");
        assert_eq!(calls[1].2["grant_type"], "ig_exchange_token");
        assert_eq!(calls[1].2["access_token"], "ig-short");
        let env = env_of(h.path());
        assert_eq!(env["INSTAGRAM_ACCESS_TOKEN_AMUX"], "ig-long");
        let exp: f64 = env["INSTAGRAM_TOKEN_EXPIRES_AT_AMUX"].parse().unwrap();
        assert!(exp > now_ts() + 59.0 * 86400.0);

        // Under 7 days left: refreshed through ig_refresh_token.
        let soon = now_ts() as i64 + 86400;
        let near = home(&base, &format!("INSTAGRAM_ACCESS_TOKEN_AMUX=ig-long\nINSTAGRAM_TOKEN_EXPIRES_AT_AMUX={soon}\n"));
        assert_eq!(refresh_in(near.path(), &ReqwestTransport::new(), "instagram", "amux").await, Refresh::Refreshed);
        assert_eq!(env_of(near.path())["INSTAGRAM_ACCESS_TOKEN_AMUX"], "ig-long-2");
        let last = seen.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last.0, "/refresh_access_token");
        assert_eq!(last.2["grant_type"], "ig_refresh_token");
    }

    #[tokio::test]
    async fn the_sweep_refreshes_due_tokens_and_warns_on_one_it_cannot_keep() {
        let (base, _seen) = fake().await;
        let soon = now_ts() as i64 + 60;
        let li_soon = now_ts() as i64 + 3 * 86400;
        let h = home(
            &base,
            &format!(
                "X_ACCESS_TOKEN=x-old\nX_REFRESH_TOKEN=x-rt-1\nX_TOKEN_EXPIRES_AT={soon}\nLINKEDIN_ACCESS_TOKEN_AMUX=li\nLINKEDIN_TOKEN_EXPIRES_AT_AMUX={li_soon}\nINSTAGRAM_ACCESS_TOKEN=pasted\n"
            ),
        );
        let http = ReqwestTransport::new();
        let listed = sweep_in(h.path(), &http, false).await;
        assert_eq!(listed["n_considered"], 3, "{listed}");
        assert_eq!(env_of(h.path())["X_ACCESS_TOKEN"], "x-old", "a listing refreshes nothing");

        let v = sweep_in(h.path(), &http, true).await;
        let by = |p: &str| v["tokens"].as_array().unwrap().iter().find(|t| t["platform"] == p).cloned().unwrap();
        assert_eq!(by("x")["result"], "refreshed");
        assert_eq!(env_of(h.path())["X_ACCESS_TOKEN"], "x-at-2");
        assert_eq!(by("linkedin")["account"], "amux");
        assert_eq!(by("instagram")["result"], "no_expiry_stored");
        let warn = v["warn"].as_array().unwrap();
        assert_eq!(warn.len(), 1, "{v}");
        assert_eq!(warn[0]["platform"], "linkedin");
        assert_eq!(warn[0]["reconnect"], "POST /api/connectors/linkedin/auth?account=amux");
        assert!(!v.to_string().contains("x-at-2"), "no token value is returned");
    }

    /// 12-13: Instagram @mixpeekai posted 9 times in 30 days with no stored
    /// token, and warn was empty because the sweep only reads stored tokens.
    #[tokio::test]
    async fn an_account_that_posts_with_no_token_is_warned() {
        let (base, _seen) = fake().await;
        let h = home(&base, "X_ACCESS_TOKEN_ETHAN=x\n");
        let c = rusqlite::Connection::open(h.path().join("amux.db")).unwrap();
        c.execute_batch("CREATE TABLE social_posts (id INTEGER PRIMARY KEY, platform TEXT NOT NULL, account TEXT NOT NULL DEFAULT '', post_id TEXT NOT NULL, posted_at INTEGER NOT NULL);").unwrap();
        let now = now_ts() as i64;
        for (i, (p, a, at)) in [("instagram", "mixpeek", now - 86400), ("instagram", "mixpeek", now - 2 * 86400),
            ("x", "ethan", now - 3600), ("youtube", "hello@amux.io", now - 3600), ("linkedin", "amux", now - 40 * 86400)].iter().enumerate() {
            c.execute("INSERT INTO social_posts (platform, account, post_id, posted_at) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![p, a, format!("p{i}"), at]).unwrap();
        }
        drop(c);
        let v = sweep_in(h.path(), &ReqwestTransport::new(), false).await;
        let warn = v["warn"].as_array().unwrap();
        assert_eq!(warn.len(), 1, "{v}");
        assert_eq!((warn[0]["platform"].as_str(), warn[0]["account"].as_str()), (Some("instagram"), Some("mixpeek")));
        assert!(warn[0]["problem"].as_str().unwrap().starts_with("posted 2 times"), "{v}");
        assert_eq!(warn[0]["reconnect"], "POST /api/connectors/instagram/auth?account=mixpeek");
    }

    #[tokio::test]
    async fn an_unknown_or_cross_family_state_is_refused_without_an_exchange() {
        let (base, seen) = fake().await;
        let h = home(&base, "");
        let (app, _db) = router(h.path());
        let (st, _) = send(&app, "GET", "/api/connectors/x/callback?code=c&state=forged").await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        // A linkedin state landing on the x callback is a mismatch.
        let (_, q) = start(&app, "/api/connectors/linkedin/auth").await;
        let (st, page) = send(&app, "GET", &format!("/api/connectors/x/callback?code=c&state={}", q["state"])).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{page}");
        assert!(seen.lock().unwrap().is_empty(), "no token endpoint was called");
        assert!(!env_of(h.path()).contains_key("X_ACCESS_TOKEN"));
    }

    #[tokio::test]
    async fn without_client_credentials_the_grant_says_which_keys_to_set() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("server.env"), "").unwrap();
        let (app, _db) = router(dir.path());
        let (st, body) = send(&app, "POST", "/api/connectors/linkedin/auth").await;
        // The process env may legitimately carry these keys on a dev box.
        if std::env::var("LINKEDIN_CLIENT_ID").is_err() || std::env::var("LINKEDIN_CLIENT_SECRET").is_err() {
            assert_eq!(st, StatusCode::CONFLICT, "{body}");
            assert!(body.contains("LINKEDIN_CLIENT_ID") && body.contains("LINKEDIN_CLIENT_SECRET"));
        }
    }
}
