//! Speech-to-text providers: which ones this server can use, with which
//! models, per use, and the calls that send audio to each of them.
//!
//! Owner, 2026-12-23: "We could also use models like 11 Labs, Gemini, GPT,
//! etc., for dictation, for speech to text, and for converse, based off of
//! which providers have which models available."
//!
//! Three uses pick an engine on their own: Dictate, Recordings (voice notes
//! included) and Converse's speech recognition when it does not run on
//! OpenAI's realtime voice. Each is a pref, `transcription_<use>`, holding
//! `auto`, `local`, or `<provider>[:<model>]`; a use with no pref of its own
//! follows the older single `transcription_engine` pref, so a server set up
//! before this keeps its behaviour. The values live server-side, so every
//! device shares them.
//!
//! The catalog ([`catalog`]) asks each provider whose key is set for its
//! models with a call that costs nothing: OpenAI's model list, Gemini's model
//! lookup, and for ElevenLabs a speech-to-text request naming no real model,
//! which it refuses with the list of models it has (it lists no speech to text
//! models under /v1/models). Answers are cached for ten minutes. No paid
//! transcription is ever sent to probe.
//!
//! A take goes to the chosen engine first and then, on a provider error, to
//! the next engine that has a key ([`transcribe_chain`]), and the result names
//! every engine it fell back from and why, in words a person can act on
//! ([`readable`]). Every transcription logs one `stt_transcribed` or
//! `stt_failed` verdict naming the use, engine, model, fallback and outcome.
//!
//! Converse. Its realtime voice runs on OpenAI (Realtime or GPT-Live). The
//! `stt` engine in its picker needs no OpenAI: each utterance goes through
//! POST /api/transcription/transcribe?use=converse and replies are spoken by
//! the browser, as Browser speech does. Two realtime voice engines could
//! replace OpenAI's outright, and the picker lists both as unavailable with
//! the reason "not built yet" ([`realtime_alternatives`]):
//! - Gemini Live API: bidirectional audio over a WebSocket with tool calls,
//!   using the GOOGLE_API_KEY this server already has. The closest fit, since
//!   Converse's tool loop maps onto its function calling.
//! - ElevenLabs Conversational AI: a hosted agent (speech to text, an LLM of
//!   its choice, TTS) over a WebSocket; the worker's tools would have to be
//!   registered as the agent's client tools.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Provider {
    Local,
    OpenAI,
    ElevenLabs,
    Gemini,
}

impl Provider {
    /// The order Automatic tries cloud engines in: the one amux has used
    /// longest first.
    pub(crate) const CLOUD: [Provider; 3] = [Provider::Gemini, Provider::ElevenLabs, Provider::OpenAI];
    pub(crate) const ALL: [Provider; 4] = [Provider::Local, Provider::Gemini, Provider::ElevenLabs, Provider::OpenAI];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Provider::Local => "local",
            Provider::OpenAI => "openai",
            Provider::ElevenLabs => "elevenlabs",
            Provider::Gemini => "gemini",
        }
    }
    pub(crate) fn label(self) -> &'static str {
        match self {
            Provider::Local => "Local model",
            Provider::OpenAI => "OpenAI",
            Provider::ElevenLabs => "ElevenLabs",
            Provider::Gemini => "Gemini",
        }
    }
    pub(crate) fn parse(s: &str) -> Option<Provider> {
        match s.trim().to_ascii_lowercase().as_str() {
            "local" => Some(Provider::Local),
            "openai" | "gpt" => Some(Provider::OpenAI),
            "elevenlabs" | "11labs" | "eleven" => Some(Provider::ElevenLabs),
            "gemini" | "google" => Some(Provider::Gemini),
            _ => None,
        }
    }
    /// The server.env name of the key a cloud provider needs.
    pub(crate) fn key_env(self) -> &'static str {
        match self {
            Provider::Local => "",
            Provider::OpenAI => "OPENAI_API_KEY",
            Provider::ElevenLabs => "ELEVENLABS_API_KEY",
            Provider::Gemini => "GOOGLE_API_KEY",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Use {
    Dictate,
    Recordings,
    Converse,
}

impl Use {
    pub(crate) const ALL: [Use; 3] = [Use::Dictate, Use::Recordings, Use::Converse];
    pub(crate) fn id(self) -> &'static str {
        match self {
            Use::Dictate => "dictate",
            Use::Recordings => "recordings",
            Use::Converse => "converse",
        }
    }
    pub(crate) fn parse(s: &str) -> Option<Use> {
        Use::ALL.into_iter().find(|u| u.id() == s.trim().to_ascii_lowercase())
    }
    pub(crate) fn pref_key(self) -> String {
        format!("transcription_{}", self.id())
    }
}

/// What a use is set to: `provider: None` is Automatic; an empty `model` is
/// the provider's default.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct Choice {
    pub provider: Option<Provider>,
    pub model: String,
}

impl Choice {
    pub(crate) fn parse(s: &str) -> Option<Choice> {
        let s = s.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("auto") {
            return Some(Choice::default());
        }
        let (p, m) = s.split_once(':').unwrap_or((s, ""));
        let provider = Provider::parse(p)?;
        let model: String = m.trim().chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).take(80).collect();
        Some(Choice { provider: Some(provider), model: if provider == Provider::Local { String::new() } else { model } })
    }
    pub(crate) fn value(&self) -> String {
        match (self.provider, self.model.is_empty()) {
            (None, _) => "auto".into(),
            (Some(p), true) => p.id().into(),
            (Some(p), false) => format!("{}:{}", p.id(), self.model),
        }
    }
}

fn read_pref(conn: &rusqlite::Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM prefs WHERE key=?1", [key], |r| r.get::<_, String>(0)).ok()
}

/// A use's setting: its own pref, else the older shared one, else Automatic.
/// `(choice, own)`: `own` is false when the value came from the shared pref.
pub(crate) fn choice(conn: &rusqlite::Connection, u: Use) -> (Choice, bool) {
    if let Some(c) = read_pref(conn, &u.pref_key()).and_then(|v| Choice::parse(&v)) {
        return (c, true);
    }
    let shared = read_pref(conn, super::transcription::PREF).and_then(|v| Choice::parse(&v)).unwrap_or_default();
    (shared, false)
}

// ---- keys, hosts and default models ------------------------------------------

/// A cloud provider's key, never returned to a client: Gemini shares
/// Dictate's (your own key from Settings, else GOOGLE_API_KEY); OpenAI and
/// ElevenLabs read server.env, else the process env.
pub(crate) fn cloud_key(conn: &rusqlite::Connection, p: Provider) -> Option<String> {
    // Tests never read a real OpenAI or ElevenLabs key: one in this machine's
    // server.env would send a test's audio to a billed API.
    #[cfg(test)]
    match tests::KEY_OVERRIDE.lock().expect("key override").as_ref() {
        Some(m) => return m.get(&p).cloned().filter(|k| !k.is_empty()),
        None if matches!(p, Provider::OpenAI | Provider::ElevenLabs) => return None,
        None => {}
    }
    match p {
        Provider::Local => None,
        Provider::Gemini => Some(super::transcription::gemini_key(conn).0).filter(|k| !k.is_empty()),
        _ => super::settings::effective_env(&crate::config::amux_home(), p.key_env())
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty()),
    }
}

/// Where a provider's API lives. `AMUX_OPENAI_BASE`, `AMUX_ELEVENLABS_BASE`
/// and `AMUX_GEMINI_BASE` point it at a stand-in (the e2e suite's stub).
pub(crate) fn base(p: Provider) -> String {
    #[cfg(test)]
    if let Some(b) = tests::BASE_OVERRIDE.lock().expect("base override").as_ref().and_then(|m| m.get(&p).cloned()) {
        return b;
    }
    let (env, dflt) = match p {
        Provider::OpenAI => ("AMUX_OPENAI_BASE", "https://api.openai.com/v1"),
        Provider::ElevenLabs => ("AMUX_ELEVENLABS_BASE", "https://api.elevenlabs.io"),
        Provider::Gemini => ("AMUX_GEMINI_BASE", "https://generativelanguage.googleapis.com"),
        Provider::Local => return String::new(),
    };
    std::env::var(env)
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| dflt.to_string())
}

/// OpenAI's recommended file model, as Dictate's OpenAI engine uses it.
pub(crate) const OPENAI_DEFAULT: &str = "gpt-transcribe";
/// ElevenLabs' Scribe, used when its model list has not been read.
pub(crate) const ELEVENLABS_DEFAULT: &str = "scribe_v1";

/// A provider's default model: OpenAI's `AMUX_DICTATION_OPENAI_MODEL` or
/// gpt-transcribe; ElevenLabs' newest plain `scribe_vN` from its last model
/// list; Gemini's configured dictation model.
pub(crate) fn default_model(p: Provider) -> String {
    match p {
        Provider::Local => String::new(),
        Provider::OpenAI => std::env::var("AMUX_DICTATION_OPENAI_MODEL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| OPENAI_DEFAULT.into()),
        Provider::ElevenLabs => cached_models(Provider::ElevenLabs)
            .and_then(|m| newest_scribe(&m))
            .unwrap_or_else(|| ELEVENLABS_DEFAULT.into()),
        Provider::Gemini => super::dictation::dictation_model(),
    }
}

/// The newest `scribe_vN` with no suffix (experimental and medical models are
/// offered, never defaulted to).
pub(crate) fn newest_scribe(models: &[String]) -> Option<String> {
    models
        .iter()
        .filter_map(|m| m.strip_prefix("scribe_v").and_then(|n| n.parse::<u32>().ok()).map(|n| (n, m)))
        .max_by_key(|(n, _)| *n)
        .map(|(_, m)| m.clone())
}

// ---- errors in words -----------------------------------------------------------

/// Why a provider could not transcribe: a short `code` for tests and logs, and
/// `why`, one sentence a person can act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Failure {
    pub code: &'static str,
    pub why: String,
}

/// A provider's error in the words Converse uses for the same failures (fix
/// 96c3aaf21): out of credits, a refused key, a rate limit, no access to the
/// model. Anything else keeps the provider's own message, scrubbed.
pub(crate) fn readable(p: Provider, model: &str, status: u16, code: &str, msg: &str) -> Failure {
    let lc = format!("{code} {msg}").to_ascii_lowercase();
    let label = p.label();
    let f = |code: &'static str, why: String| Failure { code, why };
    if lc.contains("insufficient_quota")
        || lc.contains("quota_exceeded")
        || lc.contains("credit")
        || lc.contains("billing")
        || lc.contains("exceeded your current quota")
    {
        return f("out_of_credits", format!("the {label} account is out of credits"));
    }
    if status == 401
        || lc.contains("invalid_api_key")
        || lc.contains("api_key_invalid")
        || lc.contains("api key not valid")
        || lc.contains("incorrect api key")
        || lc.contains("unauthorized")
    {
        return f("bad_key", format!("{label} refused the API key ({})", p.key_env()));
    }
    if status == 429 || lc.contains("rate_limit") || lc.contains("rate limit") || lc.contains("resource_exhausted") {
        return f("rate_limited", format!("{label} is rate limiting this key"));
    }
    if status == 404
        || lc.contains("model_not_found")
        || lc.contains("invalid_model")
        || lc.contains("unsupported_model")
        || (lc.contains("model") && (lc.contains("does not exist") || lc.contains("not found") || lc.contains("access")))
    {
        return f("no_model_access", format!("{label} says this account cannot use the model {model}"));
    }
    if status == 403 || lc.contains("permission_denied") {
        return f("bad_key", format!("{label} refused the API key ({}) for this request", p.key_env()));
    }
    let msg: String = msg.chars().take(200).collect();
    f("error", format!("{label} answered {status}: {}", if msg.trim().is_empty() { "no reason given" } else { msg.trim() }))
}

/// Removes anything key-shaped from text that may reach a log or a client:
/// the key itself, `sk-` words, and a `key=` query value (Gemini's URL).
pub(crate) fn scrub(s: &str, key: &str) -> String {
    let s = if key.len() >= 6 { s.replace(key, "[key]") } else { s.to_string() };
    s.split(' ')
        .map(|w| {
            if w.starts_with("sk-") {
                return "[key]".to_string();
            }
            if let Some(i) = w.find("key=") {
                let (head, tail) = w.split_at(i + 4);
                let end = tail.find(['&', ')']).unwrap_or(tail.len());
                return format!("{head}[key]{}", &tail[end..]);
            }
            w.to_string()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---- outcomes seen -------------------------------------------------------------

/// How long a refused key or an empty account keeps a provider at the back of
/// the line. After that it is tried again, so a top-up is noticed.
const BLOCK_FOR_MS: i64 = 30 * 60 * 1000;

/// The last answer each provider gave a transcription: (unix ms, failure).
static LAST: Mutex<Vec<(Provider, i64, Option<Failure>)>> = Mutex::new(Vec::new());

pub(crate) fn note(p: Provider, outcome: Option<&Failure>) {
    let mut l = LAST.lock().unwrap_or_else(|e| e.into_inner());
    l.retain(|(q, _, _)| *q != p);
    l.push((p, chrono::Utc::now().timestamp_millis(), outcome.cloned()));
}

/// A provider's key changed: what the old one answered no longer counts.
pub(crate) fn forget(p: Provider) {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).retain(|(q, _, _)| *q != p);
    if let Some(m) = PROBES.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        m.remove(&p);
    }
}

/// The failure that keeps `p` out of first place right now: out of credits or
/// a refused key, seen in the last half hour with no success since.
pub(crate) fn recent_block(p: Provider) -> Option<Failure> {
    let now = chrono::Utc::now().timestamp_millis();
    let l = LAST.lock().unwrap_or_else(|e| e.into_inner());
    l.iter()
        .find(|(q, _, _)| *q == p)
        .and_then(|(_, at, f)| f.clone().filter(|f| matches!(f.code, "out_of_credits" | "bad_key") && now - at < BLOCK_FOR_MS))
}

fn last_json(p: Provider) -> Value {
    let l = LAST.lock().unwrap_or_else(|e| e.into_inner());
    match l.iter().find(|(q, _, _)| *q == p) {
        Some((_, at, None)) => json!({"measured": true, "at": at, "ok": true}),
        Some((_, at, Some(f))) => json!({"measured": true, "at": at, "ok": false, "code": f.code, "error": f.why}),
        None => json!({"measured": false}),
    }
}

// ---- the calls -----------------------------------------------------------------

/// One cloud engine, ready to call.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Cloud {
    pub provider: Provider,
    pub model: String,
    pub key: String,
    pub base: String,
}

/// The key never reaches a `{:?}`.
impl std::fmt::Debug for Cloud {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cloud").field("provider", &self.provider).field("model", &self.model).field("base", &self.base).finish_non_exhaustive()
    }
}

/// A filename the provider reads the container from: both go by extension.
pub(crate) fn filename(mime: &str) -> &'static str {
    let m = mime.to_ascii_lowercase();
    if m.contains("webm") {
        "audio.webm"
    } else if m.contains("ogg") || m.contains("opus") {
        "audio.ogg"
    } else if m.contains("wav") || m.contains("wave") {
        "audio.wav"
    } else if m.contains("mpeg") || m.contains("mp3") {
        "audio.mp3"
    } else if m.contains("flac") {
        "audio.flac"
    } else if m.contains("aac") || m.contains("m4a") || m.contains("mp4") {
        "audio.m4a"
    } else if m.contains("aiff") {
        "audio.aiff"
    } else {
        "audio.webm"
    }
}

/// A multipart/form-data body, built by hand: the workspace's reqwest has no
/// multipart feature.
pub(crate) fn multipart(boundary: &str, fields: &[(&str, &str)], mime: &str, audio: &[u8]) -> Vec<u8> {
    let mut b: Vec<u8> = Vec::with_capacity(audio.len() + 1024);
    for (name, value) in fields {
        b.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    }
    let ctype = mime.split(';').next().map(str::trim).filter(|m| !m.is_empty()).unwrap_or("application/octet-stream");
    b.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\nContent-Type: {ctype}\r\n\r\n",
            filename(mime)
        )
        .as_bytes(),
    );
    b.extend_from_slice(audio);
    b.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    b
}

fn boundary() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    format!("amuxstt{:016x}", h.finish())
}

/// The provider's error code and message from its JSON error body.
fn error_parts(v: &Value) -> (String, String) {
    let e = &v["error"];
    if e.is_object() {
        let code = e["code"].as_str().map(String::from).or_else(|| e["status"].as_str().map(String::from)).or_else(|| e["type"].as_str().map(String::from));
        let code = code.or_else(|| e["code"].as_i64().map(|n| n.to_string())).unwrap_or_default();
        let status = e["status"].as_str().unwrap_or("");
        let reason = e["details"][0]["reason"].as_str().unwrap_or("");
        return (format!("{code} {status} {reason}").trim().to_string(), e["message"].as_str().unwrap_or("").to_string());
    }
    let d = &v["detail"];
    if d.is_object() {
        let code = format!("{} {}", d["status"].as_str().unwrap_or(""), d["code"].as_str().unwrap_or(""));
        return (code.trim().to_string(), d["message"].as_str().unwrap_or("").to_string());
    }
    (String::new(), d.as_str().or(e.as_str()).unwrap_or("").to_string())
}

/// Transcribe `audio` with one cloud engine. `Ok("")` is audio with no speech.
pub(crate) async fn transcribe(c: &Cloud, mime: &str, audio: &[u8], prompt: &str, timeout_s: u64) -> Result<String, Failure> {
    if audio.is_empty() {
        return Err(Failure { code: "no_audio", why: "no audio".into() });
    }
    let label = c.provider.label();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_s.max(1)))
        .build()
        .map_err(|e| Failure { code: "error", why: e.to_string() })?;
    let req = match c.provider {
        Provider::Local => return Err(Failure { code: "error", why: "the local engine is not a cloud engine".into() }),
        Provider::OpenAI => {
            let b = boundary();
            let mut fields = vec![("model", c.model.as_str()), ("response_format", "json")];
            if !prompt.trim().is_empty() {
                fields.push(("prompt", prompt.trim()));
            }
            client
                .post(format!("{}/audio/transcriptions", c.base))
                .bearer_auth(&c.key)
                .header("Content-Type", format!("multipart/form-data; boundary={b}"))
                .body(multipart(&b, &fields, mime, audio))
        }
        Provider::ElevenLabs => {
            let b = boundary();
            let fields = [("model_id", c.model.as_str()), ("tag_audio_events", "false")];
            client
                .post(format!("{}/v1/speech-to-text", c.base))
                .header("xi-api-key", &c.key)
                .header("Content-Type", format!("multipart/form-data; boundary={b}"))
                .body(multipart(&b, &fields, mime, audio))
        }
        Provider::Gemini => {
            use base64::Engine as _;
            let mime = mime.split(';').next().unwrap_or(mime).trim();
            let mut text = String::from(
                "Transcribe this audio verbatim, in the language spoken. Output only the transcript. If nobody speaks, output nothing.",
            );
            if !prompt.trim().is_empty() {
                text.push('\n');
                text.push_str(prompt.trim());
            }
            let body = json!({"contents": [{"parts": [
                {"text": text},
                {"inline_data": {"mime_type": mime, "data": base64::engine::general_purpose::STANDARD.encode(audio)}},
            ]}]});
            client
                .post(format!("{}/v1beta/models/{}:generateContent", c.base, c.model))
                .header("x-goog-api-key", &c.key)
                .json(&body)
        }
    };
    let r = req.send().await.map_err(|e| {
        if e.is_timeout() {
            Failure { code: "timeout", why: format!("{label} did not answer within {timeout_s}s") }
        } else {
            Failure { code: "unreachable", why: format!("{label} could not be reached: {}", scrub(&e.to_string(), &c.key)) }
        }
    })?;
    let status = r.status().as_u16();
    let raw = r.bytes().await.unwrap_or_default();
    let v: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| json!({"error": {"message": String::from_utf8_lossy(&raw[..raw.len().min(300)]).to_string()}}));
    if !(200..300).contains(&status) {
        let (code, msg) = error_parts(&v);
        let mut f = readable(c.provider, &c.model, status, &code, &scrub(&msg, &c.key));
        f.why = scrub(&f.why, &c.key);
        return Err(f);
    }
    let text = match c.provider {
        Provider::Gemini => v["candidates"][0]["content"]["parts"]
            .as_array()
            .map(|ps| ps.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(""))
            .unwrap_or_default(),
        _ => v["text"].as_str().unwrap_or("").to_string(),
    };
    Ok(text.trim().to_string())
}

// ---- the chain -----------------------------------------------------------------

/// The cloud engines a use tries, in order, from its setting and which keys
/// are set. `has_key(p)` says whether `p` can be called; `blocked(p)` whether
/// it failed for credits or its key in the last half hour, which sends it to
/// the back of the line (tried last, so a top-up is noticed).
///
/// - Local only: no cloud engine at all; nothing leaves the server.
/// - A cloud engine chosen: that one, then every other one with a key.
/// - Automatic: every cloud engine with a key, in [`Provider::CLOUD`] order.
///   (Automatic tries the local engine before any of these; that is the
///   caller's, since each caller has its own local engine.)
pub(crate) fn order(choice: &Choice, has_key: impl Fn(Provider) -> bool, blocked: impl Fn(Provider) -> bool) -> Vec<Provider> {
    let mut out: Vec<Provider> = match choice.provider {
        Some(Provider::Local) => return vec![],
        Some(p) => std::iter::once(p).chain(Provider::CLOUD.into_iter().filter(|q| *q != p)).collect(),
        None => Provider::CLOUD.to_vec(),
    };
    out.retain(|p| has_key(*p));
    let (ok, late): (Vec<Provider>, Vec<Provider>) = out.into_iter().partition(|p| !blocked(*p));
    ok.into_iter().chain(late).collect()
}

/// The ready-to-call cloud engines for a use, in order (see [`order`]).
pub(crate) fn cloud_chain(conn: &rusqlite::Connection, u: Use) -> Vec<Cloud> {
    let (c, _) = choice(conn, u);
    let keys: HashMap<Provider, String> =
        Provider::CLOUD.into_iter().filter_map(|p| cloud_key(conn, p).map(|k| (p, k))).collect();
    order(&c, |p| keys.contains_key(&p), |p| recent_block(p).is_some())
        .into_iter()
        .map(|p| Cloud {
            provider: p,
            model: if c.provider == Some(p) && !c.model.is_empty() { c.model.clone() } else { default_model(p) },
            key: keys[&p].clone(),
            base: base(p),
        })
        .collect()
}

/// What a chain heard, and which engines it passed over on the way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Heard {
    pub text: String,
    pub provider: Provider,
    pub model: String,
    /// (engine, model, why) for each engine that failed before this one.
    pub fallback: Vec<(Provider, String, String)>,
}

impl Heard {
    /// The take's own record of the fallback, for the response or sidecar.
    pub(crate) fn fallback_json(&self) -> Value {
        json!(self.fallback.iter().map(|(p, m, why)| json!({"engine": p.id(), "model": m, "why": why})).collect::<Vec<_>>())
    }
    /// One sentence for a person: "ElevenLabs transcribed this because the
    /// OpenAI account is out of credits."
    pub(crate) fn note(&self) -> Option<String> {
        if self.fallback.is_empty() {
            return None;
        }
        let whys: Vec<String> = self.fallback.iter().map(|(_, _, w)| w.clone()).collect();
        Some(format!("{} transcribed this because {}.", self.provider.label(), whys.join(", and ")))
    }
}

/// Send `audio` down the chain until one engine answers. Every engine's
/// outcome is remembered for the catalog, and one verdict is logged.
pub(crate) async fn transcribe_chain(u: Use, chain: &[Cloud], mime: &str, audio: &[u8], prompt: &str, timeout_s: u64) -> Result<Heard, String> {
    let t0 = Instant::now();
    let mut fallback: Vec<(Provider, String, String)> = Vec::new();
    for c in chain {
        match transcribe(c, mime, audio, prompt, timeout_s).await {
            Ok(text) => {
                note(c.provider, None);
                let fb: Vec<String> = fallback.iter().map(|(p, _, w)| format!("{}: {w}", p.id())).collect();
                tracing::info!(
                    use_ = u.id(), engine = c.provider.id(), model = %c.model, fallback = %fb.join("; "),
                    n_fallback = fallback.len(), words = text.split_whitespace().count(), bytes = audio.len(),
                    ms = t0.elapsed().as_millis() as u64, outcome = "ok",
                    measured = true, n_considered = chain.len(), verdict = "stt_transcribed",
                    "[stt] transcribed"
                );
                return Ok(Heard { text, provider: c.provider, model: c.model.clone(), fallback });
            }
            Err(f) if f.code == "no_audio" => return Err(f.why),
            Err(f) => {
                note(c.provider, Some(&f));
                tracing::warn!(use_ = u.id(), engine = c.provider.id(), model = %c.model, code = f.code, error = %f.why,
                    measured = true, n_considered = 1, verdict = "stt_engine_failed",
                    "[stt] an engine failed; trying the next one");
                fallback.push((c.provider, c.model.clone(), f.why));
            }
        }
    }
    let fb: Vec<String> = fallback.iter().map(|(p, _, w)| format!("{}: {w}", p.id())).collect();
    let why = if chain.is_empty() {
        format!("no cloud transcription engine has a key; add one in {}", super::transcription::SETTING)
    } else {
        format!("every engine failed: {}", fallback.iter().map(|(_, _, w)| w.as_str()).collect::<Vec<_>>().join("; "))
    };
    tracing::warn!(use_ = u.id(), engine = "none", fallback = %fb.join("; "), n_fallback = fallback.len(),
        outcome = "failed", measured = true, n_considered = chain.len(), verdict = "stt_failed", "[stt] {why}");
    Err(why)
}

// ---- the catalog ---------------------------------------------------------------

const PROBE_TTL: Duration = Duration::from_secs(600);
const PROBE_FAIL_TTL: Duration = Duration::from_secs(120);

struct Probe {
    at: Instant,
    key_fp: u64,
    result: Result<Vec<String>, Failure>,
}

static PROBES: Mutex<Option<HashMap<Provider, Probe>>> = Mutex::new(None);

fn fingerprint(key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    h.finish()
}

fn cached_models(p: Provider) -> Option<Vec<String>> {
    PROBES.lock().ok()?.as_ref()?.get(&p).and_then(|pr| pr.result.clone().ok())
}

/// The order OpenAI's file models are offered in; the rest follow.
const OPENAI_PREFERRED: [&str; 4] = ["gpt-transcribe", "gpt-4o-transcribe", "gpt-4o-mini-transcribe", "whisper-1"];

/// OpenAI's speech-to-text models from its model list: the ones the
/// transcriptions endpoint takes, without realtime, live, diarizing or dated
/// snapshot ids.
pub(crate) fn openai_stt_models(ids: &[String]) -> Vec<String> {
    let snapshot = |m: &str| m.rsplit('-').next().is_some_and(|t| t.len() == 2 && t.chars().all(|c| c.is_ascii_digit()))
        && m.matches('-').count() >= 3
        && m.split('-').rev().take(3).all(|t| t.chars().all(|c| c.is_ascii_digit()));
    let mut out: Vec<String> = ids
        .iter()
        .filter(|m| (m.contains("transcribe") || m.starts_with("whisper")) && !m.contains("realtime") && !m.contains("live") && !m.contains("diarize"))
        .filter(|m| !snapshot(m))
        .cloned()
        .collect();
    out.sort_by_key(|m| (OPENAI_PREFERRED.iter().position(|p| p == m).unwrap_or(99), m.clone()));
    out.dedup();
    out
}

/// The model ids in ElevenLabs' refusal of an unknown model:
/// "... Available models: 'scribe_v1', 'scribe_v2'".
pub(crate) fn elevenlabs_models_from_refusal(msg: &str) -> Vec<String> {
    let Some((_, list)) = msg.split_once("vailable models:") else { return vec![] };
    list.split(',').map(|s| s.trim().trim_matches(|c| c == '\'' || c == '"' || c == '.').to_string()).filter(|s| !s.is_empty() && !s.contains(' ')).collect()
}

/// Ask a provider which speech-to-text models this key can use, with a call
/// that costs nothing.
pub(crate) async fn probe(p: Provider, key: &str, base: &str) -> Result<Vec<String>, Failure> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(8)).build().map_err(|e| Failure { code: "error", why: e.to_string() })?;
    let label = p.label();
    let req = match p {
        Provider::Local => return Ok(vec![]),
        Provider::OpenAI => client.get(format!("{base}/models")).bearer_auth(key),
        Provider::ElevenLabs => {
            let b = boundary();
            let body = format!("--{b}\r\nContent-Disposition: form-data; name=\"model_id\"\r\n\r\namux_model_list_probe\r\n--{b}--\r\n");
            client
                .post(format!("{base}/v1/speech-to-text"))
                .header("xi-api-key", key)
                .header("Content-Type", format!("multipart/form-data; boundary={b}"))
                .body(body)
        }
        Provider::Gemini => client.get(format!("{base}/v1beta/models/{}", super::dictation::dictation_model())).header("x-goog-api-key", key),
    };
    let r = req.send().await.map_err(|e| Failure {
        code: if e.is_timeout() { "timeout" } else { "unreachable" },
        why: format!("{label} could not be reached: {}", scrub(&e.to_string(), key)),
    })?;
    let status = r.status().as_u16();
    let v: Value = r.json().await.unwrap_or_else(|_| json!({}));
    let (code, msg) = error_parts(&v);
    match p {
        Provider::OpenAI if (200..300).contains(&status) => {
            let ids: Vec<String> = v["data"].as_array().map(|a| a.iter().filter_map(|m| m["id"].as_str().map(String::from)).collect()).unwrap_or_default();
            let models = openai_stt_models(&ids);
            if models.is_empty() {
                Err(Failure { code: "no_model_access", why: "OpenAI lists no speech-to-text model for this key".into() })
            } else {
                Ok(models)
            }
        }
        Provider::Gemini if (200..300).contains(&status) => Ok(vec![super::dictation::dictation_model()]),
        // A refusal that names the models is the answer we asked for.
        Provider::ElevenLabs if status != 401 && status != 403 && !elevenlabs_models_from_refusal(&msg).is_empty() => {
            Ok(elevenlabs_models_from_refusal(&msg))
        }
        _ => Err(readable(p, &default_model(p), status, &code, &scrub(&msg, key))),
    }
}

/// `probe`, cached: ten minutes for an answer, two for a failure. A changed
/// key is probed again at once.
pub(crate) async fn probe_cached(p: Provider, key: &str) -> (Result<Vec<String>, Failure>, bool) {
    let fp = fingerprint(key);
    if let Some(hit) = PROBES.lock().ok().and_then(|g| {
        g.as_ref().and_then(|m| m.get(&p)).filter(|pr| {
            pr.key_fp == fp && pr.at.elapsed() < if pr.result.is_ok() { PROBE_TTL } else { PROBE_FAIL_TTL }
        }).map(|pr| pr.result.clone())
    }) {
        return (hit, true);
    }
    let result = probe(p, key, &base(p)).await;
    if let Ok(mut g) = PROBES.lock() {
        g.get_or_insert_with(HashMap::new).insert(p, Probe { at: Instant::now(), key_fp: fp, result: result.clone() });
    }
    (result, false)
}

/// The local engines, per use: Dictate's (and Converse's) warm Whisper worker,
/// Recordings' whisper.cpp. `Ok(model)` or why there is none.
pub(crate) struct LocalEngines {
    pub dictate: Result<String, String>,
    pub recordings: Result<String, String>,
}

/// Every provider with its speech-to-text models, each available or not and
/// why, for Settings > Connect > Transcription.
pub(crate) async fn catalog(keys: &HashMap<Provider, String>, local: &LocalEngines) -> Value {
    let mut out = Vec::new();
    for p in Provider::ALL {
        if p == Provider::Local {
            let mut models: Vec<Value> = Vec::new();
            match &local.dictate {
                Ok(m) => models.push(json!({"id": m, "available": true, "uses": ["dictate", "converse"]})),
                Err(w) => models.push(json!({"id": "whisper", "available": false, "reason": w, "uses": ["dictate", "converse"]})),
            }
            match &local.recordings {
                Ok(m) => models.push(json!({"id": m, "available": true, "uses": ["recordings"]})),
                Err(w) => models.push(json!({"id": "whisper.cpp", "available": false, "reason": w, "uses": ["recordings"]})),
            }
            let any = local.dictate.is_ok() || local.recordings.is_ok();
            out.push(json!({"id": "local", "label": p.label(), "configured": any, "available": any,
                "reason": if any { Value::Null } else { json!("no local engine on this server") },
                "checked": "local", "models": models}));
            continue;
        }
        let Some(key) = keys.get(&p) else {
            out.push(json!({"id": p.id(), "label": p.label(), "configured": false, "available": false, "key_env": p.key_env(),
                "reason": format!("no key: set {} in ~/.amux/server.env", p.key_env()), "checked": "none", "models": [],
                "last": last_json(p)}));
            continue;
        };
        let (probed, cached) = probe_cached(p, key).await;
        let block = recent_block(p);
        let dflt = default_model(p);
        let (available, reason, models) = match (&probed, &block) {
            (Err(f), _) => (false, Some(f.why.clone()), vec![]),
            (Ok(_), Some(b)) => (false, Some(format!("{} (seen in the last half hour; tried again after that)", b.why)), probed.clone().unwrap_or_default()),
            (Ok(m), None) => (true, None, m.clone()),
        };
        let models: Vec<Value> = models
            .iter()
            .map(|m| json!({"id": m, "available": available, "default": *m == dflt}))
            .collect();
        out.push(json!({"id": p.id(), "label": p.label(), "configured": true, "available": available, "key_env": p.key_env(),
            "reason": reason, "checked": if cached { "cached" } else { "live" }, "default_model": dflt, "models": models,
            "last": last_json(p)}));
    }
    Value::Array(out)
}

/// The realtime voice engines Converse could run on besides OpenAI's, with an
/// honest answer about each.
pub(crate) fn realtime_alternatives(keys: &HashMap<Provider, String>) -> Vec<Value> {
    vec![
        json!({"id": "gemini-live", "label": "Gemini Live", "available": false, "realtime": true,
            "reason": format!("not built yet{}", if keys.contains_key(&Provider::Gemini) { " (a Gemini key is set, so it could be)" } else { "" })}),
        json!({"id": "elevenlabs-agent", "label": "ElevenLabs Conversational AI", "available": false, "realtime": true,
            "reason": format!("not built yet{}", if keys.contains_key(&Provider::ElevenLabs) { " (an ElevenLabs key is set, so it could be)" } else { "" })}),
    ]
}

// ---- the setting, over HTTP ----------------------------------------------------

/// Every cloud key that is set, read once.
pub(crate) fn keys(conn: &rusqlite::Connection) -> HashMap<Provider, String> {
    Provider::CLOUD.into_iter().filter_map(|p| cloud_key(conn, p).map(|k| (p, k))).collect()
}

/// What one use is set to and what it will run, for the Settings section:
/// the engine a take goes to first and the ones it falls back to.
pub(crate) fn use_json(u: Use, c: &Choice, own: bool, chain: &[Cloud], local: &Result<String, String>) -> Value {
    let local_first = match c.provider {
        Some(Provider::Local) => true,
        None => local.is_ok(),
        Some(_) => false,
    };
    let mut steps: Vec<Value> = Vec::new();
    if let (true, Ok(m)) = (local_first, local) {
        steps.push(json!({"engine": "local", "model": m}));
    }
    steps.extend(chain.iter().map(|cl| json!({"engine": cl.provider.id(), "model": cl.model})));
    // An explicit cloud choice still falls back to the local engine.
    if !local_first && c.provider.is_some() {
        if let Ok(m) = local {
            steps.push(json!({"engine": "local", "model": m}));
        }
    }
    let chosen_missing = match c.provider {
        Some(Provider::Local) => local.as_ref().err().map(|w| format!("Local model is chosen and this server has none ({w})")),
        Some(p) => (!chain.iter().any(|cl| cl.provider == p)).then(|| {
            recent_block(p).map(|f| f.why).unwrap_or_else(|| format!("{} is chosen and {} is not set", p.label(), p.key_env()))
        }),
        None => None,
    };
    json!({
        "use": u.id(),
        "choice": c.value(),
        "own": own,
        "provider": c.provider.map(|p| p.id()).unwrap_or("auto"),
        "model": c.model,
        "first": steps.first().cloned().unwrap_or(Value::Null),
        "chain": steps,
        "available": !steps.is_empty(),
        "chosen_unavailable": chosen_missing,
        "why_unavailable": if steps.is_empty() {
            json!(format!("no engine can transcribe for {}: add a key or install a local engine in {}", u.id(), super::transcription::SETTING))
        } else { Value::Null },
    })
}

/// The `providers`, `uses` and `realtime` fields of GET /api/transcription.
pub(crate) async fn status_fields(state: &super::AppState, local: LocalEngines) -> anyhow::Result<(Value, Value, Value)> {
    let store = state.store.clone();
    let (keys, choices, chains) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = store.read()?;
        let choices: Vec<(Use, Choice, bool)> = Use::ALL.into_iter().map(|u| { let (c, own) = choice(&conn, u); (u, c, own) }).collect();
        let chains: Vec<Vec<Cloud>> = Use::ALL.into_iter().map(|u| cloud_chain(&conn, u)).collect();
        Ok((keys(&conn), choices, chains))
    })
    .await??;
    let providers = catalog(&keys, &local).await;
    let mut uses = serde_json::Map::new();
    for ((u, c, own), chain) in choices.iter().zip(chains.iter()) {
        let l = if *u == Use::Recordings { &local.recordings } else { &local.dictate };
        uses.insert(u.id().into(), use_json(*u, c, *own, chain, l));
    }
    Ok((providers, Value::Object(uses), json!(realtime_alternatives(&keys))))
}

/// POST /api/transcription with `use`: set one use's provider and model.
/// `{"use": "dictate", "provider": "elevenlabs", "model": "scribe_v2"}`, or
/// `"provider": "auto"`. A model the provider's live list does not offer is
/// refused with the list.
pub(crate) async fn set_use(state: &super::AppState, v: &Value) -> Result<(), (axum::http::StatusCode, String)> {
    use axum::http::StatusCode;
    let u = v["use"].as_str().and_then(Use::parse).ok_or((StatusCode::BAD_REQUEST, "use must be dictate, recordings or converse".to_string()))?;
    let raw = match (v["provider"].as_str(), v["model"].as_str()) {
        (Some(p), Some(m)) if !m.trim().is_empty() => format!("{p}:{m}"),
        (Some(p), _) => p.to_string(),
        (None, _) => v["choice"].as_str().unwrap_or("auto").to_string(),
    };
    let c = Choice::parse(&raw).ok_or((StatusCode::BAD_REQUEST, format!("unknown provider in {raw:?}: use auto, local, openai, elevenlabs or gemini")))?;
    if let (Some(p), false) = (c.provider, c.model.is_empty()) {
        if let Some(offered) = cached_models(p) {
            if !offered.contains(&c.model) {
                return Err((StatusCode::BAD_REQUEST, format!("{} does not offer {} to this key; it offers {}", p.label(), c.model, offered.join(", "))));
            }
        }
    }
    let key = u.pref_key();
    let value = c.value();
    let (k2, v2) = (key.clone(), value.clone());
    state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO prefs (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=?2",
                rusqlite::params![k2, v2],
            )?;
            Ok(crate::db::WriteOutcome {
                applied: true,
                events: vec![crate::db::PendingEvent {
                    entity_type: amux_core::revision::EntityType::Other("pref".into()),
                    entity_id: k2.clone(),
                    mutation: amux_core::revision::MutationKind::Updated,
                    payload: None,
                }],
            })
        })
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    tracing::info!(use_ = u.id(), choice = %value, measured = true, n_considered = 1, verdict = "transcription_use_set",
        "transcription engine for one use changed");
    Ok(())
}

pub fn routes() -> axum::Router<super::AppState> {
    axum::Router::new().route(
        "/api/transcription/transcribe",
        axum::routing::post(transcribe_handler).layer(axum::extract::DefaultBodyLimit::max(MAX_UPLOAD)),
    )
}

/// The largest audio one request takes: OpenAI's file cap.
const MAX_UPLOAD: usize = 25 * 1024 * 1024;

#[derive(serde::Deserialize, Default)]
pub struct TranscribeQuery {
    #[serde(default, rename = "use")]
    use_: Option<String>,
    #[serde(default)]
    mime: Option<String>,
}

/// POST /api/transcription/transcribe?use=converse: the audio body through
/// that use's engines (Converse's speech to text when it does not run on
/// OpenAI's realtime voice). Answers `{text, engine, model, fallback, note}`.
async fn transcribe_handler(
    axum::extract::State(state): axum::extract::State<super::AppState>,
    axum::extract::Query(q): axum::extract::Query<TranscribeQuery>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let refuse = |st: StatusCode, msg: String| (st, axum::Json(json!({"error": msg}))).into_response();
    let Some(u) = Use::parse(q.use_.as_deref().unwrap_or("converse")) else {
        return refuse(StatusCode::BAD_REQUEST, "use must be dictate, recordings or converse".into());
    };
    if body.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "no audio in the request body".into());
    }
    let mime = q
        .mime
        .or_else(|| headers.get("content-type").and_then(|v| v.to_str().ok()).map(String::from))
        .unwrap_or_else(|| "audio/webm".into());
    let store = state.store.clone();
    let read = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = store.read()?;
        Ok((choice(&conn, u).0, cloud_chain(&conn, u), super::dictation::dictation_vocab(&conn)))
    })
    .await;
    let (c, chain, vocab) = match read {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    // The local engine first when it is chosen, or Automatic and present.
    let mut fallback: Vec<Value> = Vec::new();
    let want_local = match c.provider {
        Some(Provider::Local) => true,
        None => super::dictation::local_status().await.is_ok(),
        Some(_) => false,
    };
    if want_local {
        match super::dictation::local_clip(&state, &body, &mime).await {
            Ok((text, engine)) => {
                tracing::info!(use_ = u.id(), engine, model = "", fallback = "", outcome = "ok", measured = true, n_considered = 1,
                    verdict = "stt_transcribed", "[stt] transcribed locally");
                return axum::Json(json!({"text": text, "engine": "local", "model": engine, "fallback": [], "note": null})).into_response();
            }
            Err(why) if c.provider == Some(Provider::Local) => return refuse(StatusCode::SERVICE_UNAVAILABLE, why),
            Err(why) => fallback.push(json!({"engine": "local", "model": "", "why": why})),
        }
    }
    let prompt = if vocab.is_empty() { String::new() } else { vocab };
    match transcribe_chain(u, &chain, &mime, &body, &prompt, 60 + (body.len() as u64 >> 16)).await {
        Ok(h) => {
            let mut fb = fallback;
            if let Value::Array(a) = h.fallback_json() {
                fb.extend(a);
            }
            axum::Json(json!({"text": h.text, "engine": h.provider.id(), "model": h.model, "fallback": fb, "note": h.note()})).into_response()
        }
        Err(why) => refuse(StatusCode::SERVICE_UNAVAILABLE, why),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::Router;
    use std::sync::Arc;

    pub(crate) static KEY_OVERRIDE: Mutex<Option<HashMap<Provider, String>>> = Mutex::new(None);
    pub(crate) static BASE_OVERRIDE: Mutex<Option<HashMap<Provider, String>>> = Mutex::new(None);

    #[derive(Clone, Debug)]
    pub(crate) struct Seen {
        pub path: String,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    /// A stand-in provider: answers every request with `status` and `body`,
    /// and records what it was sent.
    pub(crate) async fn stub(status: StatusCode, body: &'static str) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let log: Arc<Mutex<Vec<Seen>>> = Arc::new(Mutex::new(Vec::new()));
        let log_c = log.clone();
        let app = Router::new().fallback(move |req: axum::extract::Request| {
            let log = log_c.clone();
            async move {
                let path = req.uri().path_and_query().map(|p| p.to_string()).unwrap_or_default();
                let headers = req.headers().iter().map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string())).collect();
                let sent = axum::body::to_bytes(req.into_body(), 1 << 24).await.unwrap_or_default().to_vec();
                log.lock().unwrap().push(Seen { path, headers, body: sent });
                (status, [("content-type", "application/json")], body)
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        (format!("http://{addr}"), log)
    }

    /// Tests that read or write the remembered outcomes take this, so one
    /// test's failure memory never reorders another's chain.
    pub(crate) static LAST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn cloud(p: Provider, base: &str, model: &str) -> Cloud {
        Cloud { provider: p, model: model.into(), key: "k-secret-123456".into(), base: base.into() }
    }

    fn header<'a>(s: &'a Seen, k: &str) -> &'a str {
        s.headers.iter().find(|(h, _)| h == k).map(|(_, v)| v.as_str()).unwrap_or("")
    }

    const OPENAI_QUOTA: &str = r#"{"error": {"message": "You exceeded your current quota, please check your plan and billing details.", "type": "insufficient_quota", "code": "insufficient_quota"}}"#;
    const OPENAI_BADKEY: &str = r#"{"error": {"message": "Incorrect API key provided: k-secr*****3456.", "type": "invalid_request_error", "code": "invalid_api_key"}}"#;
    const ELEVEN_QUOTA: &str = r#"{"detail": {"status": "quota_exceeded", "message": "This request exceeds your quota of 10000."}}"#;
    const ELEVEN_BADKEY: &str = r#"{"detail": {"status": "invalid_api_key", "message": "Invalid API key"}}"#;
    const GEMINI_QUOTA: &str = r#"{"error": {"code": 429, "status": "RESOURCE_EXHAUSTED", "message": "You exceeded your current quota. Please check your plan and billing details."}}"#;
    const GEMINI_BADKEY: &str = r#"{"error": {"code": 400, "status": "INVALID_ARGUMENT", "message": "API key not valid. Please pass a valid API key.", "details": [{"reason": "API_KEY_INVALID"}]}}"#;

    /// Each provider, through a stand-in: the documented request shape on
    /// success, and readable words for an empty account and a refused key.
    #[tokio::test]
    async fn each_provider_transcribes_and_says_what_went_wrong() {
        // OpenAI: multipart to /audio/transcriptions with a bearer key.
        let (b, log) = stub(StatusCode::OK, r#"{"text": " hello from openai "}"#).await;
        let got = transcribe(&cloud(Provider::OpenAI, &b, "gpt-4o-transcribe"), "audio/webm;codecs=opus", b"AUDIO-BYTES", "names: Mixpeek", 10).await;
        assert_eq!(got, Ok("hello from openai".to_string()));
        let seen = log.lock().unwrap()[0].clone();
        assert_eq!(seen.path, "/audio/transcriptions");
        assert_eq!(header(&seen, "authorization"), "Bearer k-secret-123456");
        let body = String::from_utf8_lossy(&seen.body).to_string();
        for want in ["name=\"model\"\r\n\r\ngpt-4o-transcribe\r\n", "name=\"prompt\"\r\n\r\nnames: Mixpeek\r\n", "filename=\"audio.webm\"", "Content-Type: audio/webm\r\n", "AUDIO-BYTES"] {
            assert!(body.contains(want), "missing {want:?} in {body}");
        }
        let (b, _) = stub(StatusCode::TOO_MANY_REQUESTS, OPENAI_QUOTA).await;
        let e = transcribe(&cloud(Provider::OpenAI, &b, "gpt-4o-transcribe"), "audio/wav", b"x", "", 10).await.unwrap_err();
        assert_eq!((e.code, e.why.as_str()), ("out_of_credits", "the OpenAI account is out of credits"));
        let (b, _) = stub(StatusCode::UNAUTHORIZED, OPENAI_BADKEY).await;
        let e = transcribe(&cloud(Provider::OpenAI, &b, "whisper-1"), "audio/wav", b"x", "", 10).await.unwrap_err();
        assert_eq!((e.code, e.why.as_str()), ("bad_key", "OpenAI refused the API key (OPENAI_API_KEY)"));

        // ElevenLabs: multipart to /v1/speech-to-text with xi-api-key.
        let (b, log) = stub(StatusCode::OK, r#"{"language_code": "en", "text": "hello from scribe", "words": []}"#).await;
        let got = transcribe(&cloud(Provider::ElevenLabs, &b, "scribe_v1"), "audio/mpeg", b"MP3-BYTES", "", 10).await;
        assert_eq!(got, Ok("hello from scribe".to_string()));
        let seen = log.lock().unwrap()[0].clone();
        assert_eq!((seen.path.as_str(), header(&seen, "xi-api-key")), ("/v1/speech-to-text", "k-secret-123456"));
        let body = String::from_utf8_lossy(&seen.body).to_string();
        for want in ["name=\"model_id\"\r\n\r\nscribe_v1\r\n", "filename=\"audio.mp3\"", "MP3-BYTES"] {
            assert!(body.contains(want), "missing {want:?} in {body}");
        }
        let (b, _) = stub(StatusCode::UNAUTHORIZED, ELEVEN_QUOTA).await;
        let e = transcribe(&cloud(Provider::ElevenLabs, &b, "scribe_v1"), "audio/mpeg", b"x", "", 10).await.unwrap_err();
        assert_eq!((e.code, e.why.as_str()), ("out_of_credits", "the ElevenLabs account is out of credits"), "quota beats the 401 status it arrives with");
        let (b, _) = stub(StatusCode::UNAUTHORIZED, ELEVEN_BADKEY).await;
        let e = transcribe(&cloud(Provider::ElevenLabs, &b, "scribe_v1"), "audio/mpeg", b"x", "", 10).await.unwrap_err();
        assert_eq!(e.code, "bad_key");

        // Gemini: generateContent for the chosen model; the key in a header, never the URL.
        let (b, log) = stub(StatusCode::OK, r#"{"candidates": [{"content": {"parts": [{"text": "hello "}, {"text": "from gemini"}]}}]}"#).await;
        let got = transcribe(&cloud(Provider::Gemini, &b, "gemini-2.5-flash"), "audio/wav", b"WAV", "", 10).await;
        assert_eq!(got, Ok("hello from gemini".to_string()));
        let seen = log.lock().unwrap()[0].clone();
        assert_eq!(seen.path, "/v1beta/models/gemini-2.5-flash:generateContent");
        assert_eq!(header(&seen, "x-goog-api-key"), "k-secret-123456");
        let (b, _) = stub(StatusCode::TOO_MANY_REQUESTS, GEMINI_QUOTA).await;
        let e = transcribe(&cloud(Provider::Gemini, &b, "gemini-2.5-flash"), "audio/wav", b"x", "", 10).await.unwrap_err();
        assert_eq!(e.code, "out_of_credits");
        let (b, _) = stub(StatusCode::BAD_REQUEST, GEMINI_BADKEY).await;
        let e = transcribe(&cloud(Provider::Gemini, &b, "gemini-2.5-flash"), "audio/wav", b"x", "", 10).await.unwrap_err();
        assert_eq!((e.code, e.why.as_str()), ("bad_key", "Gemini refused the API key (GOOGLE_API_KEY)"));
    }

    /// A key a provider echoes back, or one inside a URL, never reaches the
    /// words a log line or a client gets.
    #[tokio::test]
    async fn a_key_never_reaches_the_error() {
        let (b, _) = stub(StatusCode::INTERNAL_SERVER_ERROR, r#"{"error": {"message": "boom for key k-secret-123456 and sk-live-abc"}}"#).await;
        let e = transcribe(&cloud(Provider::OpenAI, &b, "whisper-1"), "audio/wav", b"x", "", 10).await.unwrap_err();
        assert!(!e.why.contains("k-secret-123456") && !e.why.contains("sk-live"), "{}", e.why);
        assert!(e.why.starts_with("OpenAI answered 500: boom"), "{}", e.why);
        assert_eq!(scrub("GET https://h/v1?key=abc&alt=json failed", "zz"), "GET https://h/v1?key=[key]&alt=json failed");
        let e = transcribe(&cloud(Provider::Gemini, "http://127.0.0.1:1", "m"), "audio/wav", b"x", "", 5).await.unwrap_err();
        assert!(e.code == "unreachable" && !e.why.contains("k-secret-123456"), "{e:?}");
    }

    /// The chosen engine first; on its error the next engine with a key, and
    /// the take says which engine failed and why.
    #[tokio::test]
    async fn a_failed_engine_falls_back_and_the_take_says_so() {
        let _g = LAST_LOCK.lock().await;
        let (oa, oa_log) = stub(StatusCode::TOO_MANY_REQUESTS, OPENAI_QUOTA).await;
        let (el, _) = stub(StatusCode::OK, r#"{"text": "scribe heard it"}"#).await;
        let chain = [cloud(Provider::OpenAI, &oa, "gpt-4o-transcribe"), cloud(Provider::ElevenLabs, &el, "scribe_v1")];
        let h = transcribe_chain(Use::Dictate, &chain, "audio/wav", b"x", "", 10).await.unwrap();
        assert_eq!((h.provider, h.text.as_str(), h.model.as_str()), (Provider::ElevenLabs, "scribe heard it", "scribe_v1"));
        assert_eq!(h.fallback, vec![(Provider::OpenAI, "gpt-4o-transcribe".to_string(), "the OpenAI account is out of credits".to_string())]);
        assert_eq!(h.note().as_deref(), Some("ElevenLabs transcribed this because the OpenAI account is out of credits."));
        assert_eq!(h.fallback_json()[0]["engine"], "openai");
        assert_eq!(oa_log.lock().unwrap().len(), 1);
        // The empty account is remembered, so the next chain asks it last.
        assert_eq!(recent_block(Provider::OpenAI).map(|f| f.code), Some("out_of_credits"));
        assert_eq!(recent_block(Provider::ElevenLabs), None);
        let o = order(&Choice::parse("openai").unwrap(), |_| true, |p| recent_block(p).is_some());
        assert_eq!(o, vec![Provider::Gemini, Provider::ElevenLabs, Provider::OpenAI]);
        // Every engine failing is one error naming each reason.
        let (bad, _) = stub(StatusCode::UNAUTHORIZED, ELEVEN_BADKEY).await;
        let chain = [cloud(Provider::OpenAI, &oa, "whisper-1"), cloud(Provider::ElevenLabs, &bad, "scribe_v1")];
        let e = transcribe_chain(Use::Recordings, &chain, "audio/wav", b"x", "", 10).await.unwrap_err();
        assert!(e.contains("out of credits") && e.contains("ElevenLabs refused the API key"), "{e}");
        // A success clears the memory.
        let (ok, _) = stub(StatusCode::OK, r#"{"text": "back"}"#).await;
        transcribe_chain(Use::Converse, &[cloud(Provider::OpenAI, &ok, "whisper-1")], "audio/wav", b"x", "", 10).await.unwrap();
        assert_eq!(recent_block(Provider::OpenAI), None);
        note(Provider::ElevenLabs, None);
    }

    #[test]
    fn the_order_follows_the_setting_and_the_keys() {
        let all = |_| true;
        let never = |_| false;
        assert_eq!(order(&Choice::default(), all, never), vec![Provider::Gemini, Provider::ElevenLabs, Provider::OpenAI]);
        assert_eq!(order(&Choice::parse("elevenlabs:scribe_v2").unwrap(), all, never), vec![Provider::ElevenLabs, Provider::Gemini, Provider::OpenAI]);
        assert_eq!(order(&Choice::parse("local").unwrap(), all, never), vec![], "Local only never leaves the server");
        let no_gemini = |p| p != Provider::Gemini;
        assert_eq!(order(&Choice::parse("gemini").unwrap(), no_gemini, never), vec![Provider::ElevenLabs, Provider::OpenAI], "a chosen engine with no key falls through");
        assert_eq!(order(&Choice::parse("openai").unwrap(), all, |p| p == Provider::OpenAI), vec![Provider::Gemini, Provider::ElevenLabs, Provider::OpenAI]);
    }

    #[test]
    fn each_use_keeps_its_own_setting_and_follows_the_shared_one_until_set() {
        assert_eq!(Choice::parse("openai:gpt-4o-mini-transcribe").unwrap().value(), "openai:gpt-4o-mini-transcribe");
        assert_eq!(Choice::parse("Auto").unwrap(), Choice::default());
        assert_eq!(Choice::parse("local:ignored").unwrap().value(), "local");
        assert_eq!(Choice::parse("eleven:scribe v1; drop").unwrap().model, "scribev1drop", "a model id is only id characters");
        assert_eq!(Choice::parse("whisper"), None);
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE prefs (key TEXT PRIMARY KEY, value TEXT)", []).unwrap();
        assert_eq!(choice(&conn, Use::Dictate), (Choice::default(), false));
        conn.execute("INSERT INTO prefs VALUES ('transcription_engine', 'gemini')", []).unwrap();
        assert_eq!(choice(&conn, Use::Recordings).0.provider, Some(Provider::Gemini), "the shared pref until a use has its own");
        conn.execute("INSERT INTO prefs VALUES ('transcription_recordings', 'elevenlabs:scribe_v2')", []).unwrap();
        assert_eq!(choice(&conn, Use::Recordings), (Choice { provider: Some(Provider::ElevenLabs), model: "scribe_v2".into() }, true));
        assert_eq!(choice(&conn, Use::Dictate).0.provider, Some(Provider::Gemini), "Dictate still follows the shared pref");
    }

    #[test]
    fn model_lists_read_as_speech_to_text_models() {
        let live: Vec<String> = ["gpt-live-transcribe", "gpt-transcribe", "gpt-realtime-whisper", "gpt-4o-mini-transcribe-2025-03-20",
            "gpt-4o-transcribe-diarize", "gpt-4o-mini-transcribe", "gpt-4o-transcribe", "whisper-1", "gpt-5"].iter().map(|s| s.to_string()).collect();
        assert_eq!(openai_stt_models(&live), vec!["gpt-transcribe", "gpt-4o-transcribe", "gpt-4o-mini-transcribe", "whisper-1"]);
        let refusal = "'amux_model_list_probe' is not a valid model_id. Available models: 'scribe_v1', 'scribe_v1_experimental', 'scribe_v2', 'scribe_v2_medical', 'scribe_v3'";
        let m = elevenlabs_models_from_refusal(refusal);
        assert_eq!(m, vec!["scribe_v1", "scribe_v1_experimental", "scribe_v2", "scribe_v2_medical", "scribe_v3"]);
        assert_eq!(newest_scribe(&m).as_deref(), Some("scribe_v3"));
        assert_eq!(elevenlabs_models_from_refusal("Invalid API key"), Vec::<String>::new());
    }

    /// Live smoke against the real providers, run by hand only:
    /// `STT_LIVE_CLIP=<wav> STT_LIVE_OPENAI=.. STT_LIVE_ELEVENLABS=.. STT_LIVE_GEMINI=..
    ///  cargo test -p amux-server --lib api::stt::tests::live_smoke -- --ignored --nocapture`.
    /// OpenAI first, so an empty OpenAI account shows its words and the fallback.
    #[tokio::test]
    #[ignore = "calls the real, billed providers"]
    async fn live_smoke() {
        let clip = std::fs::read(std::env::var("STT_LIVE_CLIP").expect("STT_LIVE_CLIP")).unwrap();
        let live = |p: Provider, env: &str, model: &str| {
            std::env::var(env).ok().filter(|k| !k.is_empty()).map(|key| Cloud { provider: p, model: model.into(), key, base: super::base(p) })
        };
        let chain: Vec<Cloud> = [
            live(Provider::OpenAI, "STT_LIVE_OPENAI", "gpt-4o-mini-transcribe"),
            live(Provider::ElevenLabs, "STT_LIVE_ELEVENLABS", "scribe_v1"),
        ]
        .into_iter()
        .flatten()
        .collect();
        let h = transcribe_chain(Use::Converse, &chain, "audio/wav", &clip, "", 60).await;
        println!("openai then elevenlabs: {h:?}");
        if let Some(g) = live(Provider::Gemini, "STT_LIVE_GEMINI", "gemini-2.5-flash") {
            println!("gemini: {:?}", transcribe_chain(Use::Recordings, &[g], "audio/wav", &clip, "", 60).await);
        }
        for (p, env) in [(Provider::OpenAI, "STT_LIVE_OPENAI"), (Provider::ElevenLabs, "STT_LIVE_ELEVENLABS"), (Provider::Gemini, "STT_LIVE_GEMINI")] {
            if let Ok(k) = std::env::var(env) {
                println!("probe {}: {:?}", p.id(), probe(p, &k, &super::base(p)).await);
            }
        }
    }

    /// The free model-list calls: what each provider says, read as a list or
    /// as a reason.
    #[tokio::test]
    async fn the_probe_reads_models_or_a_reason() {
        let (b, log) = stub(StatusCode::OK, r#"{"data": [{"id": "whisper-1"}, {"id": "gpt-4o-transcribe"}, {"id": "gpt-5"}]}"#).await;
        assert_eq!(probe(Provider::OpenAI, "k", &b).await, Ok(vec!["gpt-4o-transcribe".to_string(), "whisper-1".to_string()]));
        assert_eq!(log.lock().unwrap()[0].path, "/models");
        let (b, log) = stub(StatusCode::BAD_REQUEST, r#"{"detail": {"status": "invalid_model_id", "message": "'amux_model_list_probe' is not a valid model_id. Available models: 'scribe_v1', 'scribe_v2'"}}"#).await;
        assert_eq!(probe(Provider::ElevenLabs, "k", &b).await, Ok(vec!["scribe_v1".to_string(), "scribe_v2".to_string()]));
        let sent = String::from_utf8_lossy(&log.lock().unwrap()[0].body).to_string();
        assert!(!sent.contains("name=\"file\""), "the probe sends no audio, so nothing is billed: {sent}");
        let (b, _) = stub(StatusCode::UNAUTHORIZED, ELEVEN_BADKEY).await;
        assert_eq!(probe(Provider::ElevenLabs, "k", &b).await.unwrap_err().code, "bad_key");
        let (b, _) = stub(StatusCode::UNAUTHORIZED, OPENAI_BADKEY).await;
        assert_eq!(probe(Provider::OpenAI, "k", &b).await.unwrap_err().code, "bad_key");
    }
}
