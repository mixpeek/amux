//! One transcription setting for every place amux turns speech into text:
//! Dictate (`/api/dictate`) and Recordings (the `recordings-transcribe` job).
//!
//! The owner, 2026-10-25, looking at a sandbox recording that read "No local
//! transcriber: whisper-cli is not installed (brew install whisper-cpp)" while
//! Dictate on the same server transcribed fine through Gemini: "this should be
//! the same as dictate whatever is used there. we should have a centralized
//! transcription setting/config".
//!
//! The setting is the `transcription_engine` pref, changed in Settings >
//! Speech:
//!
//! - `auto` (default): a local engine when this server has one, else Gemini.
//! - `local`: only a local engine; nothing leaves the server.
//! - `gemini`: only Gemini, with the same key Dictate uses (your own key from
//!   Settings, else the server's GOOGLE_API_KEY).
//! - `openai`: OpenAI's speech to text (`gpt-transcribe`, its recommended
//!   model; owner 2026-12-22: "set up GPT latest speech to text model for
//!   dictation") with the server's OPENAI_API_KEY, the key Converse uses.
//!   Dictate asks it first for every take with audio, the Mac app's included,
//!   and falls back as Automatic does when it fails, so a dead key or an
//!   outage costs accuracy, never the take. Recordings follow Automatic.
//!
//! The local engines differ by caller (Dictate keeps a warm openai-whisper
//! worker for short clips; Recordings run whisper.cpp over long files), so
//! each caller reports whether its own local engine is usable and [`choose`]
//! decides. That function is the one rule both follow.

use super::AppState;
use crate::db::{PendingEvent, WriteOutcome};
use amux_core::revision::{EntityType, MutationKind};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::{json, Value};

pub(crate) const PREF: &str = "transcription_engine";
/// Where a person changes it. Every "cannot transcribe" message names it.
pub(crate) const SETTING: &str = "Settings > Speech";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pref {
    Auto,
    Local,
    Gemini,
    OpenAI,
    ElevenLabs,
}

impl Pref {
    pub(crate) fn parse(s: &str) -> Option<Pref> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(Pref::Auto),
            "local" => Some(Pref::Local),
            "gemini" => Some(Pref::Gemini),
            "openai" | "gpt" => Some(Pref::OpenAI),
            "elevenlabs" => Some(Pref::ElevenLabs),
            _ => None,
        }
    }
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Pref::Auto => "auto",
            Pref::Local => "local",
            Pref::Gemini => "gemini",
            Pref::OpenAI => "openai",
            Pref::ElevenLabs => "elevenlabs",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Pref::Auto => "Automatic",
            Pref::Local => "Local model",
            Pref::Gemini => "Gemini",
            Pref::OpenAI => "GPT (OpenAI)",
            Pref::ElevenLabs => "ElevenLabs",
        }
    }
}

/// One use's setting (api/stt.rs) in the shape the engine rule reads: its
/// own `transcription_<use>` pref, else the shared one.
pub(crate) fn pref_for(conn: &rusqlite::Connection, u: super::stt::Use) -> Pref {
    use super::stt::Provider;
    match super::stt::choice(conn, u).0.provider {
        None => Pref::Auto,
        Some(Provider::Local) => Pref::Local,
        Some(Provider::Gemini) => Pref::Gemini,
        Some(Provider::OpenAI) => Pref::OpenAI,
        Some(Provider::ElevenLabs) => Pref::ElevenLabs,
    }
}

/// The saved setting. Missing or unreadable reads as `auto`.
pub(crate) fn pref(conn: &rusqlite::Connection) -> Pref {
    conn.query_row("SELECT value FROM prefs WHERE key=?1", [PREF], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|v| Pref::parse(&v))
        .unwrap_or(Pref::Auto)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Engine {
    Local,
    /// A cloud engine: the use's chain in api/stt.rs, chosen one first.
    Cloud,
    /// Nothing can transcribe, in words that name the setting and the fix.
    Unavailable(String),
}

/// THE rule: which engine a caller uses, from the setting, whether the
/// caller's local engine is usable (and why not), and whether any cloud
/// engine has a key (`cloud`; for Gemini only, the Gemini key).
pub(crate) fn choose(pref: Pref, local: Result<(), &str>, cloud: bool) -> Engine {
    match (pref, local, cloud) {
        (Pref::Gemini | Pref::OpenAI | Pref::ElevenLabs, _, true) | (Pref::Auto, Err(_), true) => Engine::Cloud,
        (Pref::Local | Pref::Auto, Ok(()), _) => Engine::Local,
        (Pref::Gemini, _, false) => Engine::Unavailable(format!(
            "{SETTING} is set to Gemini, and no Gemini key is set. Add one there, or set GOOGLE_API_KEY in server.env."
        )),
        // A chosen cloud engine with no key falls back to the local engine.
        (Pref::OpenAI | Pref::ElevenLabs, Ok(()), false) => Engine::Local,
        (p @ (Pref::OpenAI | Pref::ElevenLabs), Err(why), false) => Engine::Unavailable(format!(
            "{SETTING} is set to {}, no cloud engine has a key, and this server has no local engine ({why}). Add a key in server.env, or install a local engine.",
            p.label()
        )),
        (Pref::Local, Err(why), _) => Engine::Unavailable(format!(
            "{SETTING} is set to Local model, and this server has no local engine ({why}). Choose Automatic or Gemini there, or install one."
        )),
        (Pref::Auto, Err(why), false) => Engine::Unavailable(format!(
            "No transcriber: this server has no local engine ({why}) and no Gemini key. Add a Gemini key in {SETTING} (or GOOGLE_API_KEY in server.env), or install a local engine."
        )),
    }
}

// ---- OpenAI speech to text ------------------------------------------------

pub(crate) const OPENAI_KEY: &str = "OPENAI_API_KEY";
/// OpenAI's recommended model for recorded speech
/// (developers.openai.com/api/docs/guides/speech-to-text, read 2026-12-22;
/// whisper-1 and gpt-4o-*-transcribe shut down 2027-02-26).
/// `AMUX_DICTATION_OPENAI_MODEL` names another.
pub(crate) const OPENAI_MODEL_DEFAULT: &str = "gpt-transcribe";

/// Tests point OpenAI at a stand-in: `(key, base)`. Process env is not
/// hermetic under parallel tests; holders take dictation's ENGINE_LOCK.
#[cfg(test)]
pub(crate) static OPENAI_OVERRIDE: std::sync::Mutex<Option<(String, String)>> = std::sync::Mutex::new(None);

/// The server's OpenAI key (server.env, else the process env). Never returned.
pub(crate) fn openai_key() -> Option<String> {
    #[cfg(test)]
    if let Some((k, _)) = OPENAI_OVERRIDE.lock().expect("openai override").clone() {
        return Some(k).filter(|k| !k.is_empty());
    }
    super::settings::effective_env(&crate::config::amux_home(), OPENAI_KEY)
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
}

pub(crate) fn openai_model() -> String {
    super::settings::effective_env(&crate::config::amux_home(), "AMUX_DICTATION_OPENAI_MODEL")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| OPENAI_MODEL_DEFAULT.to_string())
}

/// `AMUX_OPENAI_BASE` points a test at a stand-in for api.openai.com.
fn openai_base() -> String {
    #[cfg(test)]
    if let Some((_, b)) = OPENAI_OVERRIDE.lock().expect("openai override").clone() {
        return b;
    }
    std::env::var("AMUX_OPENAI_BASE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "https://api.openai.com/v1".into())
        .trim_end_matches('/')
        .to_string()
}

/// A filename OpenAI reads the container from: it goes by the extension.
fn openai_filename(mime: &str) -> &'static str {
    let m = mime.to_ascii_lowercase();
    if m.contains("webm") {
        "take.webm"
    } else if m.contains("ogg") || m.contains("opus") {
        "take.ogg"
    } else if m.contains("wav") || m.contains("wave") {
        "take.wav"
    } else if m.contains("mpeg") || m.contains("mp3") {
        "take.mp3"
    } else if m.contains("flac") {
        "take.flac"
    } else if m.contains("aac") || m.contains("m4a") || m.contains("mp4") {
        "take.m4a"
    } else {
        "take.webm"
    }
}

/// A keyword OpenAI accepts: one line with no angle brackets. One that breaks
/// the rule refuses the whole request, so it is cleaned rather than sent.
fn clean_keyword(k: &str) -> Option<String> {
    let k: String = k.chars().filter(|c| !matches!(c, '<' | '>' | '\r' | '\n')).collect();
    let k = k.trim();
    (!k.is_empty() && k.chars().count() <= 80).then(|| k.to_string())
}

/// The multipart body of POST /v1/audio/transcriptions, built by hand: the
/// workspace's reqwest has no multipart feature.
pub(crate) fn openai_form(
    boundary: &str,
    model: &str,
    audio: &[u8],
    mime: &str,
    prompt: &str,
    keywords: &[String],
    language: Option<&str>,
) -> Vec<u8> {
    let mut b: Vec<u8> = Vec::with_capacity(audio.len() + 4096);
    let field = |b: &mut Vec<u8>, name: &str, value: &str| {
        b.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    };
    field(&mut b, "model", model);
    field(&mut b, "response_format", "json");
    if !prompt.trim().is_empty() {
        field(&mut b, "prompt", prompt.trim());
    }
    let mut seen = std::collections::HashSet::new();
    for k in keywords.iter().filter_map(|k| clean_keyword(k)).filter(|k| seen.insert(k.to_lowercase())).take(100) {
        field(&mut b, "keywords[]", &k);
    }
    if let Some(l) = language.map(str::trim).filter(|l| !l.is_empty() && *l != "auto") {
        field(&mut b, "languages[]", l);
    }
    let ctype = if mime.trim().is_empty() { "application/octet-stream" } else { mime.trim() };
    b.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\nContent-Type: {ctype}\r\n\r\n",
            openai_filename(mime)
        )
        .as_bytes(),
    );
    b.extend_from_slice(audio);
    b.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    b
}

/// The last answer OpenAI gave: (unix ms, ok, why not). The Dictation tab says
/// it beside the engine, so an account out of credits reads as that, not as
/// takes that quietly fell back (2026-12-22: the server's key answered 429
/// insufficient_quota on its first take).
static OPENAI_LAST: std::sync::Mutex<Option<(i64, bool, String)>> = std::sync::Mutex::new(None);

fn openai_note(ok: bool, why: &str) {
    if let Ok(mut l) = OPENAI_LAST.lock() {
        *l = Some((chrono::Utc::now().timestamp_millis(), ok, why.to_string()));
    }
    // The provider catalog (api/stt.rs) reads the same answer, so an empty
    // account seen by Dictate marks OpenAI unavailable in every picker.
    let code = if why.contains("out of credits") {
        "out_of_credits"
    } else if why.contains("was refused") {
        "bad_key"
    } else if why.contains("rate limiting") {
        "rate_limited"
    } else {
        "error"
    };
    let failure = (!ok).then(|| super::stt::Failure { code, why: why.to_string() });
    super::stt::note(super::stt::Provider::OpenAI, failure.as_ref());
}

/// OpenAI's error in words a person can act on.
fn openai_why(status: u16, code: &str, msg: &str) -> String {
    match (status, code) {
        (429, "insufficient_quota" | "credit_balance_exhausted") => "the OpenAI account is out of credits".into(),
        (401, _) => "OPENAI_API_KEY was refused".into(),
        (429, _) => "OpenAI is rate limiting this key".into(),
        _ => format!("openai {status}: {msg}"),
    }
}

/// One take through OpenAI. `Ok("")` is a take with no speech in it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn openai_transcribe(
    key: &str,
    model: &str,
    mime: &str,
    audio: &[u8],
    prompt: &str,
    keywords: &[String],
    language: Option<&str>,
    timeout_s: u64,
) -> Result<String, String> {
    if audio.is_empty() {
        return Err("no audio".into());
    }
    let boundary = format!("amux{:016x}", rand_u64());
    let body = openai_form(&boundary, model, audio, mime, prompt, keywords, language);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout_s))
        .build()
        .map_err(|e| e.to_string())?;
    let r = client
        .post(format!("{}/audio/transcriptions", openai_base()))
        .bearer_auth(key)
        .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
        .body(body)
        .send()
        .await
        .map_err(|e| {
            let why = format!("openai: {}", if e.is_timeout() { "timed out".to_string() } else { e.to_string() });
            openai_note(false, &why);
            why
        })?;
    let status = r.status();
    let v: Value = r.json().await.unwrap_or_else(|_| json!({}));
    if !status.is_success() {
        // A 401 echoes a masked key; nothing key-shaped goes into a log line.
        let msg: String = v["error"]["message"].as_str().unwrap_or("").chars().take(200).collect();
        let msg = msg.split_whitespace().filter(|w| !w.starts_with("sk-")).collect::<Vec<_>>().join(" ");
        let code = v["error"]["code"].as_str().or(v["error"]["type"].as_str()).unwrap_or("");
        let why = openai_why(status.as_u16(), code, &msg);
        openai_note(false, &why);
        return Err(why);
    }
    openai_note(true, "");
    Ok(v["text"].as_str().unwrap_or("").trim().to_string())
}

fn rand_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.finish()
}

/// The Gemini key Dictate and Recordings share: the owner's own key saved in
/// Settings (write-only: never returned to a client), else the server's
/// GOOGLE_API_KEY. `(key, "byo" | "server")`; an empty key means none.
pub(crate) fn gemini_key(conn: &rusqlite::Connection) -> (String, &'static str) {
    super::dictation::dictation_key(conn)
}

/// How to install a missing tool on THIS host: the Homebrew formula on a Mac,
/// `elsewhere` (a full instruction) on any other system. A Linux box was told
/// to run `brew install whisper-cpp` (sandbox, 2026-10-25).
pub(crate) fn install_hint(brew: &str, elsewhere: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("brew install {brew}")
    } else {
        elsewhere.to_string()
    }
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/transcription", axum::routing::get(get_config).post(post_config))
}

/// What each caller uses right now and why, for the Settings section.
///
/// `engine` is what Dictate is set to (its own pref, else the shared one), the
/// value the Dictation tab and the Mac app read; `shared_engine` is the one
/// setting every use without its own follows. `providers` and `uses` carry
/// each provider's models and what each use runs (api/stt.rs).
async fn status(state: &AppState) -> anyhow::Result<Value> {
    use super::stt::Use;
    let store = state.store.clone();
    let (p, pd, pr, (key, src), live) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = store.read()?;
        Ok((pref(&conn), pref_for(&conn, Use::Dictate), pref_for(&conn, Use::Recordings), gemini_key(&conn), super::recording_stt::status(&conn)))
    })
    .await??;
    let gemini = !key.is_empty();
    let dictate_local = super::dictation::local_status().await;
    let rec_local = tokio::task::spawn_blocking(super::recordings::local_status).await?;
    let engine_name = |e: &Engine, local_name: &str| -> Value {
        match e {
            Engine::Local => json!({"engine": local_name, "available": true}),
            Engine::Cloud => json!({"engine": "gemini", "available": true}),
            Engine::Unavailable(why) => json!({"engine": "none", "available": false, "why_unavailable": why}),
        }
    };
    // Dictate asks a chosen OpenAI or ElevenLabs engine first and then falls
    // back as Automatic does (dictation.rs), so its rule reads Automatic for
    // those two.
    let pd_rule = if matches!(pd, Pref::OpenAI | Pref::ElevenLabs) { Pref::Auto } else { pd };
    let d = choose(pd_rule, dictate_local.as_ref().map(|_| ()).map_err(String::as_str), gemini);
    let (providers, mut uses, realtime) = super::stt::status_fields(
        state,
        super::stt::LocalEngines { dictate: dictate_local.clone(), recordings: rec_local.clone() },
    )
    .await?;
    uses["recordings"]["live"] = live;
    let local_name = super::dictation::local_engine_name().await;
    let chosen_first = |id: &str| -> Option<Value> {
        let first = &uses["dictate"]["first"];
        (first["engine"] == id).then(|| first.clone())
    };
    let dictate_uses = match pd {
        Pref::OpenAI | Pref::ElevenLabs => match chosen_first(pd.as_str()) {
            Some(first) => json!({"engine": pd.as_str(), "available": true, "model": first["model"].clone(), "fallback": engine_name(&d, local_name)}),
            None => engine_name(&d, local_name),
        },
        _ => engine_name(&d, local_name),
    };
    // Recordings run the first engine of their own chain.
    let rf = &uses["recordings"]["first"];
    let recordings_uses = match rf["engine"].as_str() {
        Some("local") => json!({"engine": "whisper.cpp", "available": true, "model": rf["model"].clone()}),
        Some(e) => json!({"engine": e, "available": true, "model": rf["model"].clone()}),
        None => json!({"engine": "none", "available": false,
            "why_unavailable": uses["recordings"]["why_unavailable"].as_str().map(String::from)
                .or_else(|| match choose(pr, rec_local.as_ref().map(|_| ()).map_err(String::as_str), false) { Engine::Unavailable(w) => Some(w), _ => None })}),
    };
    Ok(json!({
        "providers": providers,
        "uses": uses,
        "realtime": realtime,
        "engine": pd.as_str(),
        "shared_engine": p.as_str(),
        "setting": SETTING,
        "choices": ["auto", "local", "gemini", "openai", "elevenlabs"],
        "openai": {"configured": openai_key().is_some(), "model": openai_model(),
            // measured=false: no take has reached OpenAI since the server started.
            "last": match OPENAI_LAST.lock().ok().and_then(|l| l.clone()) {
                Some((at, ok, why)) => json!({"measured": true, "at": at, "ok": ok, "error": why}),
                None => json!({"measured": false}),
            }},
        "gemini": {"configured": gemini, "source": if gemini { src } else { "none" }, "model": super::dictation::dictation_model()},
        "dictate": {"uses": dictate_uses, "local": match &dictate_local { Ok(m) => json!({"available": true, "model": m}), Err(w) => json!({"available": false, "why": w}) }},
        "recordings": {"uses": recordings_uses, "local": match &rec_local { Ok(m) => json!({"available": true, "model": m}), Err(w) => json!({"available": false, "why": w}) }},
    }))
}

async fn get_config(State(state): State<AppState>) -> Response {
    match status(&state).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

async fn post_config(State(state): State<AppState>, body: axum::body::Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    // One use's provider and model (Settings > Speech).
    if v.get("use").is_some() {
        if let Err((st, e)) = super::stt::set_use(&state, &v).await {
            return (st, Json(json!({"error": e}))).into_response();
        }
        crate::runtime_jobs::registry::trigger(crate::runtime_jobs::registry::ids::RECORDINGS_TRANSCRIBE);
        return get_config(State(state)).await;
    }
    let Some(p) = v["engine"].as_str().and_then(Pref::parse) else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "engine must be auto, local, gemini, openai or elevenlabs"}))).into_response();
    };
    let write = state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO prefs (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=?2",
                rusqlite::params![PREF, p.as_str()],
            )?;
            // The one shared setting applies to every use again.
            for u in super::stt::Use::ALL {
                conn.execute("DELETE FROM prefs WHERE key=?1", [u.pref_key()])?;
            }
            Ok(WriteOutcome {
                applied: true,
                events: vec![PendingEvent {
                    entity_type: EntityType::Other("pref".into()),
                    entity_id: PREF.into(),
                    mutation: MutationKind::Updated,
                    payload: None,
                }],
            })
        })
        .await;
    if let Err(e) = write {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response();
    }
    tracing::info!(engine = p.as_str(), measured = true, n_considered = 1, verdict = "transcription_engine_set",
        "transcription engine setting changed; Dictate and Recordings both follow it");
    // A recording that was waiting for an engine may have one now.
    crate::runtime_jobs::registry::trigger(crate::runtime_jobs::registry::ids::RECORDINGS_TRANSCRIBE);
    get_config(State(state)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_rule_for_every_setting_and_engine_state() {
        let none: Result<(), &str> = Err("whisper-cli is not installed");
        // Automatic: local first, Gemini when there is no local engine.
        assert_eq!(choose(Pref::Auto, Ok(()), true), Engine::Local);
        assert_eq!(choose(Pref::Auto, none, true), Engine::Cloud, "the sandbox: no whisper-cli, Dictate's Gemini key");
        assert!(matches!(choose(Pref::Auto, none, false), Engine::Unavailable(w) if w.contains(SETTING) && w.contains("GOOGLE_API_KEY") && w.contains("whisper-cli is not installed")));
        // Local only never reaches Gemini.
        assert_eq!(choose(Pref::Local, Ok(()), true), Engine::Local);
        assert!(matches!(choose(Pref::Local, none, true), Engine::Unavailable(w) if w.contains("Local model") && w.contains(SETTING)));
        // Gemini only never runs the local engine.
        assert_eq!(choose(Pref::Gemini, Ok(()), true), Engine::Cloud);
        assert!(matches!(choose(Pref::Gemini, Ok(()), false), Engine::Unavailable(w) if w.contains("set to Gemini, and") && w.contains("GOOGLE_API_KEY")));
        // A chosen OpenAI or ElevenLabs engine goes first; with no key at all, the local engine.
        assert_eq!(choose(Pref::ElevenLabs, Ok(()), true), Engine::Cloud);
        assert_eq!(choose(Pref::OpenAI, Ok(()), true), Engine::Cloud);
        assert_eq!(choose(Pref::OpenAI, Ok(()), false), Engine::Local);
        assert!(matches!(choose(Pref::ElevenLabs, none, false), Engine::Unavailable(w) if w.contains("set to ElevenLabs") && w.contains(SETTING)));
    }

    #[test]
    fn the_setting_parses_and_defaults_to_automatic() {
        assert_eq!(Pref::parse("Gemini"), Some(Pref::Gemini));
        assert_eq!(Pref::parse(" local "), Some(Pref::Local));
        assert_eq!(Pref::parse(""), Some(Pref::Auto));
        assert_eq!(Pref::parse("whisper"), None);
        assert_eq!(Pref::parse("OpenAI"), Some(Pref::OpenAI));
        assert_eq!(Pref::OpenAI.as_str(), "openai");
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE prefs (key TEXT PRIMARY KEY, value TEXT)", []).unwrap();
        assert_eq!(pref(&conn), Pref::Auto, "unset");
        conn.execute("INSERT INTO prefs VALUES (?1, 'gemini')", [PREF]).unwrap();
        assert_eq!(pref(&conn), Pref::Gemini);
        conn.execute("UPDATE prefs SET value='nonsense' WHERE key=?1", [PREF]).unwrap();
        assert_eq!(pref(&conn), Pref::Auto, "garbage reads as automatic");
    }

    #[test]
    fn openai_falls_back_as_automatic_does() {
        let none: Result<(), &str> = Err("no whisper");
        // Chosen for a use, OpenAI goes first (api/stt.rs keeps the next engines).
        assert_eq!(choose(Pref::OpenAI, Ok(()), true), Engine::Cloud);
        assert_eq!(choose(Pref::OpenAI, none, true), Engine::Cloud);
        assert!(matches!(choose(Pref::OpenAI, none, false), Engine::Unavailable(_)));
    }

    #[test]
    fn an_openai_refusal_says_what_to_do() {
        assert_eq!(openai_why(429, "insufficient_quota", "You have no credits remaining."), "the OpenAI account is out of credits");
        assert_eq!(openai_why(429, "credit_balance_exhausted", ""), "the OpenAI account is out of credits");
        assert_eq!(openai_why(429, "rate_limit_exceeded", ""), "OpenAI is rate limiting this key");
        assert_eq!(openai_why(401, "invalid_api_key", ""), "OPENAI_API_KEY was refused");
        assert_eq!(openai_why(500, "", "boom"), "openai 500: boom");
    }

    #[test]
    fn the_openai_form_is_what_the_api_documents() {
        let kw: Vec<String> = ["amux", "bad<word>", "two\nlines", " ", "AMUX"].iter().map(|s| s.to_string()).collect();
        let b = openai_form("BB", "gpt-transcribe", b"AUDIO", "audio/webm;codecs=opus", "context here", &kw, Some("en"));
        let s = String::from_utf8_lossy(&b).to_string();
        assert!(s.starts_with("--BB\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-transcribe\r\n"));
        assert!(s.contains("name=\"prompt\"\r\n\r\ncontext here\r\n"));
        assert!(s.contains("name=\"keywords[]\"\r\n\r\namux\r\n"));
        assert!(s.contains("name=\"keywords[]\"\r\n\r\nbadword\r\n"), "angle brackets dropped, not the request");
        assert!(s.contains("name=\"keywords[]\"\r\n\r\ntwolines\r\n"));
        assert_eq!(s.matches("keywords[]").count(), 3, "an empty keyword and a case duplicate are not sent");
        assert!(s.contains("name=\"languages[]\"\r\n\r\nen\r\n"));
        assert!(!s.contains("name=\"language\""), "the singular field is never sent with languages[]");
        assert!(s.ends_with("filename=\"take.webm\"\r\nContent-Type: audio/webm;codecs=opus\r\n\r\nAUDIO\r\n--BB--\r\n"));
        let auto = String::from_utf8_lossy(&openai_form("BB", "m", b"A", "audio/mp4", "", &[], Some("auto"))).to_string();
        assert!(!auto.contains("languages[]") && !auto.contains("name=\"prompt\"") && auto.contains("take.m4a"));
    }

    #[test]
    fn no_brew_command_off_a_mac() {
        let h = install_hint("whisper-cpp", "build it from github.com/ggml-org/whisper.cpp");
        assert_eq!(h.starts_with("brew "), cfg!(target_os = "macos"));
    }
}
