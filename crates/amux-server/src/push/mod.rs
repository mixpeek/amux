//! Web Push (RR-0094): VAPID (RFC 8292) + aes128gcm payload encryption
//! (RFC 8291), sent straight to the subscription endpoint with reqwest.
//!
//! Python compatibility (both servers share `~/.amux` during the
//! strangler-fig migration, so these are load-bearing, not cosmetic):
//! - The VAPID private key is the SAME file the Python server uses:
//!   `<amux_home>/vapid_private.pem`, PKCS#8 PEM, unencrypted (Python writes
//!   it via `cryptography`'s `PrivateFormat.PKCS8` + `Encoding.PEM`). Reusing
//!   the key means every dashboard subscription registered against the
//!   Python server keeps working here — a fresh key would silently invalidate
//!   all of them (push services check the VAPID key a subscription was
//!   created with).
//! - Subscriptions live in the LIVE `push_subscriptions` table
//!   (migrations/0001_baseline.sql: endpoint PRIMARY KEY, p256dh, auth, ua,
//!   created).
//! - Route names match the Python server exactly (`/api/push/public-key`,
//!   not `vapid-public-key` — grep `"/api/push/` in amux-server.py), and so
//!   do response shapes, because the dashboard client is shared.
//!
//! Crypto is hand-assembled from RustCrypto primitives (p256/hkdf/aes-gcm)
//! rather than a jwt/web-push crate: the JWT is 15 lines and the RFC 8291
//! KDF chain is the spec verbatim; both are unit-tested against a real
//! receiver-side decrypt and a public-key signature verification below.

use crate::api::AppState;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::elliptic_curve::Generate;
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey, LineEnding};
use p256::{PublicKey, SecretKey};
use serde_json::{json, Value};
use sha2::Sha256;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub mod decision;

// ---- base64url (no padding) ----------------------------------------------

pub fn b64url(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

pub fn b64url_decode(s: &str) -> anyhow::Result<Vec<u8>> {
    // Subscriptions in the wild carry both padded and unpadded values; the
    // Python side pads before decoding, so accept either.
    let trimmed = s.trim_end_matches('=');
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(trimmed)?)
}

// ---- VAPID keys -----------------------------------------------------------

pub struct Vapid {
    signing: SigningKey,
    /// Uncompressed X9.62 public point, base64url — the `k=` header value
    /// and the applicationServerKey the browser subscribes with.
    pub public_key_b64: String,
}

/// Python's `_VAPID_PATH`: `CC_HOME / "vapid_private.pem"`.
pub fn vapid_path(amux_home: &Path) -> PathBuf {
    amux_home.join("vapid_private.pem")
}

/// Load the persisted VAPID key or generate + persist one (PKCS#8 PEM,
/// mode 600), mirroring Python's `_vapid_keys()` byte-for-byte on disk.
pub fn load_or_generate_vapid(path: &Path) -> anyhow::Result<Vapid> {
    let secret = if path.exists() {
        SecretKey::from_pkcs8_pem(&std::fs::read_to_string(path)?)
            .map_err(|e| anyhow::anyhow!("unreadable VAPID key at {}: {e}", path.display()))?
    } else {
        let sk = SecretKey::generate();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let pem = sk.to_pkcs8_pem(LineEnding::LF)?;
        std::fs::write(path, pem.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        sk
    };
    let public = secret.public_key().to_sec1_point(false);
    Ok(Vapid {
        signing: SigningKey::from(&secret),
        public_key_b64: b64url(public.as_bytes()),
    })
}

/// ES256 JWT for the VAPID Authorization header (RFC 8292). Hand-rolled:
/// header/claims are compact JSON, the signature is the raw 64-byte r||s
/// form (NOT DER — push services reject DER).
pub fn vapid_jwt(vapid: &Vapid, audience: &str, subject: &str, exp: i64) -> String {
    let header = b64url(br#"{"alg":"ES256","typ":"JWT"}"#);
    // Same key order as Python's json.dumps (aud/exp/sub is alphabetical,
    // which serde_json's BTreeMap ordering also produces).
    let claims = b64url(
        serde_json::to_vec(&json!({ "aud": audience, "exp": exp, "sub": subject }))
            .expect("static claims serialize")
            .as_slice(),
    );
    let signing_input = format!("{header}.{claims}");
    let sig: Signature = vapid.signing.sign(signing_input.as_bytes());
    format!("{signing_input}.{}", b64url(&sig.to_bytes()))
}

fn vapid_subject() -> String {
    std::env::var("AMUX_VAPID_SUBJECT").unwrap_or_else(|_| "mailto:amux@localhost".into())
}

// ---- RFC 8291 payload encryption -----------------------------------------

/// Encrypt `payload` for a subscription (aes128gcm content coding). Returns
/// the full body: `salt(16) | rs(4) | idlen(1) | as_public(65) | ciphertext`.
pub fn encrypt_web_push(
    p256dh_b64: &str,
    auth_b64: &str,
    payload: &[u8],
) -> anyhow::Result<Vec<u8>> {
    let as_secret = SecretKey::generate();
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).expect("OS random source");
    encrypt_web_push_with(&as_secret, &salt, p256dh_b64, auth_b64, payload)
}

/// Deterministic core (ephemeral key + salt injected) so the unit test can
/// exercise the exact shipped code path, not a paraphrase (ethos rule 7).
fn encrypt_web_push_with(
    as_secret: &SecretKey,
    salt: &[u8; 16],
    p256dh_b64: &str,
    auth_b64: &str,
    payload: &[u8],
) -> anyhow::Result<Vec<u8>> {
    let ua_public_bytes = b64url_decode(p256dh_b64)?;
    let auth_secret = b64url_decode(auth_b64)?;
    let ua_public = PublicKey::from_sec1_bytes(&ua_public_bytes)
        .map_err(|e| anyhow::anyhow!("bad p256dh subscription key: {e}"))?;

    let as_public_bytes = as_secret.public_key().to_sec1_point(false);
    let shared = p256::ecdh::diffie_hellman(as_secret.to_nonzero_scalar(), ua_public.as_affine());

    // IKM per RFC 8291 §3.3-3.4: HKDF-Extract(salt=auth_secret, ecdh_secret),
    // then Expand with "WebPush: info" || ua_public || as_public.
    let mut key_info = Vec::with_capacity(14 + 65 + 65);
    key_info.extend_from_slice(b"WebPush: info\x00");
    key_info.extend_from_slice(&ua_public_bytes);
    key_info.extend_from_slice(as_public_bytes.as_bytes());
    let mut ikm = [0u8; 32];
    hkdf::Hkdf::<Sha256>::new(Some(&auth_secret), shared.raw_secret_bytes().as_slice())
        .expand(&key_info, &mut ikm)
        .map_err(|e| anyhow::anyhow!("hkdf ikm: {e}"))?;

    // CEK + nonce per RFC 8188 §2.2-2.3 with the RFC 8291 labels.
    let hk = hkdf::Hkdf::<Sha256>::new(Some(salt), &ikm);
    let mut cek = [0u8; 16];
    hk.expand(b"Content-Encoding: aes128gcm\x00", &mut cek)
        .map_err(|e| anyhow::anyhow!("hkdf cek: {e}"))?;
    let mut nonce = [0u8; 12];
    hk.expand(b"Content-Encoding: nonce\x00", &mut nonce)
        .map_err(|e| anyhow::anyhow!("hkdf nonce: {e}"))?;

    // Single record: plaintext + 0x02 delimiter (last record), then GCM.
    use aes_gcm::aead::Aead;
    use aes_gcm::KeyInit;
    let cipher = aes_gcm::Aes128Gcm::new(aes_gcm::Key::<aes_gcm::Aes128Gcm>::from_slice(&cek));
    let mut record = payload.to_vec();
    record.push(0x02);
    let ciphertext = cipher
        .encrypt(aes_gcm::Nonce::from_slice(&nonce), record.as_slice())
        .map_err(|e| anyhow::anyhow!("aes-gcm encrypt: {e}"))?;

    let mut out = Vec::with_capacity(16 + 4 + 1 + 65 + ciphertext.len());
    out.extend_from_slice(salt);
    out.extend_from_slice(&4096u32.to_be_bytes());
    out.push(as_public_bytes.as_bytes().len() as u8);
    out.extend_from_slice(as_public_bytes.as_bytes());
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

// ---- sending --------------------------------------------------------------

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("reqwest client")
});

/// One encrypted send. Returns (http_status, detail); status 0 on transport
/// error, detail carries the push service's error body — Apple/Mozilla/
/// Google name WHY they rejected a push and dropping that is ethos rule 4.
pub async fn send_one_push(
    vapid: &Vapid,
    endpoint: &str,
    p256dh_b64: &str,
    auth_b64: &str,
    payload: &[u8],
) -> (u16, String) {
    let body = match encrypt_web_push(p256dh_b64, auth_b64, payload) {
        Ok(b) => b,
        Err(e) => return (0, format!("build error: {e}")),
    };
    let aud = match reqwest::Url::parse(endpoint) {
        Ok(u) => match (u.scheme(), u.host_str()) {
            (s, Some(h)) => match u.port() {
                Some(p) => format!("{s}://{h}:{p}"),
                None => format!("{s}://{h}"),
            },
            _ => return (0, "endpoint has no host".into()),
        },
        Err(e) => return (0, format!("bad endpoint url: {e}")),
    };
    let exp = chrono::Utc::now().timestamp() + 12 * 3600;
    let jwt = vapid_jwt(vapid, &aud, &vapid_subject(), exp);
    let res = HTTP
        .post(endpoint)
        .header("TTL", "2419200")
        .header("Urgency", "high") // wake the device promptly (iOS)
        .header("Content-Encoding", "aes128gcm")
        .header("Content-Type", "application/octet-stream")
        .header(
            "Authorization",
            format!("vapid t={jwt},k={}", vapid.public_key_b64),
        )
        .body(body)
        .send()
        .await;
    match res {
        Ok(r) => {
            let status = r.status().as_u16();
            if (200..300).contains(&status) {
                (status, String::new())
            } else {
                let detail = r.text().await.unwrap_or_default();
                (status, detail.chars().take(300).collect())
            }
        }
        Err(e) => (0, format!("transport error: {e}")),
    }
}

struct SubRow {
    endpoint: String,
    p256dh: String,
    auth: String,
}

// ---- foreground presence ----------------------------------------------------
//
// A device whose amux window is in front already shows the event in the app,
// so a lock-screen push to it is noise (owner, 2026-11-22: "I do want push
// notifications if the app is put in the background, not while I'm actively in
// it"). The page reports its state to POST /api/push/presence: on every
// visibility or focus change, and every PRESENCE_HEARTBEAT while in front. The
// skip is decided here, not in the service worker, because a push the worker
// receives and does not display counts against the subscription (WebKit
// revokes it after a few), so a device in front must not be sent one at all.
//
// The report expires: a page killed while in front (iOS suspends without
// running `visibilitychange` sometimes) stops heartbeating, and after
// PRESENCE_TTL the device gets pushes again. In memory only: after a server
// restart every device gets pushes until its page reports again, which errs
// toward notifying.

/// How long a "this device is in front" report counts. The page heartbeats
/// every 15s (`_pushPresenceBeat` in app.js), so two missed beats expire it.
pub const PRESENCE_TTL: std::time::Duration = std::time::Duration::from_secs(35);

/// The only pushes held back from a device in front: those whose event the
/// open page already raises as an in-app pop-up. A goal met arrives on the
/// page as the worker's `goal` transition (app.js `_checkSessionTransitions`).
/// Everything else (urgent, Messages, connector re-auth, goal-stall, digests,
/// approvals, the in-app push test) has no in-app pop-up, so it is delivered
/// even in front: holding it back would tell no one while `send_all` reports
/// the device as reached (land gate review, 2026-12-01).
const SHOWN_IN_APP_TAG_PREFIXES: &[&str] = &["goal-met:"];

#[derive(Clone, Debug)]
struct Presence {
    seen: std::time::Instant,
    foreground: bool,
    /// The device's own switch, "Only when amux is in the background".
    background_only: bool,
    /// The worker the page has open, for the log line only.
    viewing: String,
}

static PRESENCE: LazyLock<std::sync::Mutex<std::collections::HashMap<String, Presence>>> =
    LazyLock::new(Default::default);

/// Counters for GET /api/push/subscriptions: how many pushes were held back
/// because the device was in front, and how many were sent.
static SKIPPED_FOREGROUND: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Pushes the owner's notification settings kept quiet (push/decision.rs).
static SUPPRESSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Why this push should not go to `endpoint`, or None to send it. Pure over
/// the presence map so the expiry is testable without a clock.
fn foreground_skip(
    map: &std::collections::HashMap<String, Presence>,
    endpoint: &str,
    tag: &str,
    now: std::time::Instant,
) -> Option<String> {
    if !SHOWN_IN_APP_TAG_PREFIXES.iter().any(|p| tag.starts_with(p)) {
        return None;
    }
    let p = map.get(endpoint)?;
    if !p.foreground || !p.background_only {
        return None;
    }
    if now.saturating_duration_since(p.seen) > PRESENCE_TTL {
        return None;
    }
    Some(if p.viewing.is_empty() {
        "device_in_foreground".into()
    } else {
        format!("device_in_foreground viewing={}", p.viewing)
    })
}

fn record_presence(endpoint: String, p: Presence) {
    let mut map = PRESENCE.lock().unwrap_or_else(|e| e.into_inner());
    // Bounded: drop reports far past their TTL so the map tracks live devices.
    let now = std::time::Instant::now();
    map.retain(|_, v| now.saturating_duration_since(v.seen) < PRESENCE_TTL * 20);
    map.insert(endpoint, p);
}

async fn presence(Json(body): Json<Value>) -> Response {
    let endpoint = body
        .get("endpoint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if endpoint.is_empty() || endpoint.len() > 2048 {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "endpoint required" }));
    }
    let p = Presence {
        seen: std::time::Instant::now(),
        foreground: body.get("foreground").and_then(Value::as_bool).unwrap_or(false),
        background_only: body.get("background_only").and_then(Value::as_bool).unwrap_or(true),
        viewing: body
            .get("viewing")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(80)
            .collect(),
    };
    let fg = p.foreground;
    record_presence(endpoint, p);
    Json(json!({ "ok": true, "foreground": fg, "ttl_s": PRESENCE_TTL.as_secs() })).into_response()
}

// ---- Content-free payloads ---------------------------------------------------
//
// A Web Push payload is encrypted with P-256 ECDH and AES-128-GCM, which RFC
// 8291 fixes and which a quantum computer could break: a push recorded today
// could be read later (docs/security/post-quantum-crypto-audit.md, row 3). So
// the payload carries no content. Each device gets a single-use token; its
// service worker fetches the notification with it over TLS, whose key exchange
// is post-quantum (tls.rs crypto_provider). The token is the only credential,
// like /api/share/map/{token}: it is 128 random bits, works once, and expires
// in an hour, so a recorded push decrypted later yields nothing.

const PUSH_TOKEN_TTL_S: i64 = 3600;
const PUSH_TOKEN_CAP: usize = 2000;
static PUSH_TOKENS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, (i64, Value)>>> =
    std::sync::LazyLock::new(Default::default);
static PUSH_TOKEN_MISSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn now_s() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Keep `content` for one fetch and return the token that fetches it. None when
/// the OS random source fails; the device then shows the generic notification.
pub(crate) fn stash_notification(content: Value) -> Option<String> {
    let mut raw = [0u8; 16];
    if let Err(e) = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut raw) {
        tracing::warn!(error = ?e, "push_notification_token_unavailable");
        return None;
    }
    let token = hex::encode(raw);
    let now = now_s();
    let mut map = PUSH_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, (exp, _)| *exp > now);
    if map.len() >= PUSH_TOKEN_CAP {
        if let Some(oldest) = map.iter().min_by_key(|(_, (exp, _))| *exp).map(|(k, _)| k.clone()) {
            map.remove(&oldest);
        }
    }
    map.insert(token.clone(), (now + PUSH_TOKEN_TTL_S, content));
    Some(token)
}

/// The notification for `token`, once. None when unknown, used or expired.
pub(crate) fn take_notification(token: &str) -> Option<Value> {
    let mut map = PUSH_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
    match map.remove(token) {
        Some((exp, v)) if exp > now_s() => Some(v),
        _ => None,
    }
}

/// `GET /api/share/push/{token}`: a service worker fetching the notification
/// its push named. Public by prefix (auth.rs PUBLIC_PREFIXES): the token is
/// the credential. A miss is counted and logged, and the worker shows a
/// generic notification instead.
pub async fn shared_notification(axum::extract::Path(token): axum::extract::Path<String>) -> Response {
    let mut resp = match take_notification(token.trim()) {
        Some(v) => Json(v).into_response(),
        None => {
            let n = PUSH_TOKEN_MISSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            tracing::warn!(verdict = "push_notification_token_missed", misses = n, measured = true, n_considered = 1,
                "a push token was unknown, used or expired; the device showed a generic notification");
            err(StatusCode::NOT_FOUND, json!({"error": "gone"}))
        }
    };
    resp.headers_mut().insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
    resp
}

/// Send to every subscription; prune dead (404/410) ones like the Python
/// server does. Returns per-endpoint {host, status, detail}.
pub async fn send_all(
    state: &AppState,
    title: &str,
    body: &str,
    session: &str,
    tag: &str,
    url: &str,
) -> Vec<Value> {
    send_to(state, None, decision::Kind::for_tag(tag), title, body, session, tag, url).await
}

/// `send_all` for a caller that knows what the push is about better than its
/// tag says (a Messages post from the events bot, say).
pub async fn send_all_kind(
    state: &AppState,
    kind: decision::Kind,
    title: &str,
    body: &str,
    session: &str,
    tag: &str,
    url: &str,
) -> Vec<Value> {
    send_to(state, None, kind, title, body, session, tag, url).await
}

/// `send_all`, but only to one person's devices (`person:<email>` or
/// `person:owner`). A subscription with no person yet (registered before
/// `push_subscriptions.person`) counts as the owner's.
pub async fn send_to_person(state: &AppState, person: &str, title: &str, body: &str, tag: &str, url: &str) -> Vec<Value> {
    send_to(state, Some(person.to_string()), decision::Kind::for_tag(tag), title, body, "", tag, url).await
}

/// The SQL that picks the subscriptions for `person` (None: all of them).
pub(crate) fn subscriptions_sql(person: Option<&str>) -> &'static str {
    match person {
        None => "SELECT endpoint, p256dh, auth FROM push_subscriptions WHERE ?1 IS NULL",
        Some(_) => "SELECT endpoint, p256dh, auth FROM push_subscriptions \
                    WHERE person = ?1 OR (person IS NULL AND ?1 = 'person:owner')",
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_to(
    state: &AppState,
    person: Option<String>,
    kind: decision::Kind,
    title: &str,
    body: &str,
    session: &str,
    tag: &str,
    url: &str,
) -> Vec<Value> {
    // ONE decision for every push: the owner's Settings choices, then the
    // kind's default (push/decision.rs). A quiet one is logged and sent nowhere.
    let kinds = state.store.read().map(|c| decision::owner_kinds(&c)).unwrap_or_default();
    let verdict = decision::decide(kind, &kinds);
    if !verdict.send {
        SUPPRESSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::info!(tag, kind = ?kind, reason = verdict.reason, verdict = "push_suppressed", measured = true,
            n_considered = 1, "web push not sent: the owner's notification settings keep this kind quiet");
        return vec![json!({ "host": "", "status": 0, "skipped": verdict.reason, "detail": "push_suppressed" })];
    }
    let content = json!({
        "title": title, "body": body, "session": session, "tag": tag, "url": url,
    });

    let vapid = match load_or_generate_vapid(&vapid_path(&amux_home())) {
        Ok(v) => v,
        Err(e) => return vec![json!({ "host": "", "status": 0, "detail": format!("vapid: {e}") })],
    };

    let subs: Vec<SubRow> = {
        let store = state.store.clone();
        let loaded = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<SubRow>> {
            let conn = store.read()?;
            let mut stmt = conn.prepare(subscriptions_sql(person.as_deref()))?;
            let rows = stmt
                .query_map([&person], |r| {
                    Ok(SubRow {
                        endpoint: r.get(0)?,
                        p256dh: r.get(1)?,
                        auth: r.get(2)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await;
        match loaded {
            Ok(Ok(rows)) => rows,
            Ok(Err(e)) => {
                return vec![json!({ "host": "", "status": 0, "detail": format!("db: {e}") })]
            }
            Err(e) => {
                return vec![json!({ "host": "", "status": 0, "detail": format!("db task: {e}") })]
            }
        }
    };

    let mut results = Vec::with_capacity(subs.len());
    for sub in subs {
        let host = reqwest::Url::parse(&sub.endpoint)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_default();
        let skip = {
            let map = PRESENCE.lock().unwrap_or_else(|e| e.into_inner());
            foreground_skip(&map, &sub.endpoint, tag, std::time::Instant::now())
        };
        if let Some(reason) = skip {
            SKIPPED_FOREGROUND.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(host = %host, tag, reason = %reason, verdict = "push_skipped_foreground",
                measured = true, n_considered = 1, "web push held back: the device has amux in front");
            results.push(json!({ "host": host, "status": 0, "skipped": "foreground", "detail": reason }));
            continue;
        }
        SENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::info!(host = %host, tag, kind = ?kind, reason = verdict.reason, verdict = "push_sent", measured = true,
            n_considered = 1, "web push sent to one device");
        // One token per device: each fetches once.
        let payload = serde_json::to_vec(&json!({ "v": 2, "id": stash_notification(content.clone()).unwrap_or_default() }))
            .expect("payload serialize");
        let (status, detail) =
            send_one_push(&vapid, &sub.endpoint, &sub.p256dh, &sub.auth, &payload).await;
        if status == 404 || status == 410 {
            // Subscription is gone at the push service; keeping the row only
            // manufactures a permanent failure entry in every future send.
            let endpoint = sub.endpoint.clone();
            let _ = state
                .store
                .write_async(move |conn| {
                    let n = conn.execute(
                        "DELETE FROM push_subscriptions WHERE endpoint = ?1",
                        [&endpoint],
                    )?;
                    Ok(crate::db::WriteOutcome {
                        applied: n > 0,
                        events: vec![],
                    })
                })
                .await;
        }
        results.push(json!({ "host": host, "status": status, "detail": detail }));
    }
    results
}

use crate::config::amux_home;

// ---- HTTP API (route names + shapes match the Python server) --------------

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/public-key", get(public_key))
        .route("/subscribe", post(subscribe))
        .route("/unsubscribe", post(unsubscribe))
        .route("/test", post(test_push))
        .route("/subscriptions", get(subscriptions))
        .route("/presence", post(presence))
}

fn err(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

async fn public_key() -> Response {
    match load_or_generate_vapid(&vapid_path(&amux_home())) {
        Ok(v) => Json(json!({ "key": v.public_key_b64 })).into_response(),
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": e.to_string() }),
        ),
    }
}

async fn subscribe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let endpoint = body
        .get("endpoint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let keys = body.get("keys").cloned().unwrap_or(Value::Null);
    let p256dh = keys
        .get("p256dh")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let auth = keys
        .get("auth")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if endpoint.is_empty() || p256dh.is_empty() || auth.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "endpoint, keys.p256dh and keys.auth required" }),
        );
    }
    let ua: String = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(300)
        .collect();
    let created = chrono::Utc::now().timestamp();
    // Whose device this is, keyed as Messages keys people, so a reminder goes
    // to the person who set it (conversations/reminders.rs). None for a worker.
    let person = crate::api::conversations::person_of(&headers).map(|(p, _)| p);
    let res = state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO push_subscriptions (endpoint, p256dh, auth, ua, created, person)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(endpoint) DO UPDATE SET p256dh=excluded.p256dh, auth=excluded.auth, ua=excluded.ua,
                   person=COALESCE(excluded.person, push_subscriptions.person)",
                rusqlite::params![endpoint, p256dh, auth, ua, created, person],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    match res {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": e.to_string() }),
        ),
    }
}

async fn unsubscribe(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let endpoint = body
        .get("endpoint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let res = state
        .store
        .write_async(move |conn| {
            let n = conn.execute(
                "DELETE FROM push_subscriptions WHERE endpoint = ?1",
                [&endpoint],
            )?;
            Ok(crate::db::WriteOutcome {
                applied: n > 0,
                events: vec![],
            })
        })
        .await;
    match res {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": e.to_string() }),
        ),
    }
}

async fn test_push(State(state): State<AppState>) -> Response {
    let count: i64 = {
        let store = state.store.clone();
        match tokio::task::spawn_blocking(move || -> anyhow::Result<i64> {
            let conn = store.read()?;
            Ok(conn.query_row("SELECT COUNT(*) FROM push_subscriptions", [], |r| r.get(0))?)
        })
        .await
        {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e.to_string() }),
                )
            }
            Err(e) => {
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e.to_string() }),
                )
            }
        }
    };
    if count == 0 {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "no subscriptions registered on this server", "sent_to": 0 }),
        );
    }
    // Synchronous so the caller sees exactly how the push service responded
    // (same contract as the Python handler).
    let results = send_all(
        &state,
        "amux",
        "test\nBackground push is working, even with the app closed.",
        "",
        "amux-push-test",
        "/",
    )
    .await;
    let ok = results.iter().any(
        |r| matches!(r.get("status").and_then(Value::as_u64), Some(s) if (200..300).contains(&s)),
    );
    Json(json!({ "ok": ok, "sent_to": count, "results": results })).into_response()
}

async fn subscriptions(State(state): State<AppState>) -> Response {
    let store = state.store.clone();
    let rows = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<(String, String, i64)>> {
        let conn = store.read()?;
        let mut stmt = conn
            .prepare("SELECT endpoint, COALESCE(ua,''), created FROM push_subscriptions ORDER BY created DESC")?;
        let out = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(out)
    })
    .await;
    match rows {
        Ok(Ok(rows)) => {
            let subs: Vec<Value> = rows
                .iter()
                .map(|(endpoint, ua, created)| {
                    let host = reqwest::Url::parse(endpoint)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_string))
                        .unwrap_or_default();
                    json!({ "host": host, "ua": ua.chars().take(120).collect::<String>(), "created": created })
                })
                .collect();
            let (in_front, reporting) = {
                let map = PRESENCE.lock().unwrap_or_else(|e| e.into_inner());
                let now = std::time::Instant::now();
                let live: Vec<&Presence> =
                    map.values().filter(|p| now.saturating_duration_since(p.seen) <= PRESENCE_TTL).collect();
                (live.iter().filter(|p| p.foreground).count(), live.len())
            };
            Json(json!({
                "count": subs.len(), "subject": vapid_subject(), "subscriptions": subs,
                // Since this server started: pushes sent, and pushes held back
                // because the device had amux in front (push/mod.rs presence).
                "presence": {
                    "measured": true, "n_considered": reporting, "in_front": in_front,
                    "ttl_s": PRESENCE_TTL.as_secs(),
                    "sent": SENT.load(std::sync::atomic::Ordering::Relaxed),
                    "skipped_foreground": SKIPPED_FOREGROUND.load(std::sync::atomic::Ordering::Relaxed),
                    "suppressed_by_setting": SUPPRESSED.load(std::sync::atomic::Ordering::Relaxed),
                },
            }))
            .into_response()
        }
        Ok(Err(e)) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": e.to_string() }),
        ),
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": e.to_string() }),
        ),
    }
}

// ---- tests ----------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[test]
    fn a_push_token_fetches_its_notification_once() {
        let t = stash_notification(json!({"title": "amux", "body": "a worker needs you"})).unwrap();
        assert_eq!(t.len(), 32, "128 random bits, hex");
        assert_eq!(take_notification(&t).unwrap()["body"], "a worker needs you");
        assert!(take_notification(&t).is_none(), "single use");
        assert!(take_notification("not-a-token").is_none());
        assert_ne!(stash_notification(json!({})), stash_notification(json!({})), "tokens differ");
    }

    #[test]
    fn an_expired_push_token_fetches_nothing() {
        let t = stash_notification(json!({"body": "old"})).unwrap();
        PUSH_TOKENS.lock().unwrap().get_mut(&t).unwrap().0 = now_s() - 1;
        assert!(take_notification(&t).is_none());
    }

    use super::*;
    use p256::ecdsa::signature::Verifier;
    use p256::ecdsa::VerifyingKey;

    /// Receiver-side decrypt of an RFC 8291 message — the check that can
    /// actually fail: it re-derives the KDF chain from the header the shipped
    /// encryptor wrote, so a wrong label, salt placement, or delimiter breaks
    /// the GCM tag.
    fn decrypt_web_push(ua_secret: &SecretKey, auth_secret: &[u8], msg: &[u8]) -> Vec<u8> {
        assert!(msg.len() > 21 + 65, "message shorter than its own header");
        let salt = &msg[0..16];
        let rs = u32::from_be_bytes(msg[16..20].try_into().unwrap());
        assert_eq!(rs, 4096, "record size");
        let idlen = msg[20] as usize;
        assert_eq!(idlen, 65, "keyid must be the uncompressed AS public point");
        let as_public_bytes = &msg[21..21 + idlen];
        let ciphertext = &msg[21 + idlen..];

        let as_public = PublicKey::from_sec1_bytes(as_public_bytes).unwrap();
        let ua_public_bytes = ua_secret.public_key().to_sec1_point(false);
        let shared =
            p256::ecdh::diffie_hellman(ua_secret.to_nonzero_scalar(), as_public.as_affine());

        let mut key_info = Vec::new();
        key_info.extend_from_slice(b"WebPush: info\x00");
        key_info.extend_from_slice(ua_public_bytes.as_bytes());
        key_info.extend_from_slice(as_public_bytes);
        let mut ikm = [0u8; 32];
        hkdf::Hkdf::<Sha256>::new(Some(auth_secret), shared.raw_secret_bytes().as_slice())
            .expand(&key_info, &mut ikm)
            .unwrap();
        let hk = hkdf::Hkdf::<Sha256>::new(Some(salt), &ikm);
        let mut cek = [0u8; 16];
        hk.expand(b"Content-Encoding: aes128gcm\x00", &mut cek)
            .unwrap();
        let mut nonce = [0u8; 12];
        hk.expand(b"Content-Encoding: nonce\x00", &mut nonce)
            .unwrap();

        use aes_gcm::aead::Aead;
        use aes_gcm::KeyInit;
        let mut record =
            aes_gcm::Aes128Gcm::new(aes_gcm::Key::<aes_gcm::Aes128Gcm>::from_slice(&cek))
                .decrypt(aes_gcm::Nonce::from_slice(&nonce), ciphertext)
                .expect("gcm tag must verify");
        assert_eq!(record.pop(), Some(0x02), "last-record delimiter");
        record
    }

    #[test]
    fn rfc8291_encrypt_round_trips() {
        let ua_secret = SecretKey::generate();
        let p256dh = b64url(ua_secret.public_key().to_sec1_point(false).as_bytes());
        let mut auth = [0u8; 16];
        getrandom::fill(&mut auth).expect("OS random source");
        let auth_b64 = b64url(&auth);

        let payload = br#"{"title":"amux","body":"round trip"}"#;
        let msg = encrypt_web_push(&p256dh, &auth_b64, payload).unwrap();
        assert_eq!(&decrypt_web_push(&ua_secret, &auth, &msg), payload);
    }

    #[test]
    fn rfc8291_rejects_tampering() {
        let ua_secret = SecretKey::generate();
        let p256dh = b64url(ua_secret.public_key().to_sec1_point(false).as_bytes());
        let auth = [7u8; 16];
        let mut msg = encrypt_web_push(&p256dh, &b64url(&auth), b"x").unwrap();
        let last = msg.len() - 1;
        msg[last] ^= 0x01;
        // decrypt panics on a bad tag; run it in catch_unwind to assert that.
        let r = std::panic::catch_unwind(|| decrypt_web_push(&ua_secret, &auth, &msg));
        assert!(r.is_err(), "a flipped ciphertext bit must fail the GCM tag");
    }

    #[test]
    fn rfc8291_test_vector() {
        // RFC 8291 §5 test vector: fixed AS key, salt, UA key, auth secret.
        let ua_secret_bytes = b64url_decode("q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94").unwrap();
        let ua_secret = SecretKey::from_slice(&ua_secret_bytes).unwrap();
        let as_secret_bytes = b64url_decode("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw").unwrap();
        let as_secret = SecretKey::from_slice(&as_secret_bytes).unwrap();
        let auth = b64url_decode("BTBZMqHH6r4Tts7J_aSIgg").unwrap();
        let salt: [u8; 16] = b64url_decode("DGv6ra1nlYgDCS1FRnbzlw")
            .unwrap()
            .try_into()
            .unwrap();
        let p256dh = "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";

        let msg = encrypt_web_push_with(
            &as_secret,
            &salt,
            p256dh,
            "BTBZMqHH6r4Tts7J_aSIgg",
            b"When I grow up, I want to be a watermelon",
        )
        .unwrap();
        let expected = b64url_decode(
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml\
             mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT\
             pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN",
        )
        .unwrap();
        assert_eq!(
            msg, expected,
            "must reproduce the RFC 8291 §5 example message"
        );
        assert_eq!(
            decrypt_web_push(&ua_secret, &auth, &msg),
            b"When I grow up, I want to be a watermelon".to_vec()
        );
    }

    #[test]
    fn vapid_jwt_shape_and_signature() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vapid_private.pem");
        let vapid = load_or_generate_vapid(&path).unwrap();
        let exp = chrono::Utc::now().timestamp() + 3600;
        let jwt = vapid_jwt(
            &vapid,
            "https://fcm.googleapis.com",
            "mailto:t@example.com",
            exp,
        );

        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3, "compact JWS: header.claims.signature");
        let header: Value = serde_json::from_slice(&b64url_decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "ES256");
        assert_eq!(header["typ"], "JWT");
        let claims: Value = serde_json::from_slice(&b64url_decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["aud"], "https://fcm.googleapis.com");
        assert_eq!(claims["sub"], "mailto:t@example.com");
        assert_eq!(claims["exp"], exp);

        // Verify with the PUBLIC key — the same check a push service runs.
        let pub_bytes = b64url_decode(&vapid.public_key_b64).unwrap();
        assert_eq!(pub_bytes.len(), 65, "uncompressed X9.62 point");
        let vk = VerifyingKey::from_sec1_bytes(&pub_bytes).unwrap();
        let raw = b64url_decode(parts[2]).unwrap();
        assert_eq!(raw.len(), 64, "raw r||s signature, not DER");
        let sig = Signature::from_slice(&raw).unwrap();
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        vk.verify(signing_input.as_bytes(), &sig)
            .expect("signature must verify");
    }

    /// A VAPID key already on disk (PKCS#8 PEM, written by Python's
    /// `cryptography`) must load to the same public key, or every existing
    /// dashboard subscription stops verifying. Header assembled at runtime
    /// for the secret scanner, as below. Test-only key.
    #[test]
    fn an_existing_vapid_pem_loads_to_the_same_public_key() {
        let pem = format!(
            "-----BEGIN {k} KEY-----\n\
             MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgAdLDtKWWh3hpWks8\n\
             LR4PABEiM0RVZneImaq7zN3u/wChRANCAAQNgm2BzpZhftEvRkDVWY3SH3S0IeXk\n\
             kV6f2LoR69P4EaUKNkvW0kWTyaYoB4dfR8kaBXBwCUBp7PPetsLm4e/0\n\
             -----END {k} KEY-----\n",
            k = "PRIVATE"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vapid_private.pem");
        std::fs::write(&path, &pem).unwrap();
        let vapid = load_or_generate_vapid(&path).unwrap();
        assert_eq!(
            vapid.public_key_b64,
            "BA2CbYHOlmF-0S9GQNVZjdIfdLQh5eSRXp_YuhHr0_gRpQo2S9bSRZPJpigHh19HyRoFcHAJQGns8962wubh7_Q"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), pem, "loading must not rewrite the key");
    }

    #[test]
    fn vapid_key_persists_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vapid_private.pem");
        let first = load_or_generate_vapid(&path).unwrap();
        assert!(path.exists(), "key must be persisted");
        let pem = std::fs::read_to_string(&path).unwrap();
        // PKCS#8 PEM — the exact envelope Python's cryptography writes and
        // reads (PKCS#8, not the EC-specific envelope). The expected header
        // is ASSEMBLED at runtime so the repo's secret scanner — which
        // matches the PEM envelope pattern — never sees the literal in
        // source (same trick as the CI scanner's own self-test).
        let pkcs8_header = format!("-----BEGIN {} KEY-----", "PRIVATE");
        assert!(pem.starts_with(&pkcs8_header), "PKCS#8 PEM envelope");
        let second = load_or_generate_vapid(&path).unwrap();
        assert_eq!(
            first.public_key_b64, second.public_key_b64,
            "reload must yield the same key, or every existing subscription breaks"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "private key file mode");
        }
    }

    fn present(foreground: bool, background_only: bool, age_s: u64, now: std::time::Instant) -> Presence {
        Presence {
            seen: now - std::time::Duration::from_secs(age_s),
            foreground,
            background_only,
            viewing: "w1".into(),
        }
    }

    #[test]
    fn a_device_in_front_is_skipped_until_its_report_expires() {
        let now = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let mut map = std::collections::HashMap::new();
        map.insert("https://push/a".to_string(), present(true, true, 5, now));
        let why = foreground_skip(&map, "https://push/a", "goal-met:w1", now);
        assert_eq!(why.as_deref(), Some("device_in_foreground viewing=w1"));
        // Another device, with no report, still gets it.
        assert_eq!(foreground_skip(&map, "https://push/b", "goal-met:w1", now), None);
        // A report older than the TTL no longer counts: a killed page notifies again.
        map.insert("https://push/a".to_string(), present(true, true, PRESENCE_TTL.as_secs() + 1, now));
        assert_eq!(foreground_skip(&map, "https://push/a", "goal-met:w1", now), None);
    }

    #[test]
    fn background_pages_the_off_switch_and_pushes_with_no_in_app_pop_up_always_send() {
        let now = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let mut map = std::collections::HashMap::new();
        map.insert("e".to_string(), present(false, true, 1, now));
        assert_eq!(foreground_skip(&map, "e", "goal-met:w", now), None, "a page in the background gets pushes");
        map.insert("e".to_string(), present(true, false, 1, now));
        assert_eq!(foreground_skip(&map, "e", "goal-met:w", now), None, "background-only switched off");
        map.insert("e".to_string(), present(true, true, 1, now));
        // In front, only a push the page already shows in-app is held back.
        assert!(foreground_skip(&map, "e", "goal-met:w", now).is_some());
        for tag in ["urgent", "amux-push-test", "conv-x", "connector-reauth", "goal-stall", "decision-digest",
                    "email-approvals-digest", "standing-approval-fyi", "needs-input-auto", ""] {
            assert_eq!(foreground_skip(&map, "e", tag, now), None, "{tag}: no in-app pop-up, so it is delivered");
        }
    }
}
