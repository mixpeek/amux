//! Opt-in owner bootstrap from a Cloudflare Access sign-in.
//!
//! A host published through a Cloudflare Tunnel with an Access application in
//! front sees every request arrive from cloudflared on 127.0.0.1, so locality
//! proves nothing and the shell withholds the owner bearer
//! (`relayed_without_front_door`). Before this, the owner had to paste
//! `?_token=` into every browser, and an installed phone app (a PWA, which has
//! no address bar) had no practical way to do that at all.
//!
//! Access already signed the owner in: it forwards a JWT in
//! `Cf-Access-Jwt-Assertion`, signed with the team's published keys. This
//! module verifies that JWT (RS256 against `https://<team>/cdn-cgi/access/certs`,
//! issuer = the team, audience = this application's AUD tag, unexpired, with a
//! person's email listed in `AMUX_CF_ACCESS_EMAILS`; an empty list refuses) and lets the shell exchange it for
//! the existing HttpOnly owner session, exactly as `?_token=` and the
//! Tailscale identity (`tailnet_auth.rs`) do.
//!
//! The header alone is never a credential: anything that can reach the port
//! directly can send one. Only a signature from the configured team's keys,
//! for the configured application, counts. Off unless
//! `AMUX_CF_ACCESS_TEAM_DOMAIN` and `AMUX_CF_ACCESS_AUD` are both set.
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(crate) const ASSERTION_HEADER: &str = "cf-access-jwt-assertion";
const TEAM_ENV: &str = "AMUX_CF_ACCESS_TEAM_DOMAIN";
const AUD_ENV: &str = "AMUX_CF_ACCESS_AUD";
const EMAILS_ENV: &str = "AMUX_CF_ACCESS_EMAILS";
/// Cloudflare rotates the signing keys every six weeks and publishes the next
/// one ahead of time, so an hour-old copy is current; an unknown `kid` refetches.
const CERTS_TTL: Duration = Duration::from_secs(3600);
/// A token naming a key we do not have refetches at most this often, so a
/// stream of forged tokens cannot turn into a stream of fetches.
const REFETCH_FLOOR: Duration = Duration::from_secs(60);

/// Counters for `GET /api/contract/counters`-style reading and tests.
pub(crate) static VERIFIED: AtomicU64 = AtomicU64::new(0);
pub(crate) static REJECTED: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Config {
    /// `https://<team>.cloudflareaccess.com`, no trailing slash.
    pub issuer: String,
    pub audiences: Vec<String>,
    /// Lowercased. Empty refuses everyone: an Access policy can admit people
    /// who are not the owner, so being admitted is not enough on its own.
    pub emails: Vec<String>,
}

fn list(v: &str) -> Vec<String> {
    v.split([',', ' ', '\n'])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(crate) fn config_from(team: Option<&str>, aud: Option<&str>, emails: Option<&str>) -> Option<Config> {
    let team = team?.trim().trim_end_matches('/');
    let host = team.strip_prefix("https://").unwrap_or(team);
    if host.is_empty() || host.contains('/') {
        return None;
    }
    let audiences = list(aud?);
    if audiences.is_empty() {
        return None;
    }
    Some(Config {
        issuer: format!("https://{host}"),
        audiences,
        emails: list(emails.unwrap_or("")).into_iter().map(|e| e.to_lowercase()).collect(),
    })
}

#[cfg(test)]
static TEST_CONFIG: Mutex<Option<Config>> = Mutex::new(None);

/// Trust `cfg` with `keys` already fetched, for router-level tests.
#[cfg(test)]
pub(crate) fn install_for_test(cfg: Config, keys: JwkSet) {
    *CERTS.lock().unwrap() = Some(Certs { issuer: cfg.issuer.clone(), fetched: Instant::now(), keys });
    *TEST_CONFIG.lock().unwrap() = Some(cfg);
}

fn config() -> Option<Config> {
    #[cfg(test)]
    if let Some(c) = TEST_CONFIG.lock().unwrap().clone() {
        return Some(c);
    }
    config_from(
        std::env::var(TEAM_ENV).ok().as_deref(),
        std::env::var(AUD_ENV).ok().as_deref(),
        std::env::var(EMAILS_ENV).ok().as_deref(),
    )
}

#[derive(serde::Deserialize)]
struct Claims {
    #[serde(default)]
    email: String,
}

/// Verify `token` against `keys` for `cfg`. `Ok(email)` only for a valid
/// signature from a listed key, the configured issuer and audience, an
/// unexpired token, and a person (service tokens carry no email) the owner
/// listed. `Err` is a stable reason and, once the signature held, the verified
/// email, so the log can say who was refused.
pub(crate) fn verify_with(token: &str, keys: &JwkSet, cfg: &Config) -> Result<String, (&'static str, Option<String>)> {
    let fail = |r: &'static str| (r, None);
    let header = jsonwebtoken::decode_header(token).map_err(|_| fail("malformed"))?;
    if header.alg != Algorithm::RS256 {
        return Err(fail("wrong_algorithm"));
    }
    let kid = header.kid.ok_or(fail("no_kid"))?;
    let jwk = keys.find(&kid).ok_or(fail("unknown_key"))?;
    let key = DecodingKey::from_jwk(jwk).map_err(|_| fail("unusable_key"))?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_issuer(&[&cfg.issuer]);
    validation.set_audience(&cfg.audiences);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    // A token is not good before its nbf either (security audit, 2026-12-16;
    // jsonwebtoken leaves it off by default).
    validation.validate_nbf = true;
    let data = jsonwebtoken::decode::<Claims>(token, &key, &validation).map_err(|e| {
        use jsonwebtoken::errors::ErrorKind as K;
        fail(match e.kind() {
            K::ExpiredSignature => "expired",
            K::ImmatureSignature => "not_yet_valid",
            K::InvalidIssuer => "wrong_issuer",
            K::InvalidAudience => "wrong_audience",
            K::InvalidSignature => "bad_signature",
            _ => "invalid",
        })
    })?;
    let email = data.claims.email.trim().to_lowercase();
    if email.is_empty() {
        return Err(fail("no_person"));
    }
    // FAIL CLOSED: no list means nobody, not everybody.
    if cfg.emails.is_empty() {
        return Err(("no_owner_emails", Some(email)));
    }
    if !cfg.emails.contains(&email) {
        return Err(("email_not_allowed", Some(email)));
    }
    Ok(email)
}

struct Certs {
    issuer: String,
    fetched: Instant,
    keys: JwkSet,
}

static CERTS: Mutex<Option<Certs>> = Mutex::new(None);
/// When a fetch of the keys last failed. With no cached keys, every request
/// carrying the header started a fresh 8-second fetch; a failure now holds
/// further fetches for `REFETCH_FLOOR` too (security audit, 2026-12-16).
static LAST_FETCH_FAILED: Mutex<Option<Instant>> = Mutex::new(None);

fn fetch_held() -> bool {
    LAST_FETCH_FAILED.lock().ok().and_then(|g| *g).is_some_and(|t| t.elapsed() < REFETCH_FLOOR)
}

/// Every issuer a fetch was attempted for, so a test can count attempts
/// (a refused connection fails too fast for timing to tell).
#[cfg(test)]
static FETCH_ATTEMPTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

async fn fetch_certs(issuer: &str) -> Option<JwkSet> {
    #[cfg(test)]
    if let Ok(mut a) = FETCH_ATTEMPTS.lock() {
        a.push(issuer.to_string());
    }
    let url = format!("{issuer}/cdn-cgi/access/certs");
    let client = reqwest::Client::builder().timeout(Duration::from_secs(8)).build().ok()?;
    match client.get(&url).send().await {
        Ok(r) if r.status().is_success() => match r.json::<JwkSet>().await {
            Ok(set) => Some(set),
            Err(e) => {
                tracing::warn!(target: "amux::auth", verdict = "cf_access_certs_unreadable", url, error = %e,
                    "Cloudflare Access signing keys did not parse; Access sign-in cannot mint an owner session");
                None
            }
        },
        Ok(r) => {
            tracing::warn!(target: "amux::auth", verdict = "cf_access_certs_unreadable", url, status = r.status().as_u16(),
                "Cloudflare Access signing keys were not served; check AMUX_CF_ACCESS_TEAM_DOMAIN");
            None
        }
        Err(e) => {
            tracing::warn!(target: "amux::auth", verdict = "cf_access_certs_unreadable", url, error = %e,
                "Cloudflare Access signing keys could not be fetched");
            None
        }
    }
}

/// The keys for `issuer`: the cached copy when fresh and it holds `kid`,
/// otherwise one fetch (bounded by `REFETCH_FLOOR`).
async fn keys_for(issuer: &str, kid: Option<&str>) -> Option<JwkSet> {
    let cached = {
        let guard = CERTS.lock().ok()?;
        guard.as_ref().filter(|c| c.issuer == issuer).map(|c| {
            let has_kid = kid.is_none_or(|k| c.keys.find(k).is_some());
            (c.keys.clone(), c.fetched.elapsed(), has_kid)
        })
    };
    if let Some((keys, age, has_kid)) = &cached {
        if *age < CERTS_TTL && *has_kid {
            return Some(keys.clone());
        }
        if *age < REFETCH_FLOOR {
            return Some(keys.clone());
        }
    }
    if fetch_held() {
        tracing::debug!(target: "amux::auth", verdict = "cf_access_certs_fetch_held", "a recent fetch of the Access keys failed; not fetching again yet");
        return cached.map(|(keys, _, _)| keys);
    }
    match fetch_certs(issuer).await {
        Some(keys) => {
            if let Ok(mut g) = LAST_FETCH_FAILED.lock() {
                *g = None;
            }
            if let Ok(mut guard) = CERTS.lock() {
                *guard = Some(Certs { issuer: issuer.to_string(), fetched: Instant::now(), keys: keys.clone() });
            }
            Some(keys)
        }
        None => {
            if let Ok(mut g) = LAST_FETCH_FAILED.lock() {
                *g = Some(Instant::now());
            }
            cached.map(|(keys, _, _)| keys)
        }
    }
}

/// The issuer and audience a token CLAIMS, read without verifying it. Only for
/// the setup hint below: they are public values (Access shows the AUD in every
/// login redirect), never a credential.
fn unverified_iss_aud(token: &str) -> (String, String) {
    use base64::Engine as _;
    let payload = token
        .split('.')
        .nth(1)
        .and_then(|p| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(p).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .unwrap_or_default();
    let aud = match &payload["aud"] {
        serde_json::Value::Array(a) => a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(","),
        v => v.as_str().unwrap_or("").to_string(),
    };
    (payload["iss"].as_str().unwrap_or("").to_string(), aud)
}

/// How long Access's sign-in lasts, in hours: the token's `exp - iat`. Access
/// issues the token at sign-in and ends it with the application's Session
/// Duration, so this reads that setting without an API key. Only called on a
/// token whose signature already held.
fn session_hours(token: &str) -> Option<f64> {
    use base64::Engine as _;
    let payload = token
        .split('.')
        .nth(1)
        .and_then(|p| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(p).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())?;
    let (iat, exp) = (payload["iat"].as_i64()?, payload["exp"].as_i64()?);
    (exp > iat).then(|| (exp - iat) as f64 / 3600.0)
}

/// Seconds until the Access token on this request expires, from its `exp`.
/// Read only after `verified` accepted the same header. The owner cookie a
/// Cloudflare sign-in mints lasts no longer than Access's own session, so
/// signing out of Access or revoking the user also ends amux in that browser
/// once the token runs out (security review of #559, finding 3).
pub(crate) fn expires_in(headers: &axum::http::HeaderMap) -> Option<i64> {
    use base64::Engine as _;
    let token = headers.get(ASSERTION_HEADER)?.to_str().ok()?.trim();
    let payload = token
        .split('.')
        .nth(1)
        .and_then(|p| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(p).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())?;
    let left = payload["exp"].as_i64()? - chrono::Utc::now().timestamp();
    (left > 0).then_some(left)
}

/// What to do about a refusal, by reason. Only the two reasons about the
/// email list point at AMUX_CF_ACCESS_EMAILS; the message used to say so for
/// every reason, including a forged header's.
fn rejection_fix(reason: &str) -> &'static str {
    match reason {
        "no_owner_emails" => "AMUX_CF_ACCESS_EMAILS is empty: add the owner's address (the email field) to ~/.amux/server.env",
        "email_not_allowed" => "this address is not in AMUX_CF_ACCESS_EMAILS: add it if it is the owner",
        "wrong_audience" => "AMUX_CF_ACCESS_AUD does not match this Access application: copy the kid= value from its login redirect",
        "wrong_issuer" => "AMUX_CF_ACCESS_TEAM_DOMAIN is not the team that signed this token",
        "not_yet_valid" => "the Access token is not valid yet: check this machine's clock",
        "expired" => "the Access token expired: signing in again fixes it; if it repeats, check this machine's clock",
        "no_person" => "a service token reached the dashboard: only people become the owner",
        _ => "not a token Cloudflare signed for this team (a forged header sent to the port directly, for example): nothing to change unless it is you",
    }
}

static UNCONFIGURED_HINTED: AtomicBool = AtomicBool::new(false);

/// The owner's email if this request carries a Cloudflare Access assertion
/// that verifies for the configured team and application.
pub(crate) async fn verified(headers: &axum::http::HeaderMap) -> Option<String> {
    let token = headers.get(ASSERTION_HEADER)?.to_str().ok()?.trim();
    if token.is_empty() {
        return None;
    }
    let Some(cfg) = config() else {
        // Access is in front and signing requests, but nobody told amux which
        // team to trust. Say so once, with the values to set, instead of
        // leaving the owner to wonder why every phone must paste a token.
        if !UNCONFIGURED_HINTED.swap(true, Ordering::Relaxed) {
            let (iss, aud) = unverified_iss_aud(token);
            tracing::warn!(
                target: "amux::auth", verdict = "cf_access_unconfigured", claimed_issuer = %iss, claimed_aud = %aud,
                "a Cloudflare Access sign-in reached the dashboard but is not trusted: set {TEAM_ENV} and {AUD_ENV} in ~/.amux/server.env to let it sign the owner in"
            );
        }
        return None;
    };
    let kid = jsonwebtoken::decode_header(token).ok().and_then(|h| h.kid);
    let Some(keys) = keys_for(&cfg.issuer, kid.as_deref()).await else {
        REJECTED.fetch_add(1, Ordering::Relaxed);
        return None;
    };
    match verify_with(token, &keys, &cfg) {
        Ok(email) => {
            VERIFIED.fetch_add(1, Ordering::Relaxed);
            // Access's own session length, beside who signed in: the one place
            // amux can see the application's Session Duration setting.
            tracing::info!(
                target: "amux::auth", verdict = "cf_access_verified", who = %email,
                access_session_h = session_hours(token).map(|h| format!("{h:.1}")).unwrap_or_else(|| "unmeasured".into()),
                "a Cloudflare Access sign-in verified; access_session_h is how long Access keeps it before asking again"
            );
            Some(email)
        }
        Err((reason, email)) => {
            REJECTED.fetch_add(1, Ordering::Relaxed);
            // A verified person who is not listed is named, so the owner can
            // see which address Access signs them in as and add it to
            // AMUX_CF_ACCESS_EMAILS. An unverified token names nobody.
            tracing::warn!(
                target: "amux::auth", verdict = "cf_access_rejected", reason,
                email = email.as_deref().unwrap_or(""), fix = rejection_fix(reason),
                "a Cloudflare Access sign-in was not trusted as the owner; the shell stays signed out"
            );
            None
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jsonwebtoken::{encode, EncodingKey, Header};

    /// A signing key made for this test run, as Access would hold one: the
    /// private half as PEM (generated, never committed) and the modulus the
    /// certs endpoint would publish.
    fn test_key() -> &'static (String, String) {
        static KEY: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
        KEY.get_or_init(|| {
            use aws_lc_rs::encoding::AsDer;
            use aws_lc_rs::signature::KeyPair as _;
            use base64::Engine as _;
            let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
            let der = pair.as_der().unwrap();
            let body = base64::engine::general_purpose::STANDARD.encode(der.as_ref());
            let label = format!("{} KEY", "PRIVATE");
            let pem = format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----\n");
            let n = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(pair.public_key().modulus().big_endian_without_leading_zero());
            (pem, n)
        })
    }

    pub(crate) fn keys(kid: &str) -> JwkSet {
        serde_json::from_value(serde_json::json!({"keys": [{
            "kty": "RSA", "alg": "RS256", "use": "sig", "kid": kid, "e": "AQAB", "n": test_key().1,
        }]}))
        .unwrap()
    }

    pub(crate) fn cfg(emails: &str) -> Config {
        config_from(Some("team.cloudflareaccess.com"), Some("aud-tag"), Some(emails)).unwrap()
    }

    pub(crate) fn token(kid: &str, claims: serde_json::Value) -> String {
        let mut h = Header::new(Algorithm::RS256);
        h.kid = Some(kid.into());
        encode(&h, &claims, &EncodingKey::from_rsa_pem(test_key().0.as_bytes()).unwrap()).unwrap()
    }

    pub(crate) fn claims(iss: &str, aud: &str, email: &str, exp_in: i64) -> serde_json::Value {
        serde_json::json!({
            "iss": iss, "aud": [aud], "email": email,
            "exp": chrono::Utc::now().timestamp() + exp_in, "iat": chrono::Utc::now().timestamp(),
        })
    }

    pub(crate) const ISS: &str = "https://team.cloudflareaccess.com";

    #[test]
    fn a_token_is_not_good_before_its_nbf() {
        let mut c = claims(ISS, "aud-tag", "owner@example.com", 600);
        c["nbf"] = serde_json::json!(chrono::Utc::now().timestamp() + 3600);
        assert_eq!(verify_with(&token("k1", c), &keys("k1"), &cfg("owner@example.com")).unwrap_err().0, "not_yet_valid");
        let mut ok = claims(ISS, "aud-tag", "owner@example.com", 600);
        ok["nbf"] = serde_json::json!(chrono::Utc::now().timestamp() - 10);
        assert!(verify_with(&token("k1", ok), &keys("k1"), &cfg("owner@example.com")).is_ok());
    }

    #[tokio::test]
    async fn a_failed_key_fetch_holds_the_next_one() {
        // Nothing listens on this issuer, so the first fetch fails; the second
        // returns at once instead of starting another 8-second fetch.
        let issuer = "https://127.0.0.1:9";
        *LAST_FETCH_FAILED.lock().unwrap() = None;
        assert!(keys_for(issuer, Some("k")).await.is_none());
        assert!(fetch_held(), "the failure is remembered");
        let attempts = || FETCH_ATTEMPTS.lock().unwrap().iter().filter(|i| *i == issuer).count();
        assert_eq!(attempts(), 1);
        assert!(keys_for(issuer, Some("k")).await.is_none());
        assert_eq!(attempts(), 1, "no second fetch while the failure is fresh");
        *LAST_FETCH_FAILED.lock().unwrap() = None;
    }

    #[test]
    fn config_needs_team_and_audience_and_normalizes_the_team() {
        assert_eq!(config_from(None, Some("a"), None), None);
        assert_eq!(config_from(Some("t.cloudflareaccess.com"), None, None), None);
        assert_eq!(config_from(Some("t.cloudflareaccess.com"), Some(" "), None), None);
        let c = config_from(Some("https://t.cloudflareaccess.com/"), Some("a, b"), Some("Me@X.com")).unwrap();
        assert_eq!(c.issuer, "https://t.cloudflareaccess.com");
        assert_eq!(c.audiences, vec!["a", "b"]);
        assert_eq!(c.emails, vec!["me@x.com"]);
    }

    #[test]
    fn a_signed_assertion_for_this_app_names_the_owner() {
        let t = token("k1", claims(ISS, "aud-tag", "Owner@Example.com", 600));
        assert_eq!(verify_with(&t, &keys("k1"), &cfg("owner@example.com")), Ok("owner@example.com".into()));
        assert_eq!(verify_with(&t, &keys("k1"), &cfg("a@x.com, OWNER@example.com")), Ok("owner@example.com".into()));
    }

    /// Being admitted by the Access policy is not being the owner: with no
    /// allowlist a perfectly valid sign-in is refused, and names who it was.
    #[test]
    fn no_allowlist_refuses_even_a_valid_sign_in() {
        let t = token("k1", claims(ISS, "aud-tag", "owner@example.com", 600));
        assert_eq!(
            verify_with(&t, &keys("k1"), &cfg("")),
            Err(("no_owner_emails", Some("owner@example.com".into())))
        );
    }

    #[test]
    fn every_other_assertion_is_refused_with_its_reason() {
        let k = keys("k1");
        let c = cfg("owner@example.com");
        let cases = [
            (token("k1", claims("https://other.cloudflareaccess.com", "aud-tag", "owner@example.com", 600)), "wrong_issuer"),
            (token("k1", claims(ISS, "another-app", "owner@example.com", 600)), "wrong_audience"),
            (token("k1", claims(ISS, "aud-tag", "owner@example.com", -3600)), "expired"),
            (token("k1", claims(ISS, "aud-tag", "someone@example.com", 600)), "email_not_allowed"),
            (token("k1", claims(ISS, "aud-tag", "", 600)), "no_person"),
            (token("k2", claims(ISS, "aud-tag", "owner@example.com", 600)), "unknown_key"),
            ("not.a.jwt".to_string(), "malformed"),
        ];
        for (t, want) in cases {
            assert_eq!(verify_with(&t, &k, &c).map_err(|e| e.0), Err(want), "{want}");
        }
        // Only a verified person is named in the refusal.
        let stranger = token("k1", claims(ISS, "aud-tag", "someone@example.com", 600));
        assert_eq!(verify_with(&stranger, &k, &c).unwrap_err().1.as_deref(), Some("someone@example.com"));
        let unsigned = token("k2", claims(ISS, "aud-tag", "someone@example.com", 600));
        assert_eq!(verify_with(&unsigned, &k, &c).unwrap_err().1, None);
        // A valid token with its payload swapped for one naming someone else:
        // the signature no longer matches.
        let good = token("k1", claims(ISS, "aud-tag", "owner@example.com", 600));
        let other = token("k1", claims(ISS, "aud-tag", "owner@example.com", 900));
        let parts: Vec<&str> = good.split('.').collect();
        let forged = format!("{}.{}.{}", parts[0], other.split('.').nth(1).unwrap(), parts[2]);
        assert_eq!(verify_with(&forged, &k, &c).map_err(|e| e.0), Err("bad_signature"));
        // An unsigned (alg none / HS256) token never reaches key lookup.
        let hs = encode(
            &Header { kid: Some("k1".into()), ..Header::new(Algorithm::HS256) },
            &claims(ISS, "aud-tag", "owner@example.com", 600),
            &EncodingKey::from_secret(b"guess"),
        )
        .unwrap();
        assert_eq!(verify_with(&hs, &k, &c).map_err(|e| e.0), Err("wrong_algorithm"));
    }

    #[test]
    fn only_the_email_reasons_point_at_the_email_list() {
        for r in ["no_owner_emails", "email_not_allowed"] {
            assert!(rejection_fix(r).contains("AMUX_CF_ACCESS_EMAILS"), "{r}");
        }
        for r in ["unknown_key", "bad_signature", "malformed", "wrong_algorithm", "no_kid", "unusable_key",
                  "invalid", "wrong_audience", "wrong_issuer", "expired", "no_person"] {
            assert!(!rejection_fix(r).contains("AMUX_CF_ACCESS_EMAILS"), "{r}: {}", rejection_fix(r));
        }
        assert!(rejection_fix("wrong_audience").contains("AMUX_CF_ACCESS_AUD"));
        assert!(rejection_fix("wrong_issuer").contains("AMUX_CF_ACCESS_TEAM_DOMAIN"));
    }

    #[test]
    fn the_session_length_is_read_from_the_token() {
        use base64::Engine as _;
        let enc = |v: serde_json::Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
        let tok = |p: serde_json::Value| format!("{}.{}.sig", enc(serde_json::json!({"alg": "RS256"})), enc(p));
        assert_eq!(session_hours(&tok(serde_json::json!({"iat": 1000, "exp": 1000 + 24 * 3600}))), Some(24.0));
        assert_eq!(session_hours(&tok(serde_json::json!({"iat": 0, "exp": 30 * 24 * 3600}))), Some(720.0));
        assert_eq!(session_hours(&tok(serde_json::json!({"exp": 5}))), None, "no iat: unmeasured, not zero");
        assert_eq!(session_hours("not-a-token"), None);
    }

    #[test]
    fn the_setup_hint_reads_the_claimed_issuer_and_audience() {
        let t = token("k1", claims(ISS, "aud-tag", "owner@example.com", 600));
        assert_eq!(unverified_iss_aud(&t), (ISS.to_string(), "aud-tag".to_string()));
        assert_eq!(unverified_iss_aud("garbage"), (String::new(), String::new()));
    }
}
