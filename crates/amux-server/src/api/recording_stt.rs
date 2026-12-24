//! `POST /api/recordings/sessions/{id}/sound/{track}?at_ms=N`: a recording's
//! sound as it is captured, so its words show while they are said (owner,
//! 2026-12-24, MSG-165186). The body is raw 24 kHz mono 16 bit sound, a quarter
//! to half a second of it, starting `at_ms` into the recording. The recorder
//! also saves and uploads the audio as it always did: this is for the words.
//!
//! The answer says whether it is listening: `{"live": false, "why": ...}` means
//! stop sending, and the caller uses what it has (the Mac's own recognizer, or
//! the server's 15 s windows). It listens when the Recordings engine in
//! Settings is OpenAI. live_words.rs hears the sound; the lines go through
//! `recording_stream::take`, the same door the app's recognizer uses, so
//! echoes, the file, the page and the finished transcript need nothing new.
//!
//! Verdicts: recording_sound_listening, recording_sound_ended,
//! recording_sound_failed.

use super::live_words::{self, Engine, In, No};
use super::stt::{self, Provider, Use};
use super::{recording_live, recording_sessions, recording_stream as stream, AppState};
use axum::extract::{Path as AxPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

/// OpenAI's model that answers while the person is still talking.
const MODEL: &str = "gpt-live-transcribe";
/// The most sound one post holds: 20 s, what a page saves up while offline.
pub(crate) const MAX_SOUND: usize = 20 * 48_000;
const QUEUE: usize = 256;

pub(crate) fn model() -> String {
    std::env::var("AMUX_LIVE_STT_MODEL").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| MODEL.into())
}

struct Feed {
    tx: mpsc::Sender<In>,
    /// Why it stopped listening, for whoever still sends.
    ended: Arc<Mutex<Option<String>>>,
    at: Instant,
}

type Feeds = Mutex<HashMap<(String, String), Feed>>;

fn feeds() -> &'static Feeds {
    static F: OnceLock<Feeds> = OnceLock::new();
    F.get_or_init(Default::default)
}

fn locked() -> std::sync::MutexGuard<'static, HashMap<(String, String), Feed>> {
    feeds().lock().unwrap_or_else(|p| p.into_inner())
}

#[derive(serde::Deserialize)]
pub(crate) struct At {
    at_ms: i64,
}

fn not_live(why: &str) -> Response {
    Json(json!({"ok": true, "live": false, "why": why})).into_response()
}

/// The engine for live words, or why there is none.
fn engine(conn: &rusqlite::Connection) -> Result<Engine, String> {
    if !recording_live::options(conn).live {
        return Err("live transcription is off".into());
    }
    let chosen = stt::choice(conn, Use::Recordings).0.provider;
    if chosen != Some(Provider::OpenAI) {
        return Err("the Recordings engine is not OpenAI, the one that streams".into());
    }
    if let Some(f) = stt::recent_block(Provider::OpenAI) {
        return Err(f.why);
    }
    let key = stt::cloud_key(conn, Provider::OpenAI).ok_or("no OpenAI key is set")?;
    let mut words: Vec<String> = conn
        .prepare("SELECT CASE WHEN trim(correct)='' THEN word ELSE correct END FROM dictation_dict ORDER BY created DESC LIMIT 100")
        .and_then(|mut s| s.query_map([], |r| r.get::<_, String>(0)).map(|r| r.flatten().collect()))
        .unwrap_or_default();
    words.retain(|w| !w.trim().is_empty() && w.chars().count() <= 80 && !w.contains(['<', '>', '\r', '\n']));
    Ok(Engine { base: stt::base(Provider::OpenAI), key, model: model(), keywords: words, language: super::dictation_clean::engine_language(&super::dictation::read_settings(conn).language) })
}

/// Whether a recording's words show as they are said, for Settings.
pub(crate) fn status(conn: &rusqlite::Connection) -> Value {
    match engine(conn) {
        Ok(e) => json!({"available": true, "model": e.model}),
        Err(why) => json!({"available": false, "why": why}),
    }
}

pub(crate) async fn post_sound(State(state): State<AppState>, AxPath((id, track)): AxPath<(String, String)>, Query(q): Query<At>, body: axum::body::Bytes) -> Response {
    let bad = |m: &str| (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": m}))).into_response();
    if !body.len().is_multiple_of(2) || q.at_ms < 0 {
        return bad("the body is 24 kHz mono 16 bit sound, and at_ms is where it starts");
    }
    let sound: Vec<i16> = body.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    let k = (id.clone(), track.clone());
    let known = locked().contains_key(&k);
    if !known {
        let dir = match super::recordings::folder(&state).await { Ok(d) => d, Err(r) => return r };
        let store = state.store.clone();
        let (d, i, t) = (dir.clone(), id.clone(), track.clone());
        let ready = tokio::task::spawn_blocking(move || {
            let m = recording_sessions::read_manifest_pub(&recording_sessions::session_dir(&d, &i)).filter(|m| m["state"] == "open")?;
            if t == recording_sessions::VIDEO || !m["tracks"].as_array().is_some_and(|a| a.iter().any(|x| x == t.as_str())) {
                return None;
            }
            Some(store.read().map_err(|e| e.to_string()).and_then(|c| engine(&c)))
        })
        .await;
        match ready {
            Ok(Some(Ok(e))) => start(e, dir, &id, &track),
            Ok(Some(Err(why))) => return not_live(&why),
            Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({"ok": false, "error": "no recording in progress with that id and sound track"}))).into_response(),
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": e.to_string()}))).into_response(),
        }
    }
    let mut all = locked();
    let Some(f) = all.get_mut(&k) else { return not_live("it stopped listening") };
    if let Some(why) = f.ended.lock().unwrap_or_else(|p| p.into_inner()).as_deref() {
        return not_live(why);
    }
    f.at = Instant::now();
    match f.tx.try_send(In::Sound(q.at_ms, sound)) {
        Ok(()) => Json(json!({"ok": true, "live": true})).into_response(),
        // Said, so the sender keeps it and tries again.
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"ok": false, "error": "behind; send it again"}))).into_response(),
    }
}

fn start(e: Engine, dir: std::path::PathBuf, id: &str, track: &str) {
    let mut all = locked();
    all.retain(|_, f| f.at.elapsed() < Duration::from_secs(3600));
    let k = (id.to_string(), track.to_string());
    if all.contains_key(&k) {
        return; // two posts raced
    }
    let (tx, rx) = mpsc::channel(QUEUE);
    let ended = Arc::new(Mutex::new(None));
    all.insert(k.clone(), Feed { tx, ended: ended.clone(), at: Instant::now() });
    drop(all);
    let (id, track) = k.clone();
    let name = e.model.clone();
    let key = e.key.clone();
    tracing::info!(id = %id, track = %track, engine = %name, keywords = e.keywords.len(), measured = true, n_considered = 1, verdict = "recording_sound_listening",
        "recordings: words will show as they are said");
    tokio::spawn(async move {
        let (oid, otrack, oname) = (id.clone(), track.clone(), name.clone());
        let out = move |lines: Vec<Value>, covered: Vec<(i64, i64)>| {
            let (dir, id, track, name) = (dir.clone(), oid.clone(), otrack.clone(), oname.clone());
            async move {
                let mut c = Map::new();
                if !covered.is_empty() {
                    c.insert(track, json!(covered.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>()));
                }
                let now = (crate::config::now_f64() * 1000.0) as i64;
                let body = json!({"engine": name, "sent_at": now, "segments": lines, "covered": c});
                match tokio::task::spawn_blocking(move || stream::take(&dir, &id, &body, now)).await {
                    Ok(Ok(_)) => Some(true),
                    Ok(Err((StatusCode::NOT_FOUND, _))) => Some(false),
                    Ok(Err(_)) | Err(_) => None,
                }
            }
        };
        let readable = |n: &No| stt::readable(Provider::OpenAI, &name, n.0, &n.1, &n.2);
        let hopeless = |n: &No| matches!(readable(n).code, "out_of_credits" | "bad_key" | "no_model_access");
        let (t, why) = live_words::listen(e, track.clone(), (crate::config::now_f64() * 1000.0) as i64, rx, out, hopeless).await;
        match why {
            None => tracing::info!(id = %id, track = %track, turns = t.turns, settled = t.settled, sent_s = t.sent_ms / 1000, connects = t.connects,
                measured = true, n_considered = t.turns, verdict = "recording_sound_ended", "recordings: live words ended with the sound"),
            Some(no) => {
                let f = readable(&no);
                if matches!(f.code, "out_of_credits" | "bad_key") {
                    stt::note(Provider::OpenAI, Some(&f));
                }
                let said = stt::scrub(&f.why, &key);
                tracing::warn!(id = %id, track = %track, turns = t.turns, settled = t.settled, sent_s = t.sent_ms / 1000, connects = t.connects, error = %said,
                    measured = true, n_considered = t.turns, verdict = "recording_sound_failed",
                    "recordings: live words stopped; what they left is transcribed from the audio");
                *ended.lock().unwrap_or_else(|p| p.into_inner()) = Some(said);
                return;
            }
        }
        // Ended with nothing wrong: more sound (a long pause) starts it again.
        locked().remove(&k);
    });
}

/// The recording stopped: wait for its last words, a few seconds at most.
pub(crate) async fn finish(id: &str) {
    let feeds: Vec<mpsc::Sender<In>> = locked().iter().filter(|(k, _)| k.0 == id).map(|(_, f)| f.tx.clone()).collect();
    let mut waits = Vec::new();
    for tx in feeds {
        let (d, done) = oneshot::channel();
        if tx.send(In::Finish(d)).await.is_ok() {
            waits.push(done);
        }
    }
    let all = futures::future::join_all(waits);
    if tokio::time::timeout(Duration::from_secs(8), all).await.is_err() {
        tracing::warn!(id, measured = true, n_considered = 1, verdict = "recording_sound_failed", "recordings: the last live words did not settle in 8 s");
    }
    locked().retain(|k, _| k.0 != id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn it_listens_only_with_openai_chosen_and_a_key() {
        let _serial = stt::tests::LAST_LOCK.lock().await;
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE prefs(key TEXT PRIMARY KEY, value TEXT); CREATE TABLE dictation_dict(word TEXT, correct TEXT, created INT);
            INSERT INTO dictation_dict VALUES('mix peek','Mixpeek',2),('amux','',1);").unwrap();
        let set = |v: &str| { conn.execute("INSERT INTO prefs VALUES('transcription_engine',?1) ON CONFLICT(key) DO UPDATE SET value=?1", [v]).unwrap(); };
        *stt::tests::KEY_OVERRIDE.lock().unwrap() = Some(HashMap::from([(Provider::OpenAI, "k".to_string())]));
        assert!(engine(&conn).is_err(), "Automatic does not send sound to a paid service by itself");
        set("gemini");
        assert!(engine(&conn).is_err());
        set("openai");
        let e = engine(&conn).unwrap_or_else(|w| panic!("{w}"));
        assert_eq!((e.model.as_str(), e.keywords), (MODEL, vec!["Mixpeek".to_string(), "amux".to_string()]));
        conn.execute("INSERT INTO prefs VALUES('recordings_live','0')", []).unwrap();
        assert!(engine(&conn).is_err(), "off means off");
        *stt::tests::KEY_OVERRIDE.lock().unwrap() = None;
    }
}
