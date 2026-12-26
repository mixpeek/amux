//! Live transcription, meeting notes and meeting understanding for
//! recordings (owner, 2026-10-28).
//!
//! **Live transcription** (on by default, `recordings_live`). While a
//! recording session is open, the `recordings-live` job transcribes each
//! track's newly arrived audio in windows of about `LIVE_WINDOW_MS` (15 s), with the
//! same engine the finished transcript uses. Each window is appended to
//! `<session>/live.json` and the readable `<session>/live.md` before the next
//! one starts, so if the app, the device or this server dies mid-meeting, the
//! words up to that point are already on disk. When the session is filed the
//! live pieces ride in its sidecar (`live`), and the finished transcript is
//! those pieces plus only the tail nobody transcribed yet: the work is done
//! progressively, not all at once at the end. With two tracks the lines are
//! labelled You (microphone) and Them (the computer's sound).
//!
//! **Words as they are said** (owner, 2026-12-21, MSG-160399). Where the app
//! has an on-device recognizer (desktop/amux-livescribe-core.swift) it posts
//! what it hears to the same `/live` route, within a second. A settled line is
//! kept in `live.json` under its id, highest `rev` wins. An unsettled one lives
//! in memory only and is replaced or dropped. Both go out on `/api/events` as
//! `{"type":"recording_live"}`, and `GET .../live` carries the same lines for a
//! page that is polling. The app says which stretches of each track are
//! settled (`covered`); the windows below, and the finished transcript, only
//! transcribe what nobody covered, so a recognizer that dies leaves a hole
//! that is filled and no line that is there twice.
//!
//! **Meeting notes** (opt-in, `recordings_notes`). Once a transcript is done,
//! the helper model (`AMUX_HELPER_MODEL`, `lookup::helper_answer`) merges it
//! with the notes typed into the Record tab during the meeting into
//! `<base>.notes.md`: a title, a summary, decisions and action items, then the
//! person's own notes verbatim.
//!
//! **Meeting understanding** (opt-in, `recordings_organize`). The same call is
//! given the fleet (every worker's name, groups and description) and says
//! which workers and groups the meeting concerns, choosing only from that
//! list. The recording is filed with them (`about` in its sidecar, shown in
//! the Record tab), and a short summary is posted in each matched group's
//! Messages channel as the Recorder, with no @mention, so nobody is woken.
//!
//! Verdicts: recording_live_stream_started, recording_live_stream_stalled,
//! recording_live_transcribed, recording_live_failed,
//! recording_transcript_from_live, recording_notes_written,
//! recording_notes_failed, recording_filed_with_workers.

use super::recording_blocks as blocks;
use super::recording_sound as sound;
use super::recording_stream::{self as stream, covered_of, update_live};
use super::recordings::{self, Plan, Segment, Transcriber};
use super::AppState;
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) const PREF_LIVE: &str = "recordings_live";
pub(crate) const PREF_NOTES: &str = "recordings_notes";
pub(crate) const PREF_ORGANIZE: &str = "recordings_organize";
/// A track's new audio is transcribed once this much has arrived: every piece
/// the app sends, as it lands (10 s, or 4 s where the app has no recognizer). 15 s waited for a second piece (owner,
/// 2026-12-25: "I need to see a stream"). A window ends in a pause, so a short
/// one cuts no word, and no audio is sent twice.
const LIVE_WINDOW_MS: i64 = 3_500;
/// A shorter run is transcribed anyway once nothing new arrived for this long
/// (a pause, a stop), so the live log never trails the audio by more.
const LIVE_IDLE_MS: i64 = 12_000;
/// The words after the last pause of a window wait this long for the rest of
/// their sentence. Longer than a 10 s piece takes to be recorded and arrive.
const LIVE_TAIL_MS: i64 = 25_000;
/// One window never takes more than this much audio, so a backlog (the
/// server was down mid-meeting) drains in bounded steps.
const LIVE_MAX_MS: i64 = 120_000;
/// A failed window waits this long before it is tried again.
const LIVE_RETRY_MS: i64 = 60_000;
pub(crate) const LIVE_FILE: &str = "live.json";
pub(crate) const LIVE_MD: &str = "live.md";
pub(crate) const NOTES_FILE: &str = "notes.md";
const SEND_TO_FILE: &str = "send_to.json";
const MAX_NOTES_ATTEMPTS: i64 = 3;
const MAX_USER_NOTES: usize = 200_000;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/options", get(get_options).post(post_options))
        .route("/sessions/{id}/live", get(get_live).post(stream::post_live).layer(axum::extract::DefaultBodyLimit::max(stream::MAX_BODY)))
        .route("/sessions/{id}/notes", put(put_notes))
        .route("/sessions/{id}/send-to", put(put_session_send_to))
        .route("/{id}/notes", post(write_notes_now))
        .route("/{id}/ask", post(super::recording_ask::post_ask))
        .route("/{id}/words", get(super::recording_ask::get_words))
        .route("/{id}/send", post(send_now))
        .route("/{id}/edit", patch(edit_recording))
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({"ok": false, "error": msg.into()}))).into_response()
}

fn now_ms() -> i64 {
    (crate::config::now_f64() * 1000.0) as i64
}

// ---- options ------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Options {
    pub live: bool,
    pub notes: bool,
    pub organize: bool,
}

fn pref_bool(conn: &rusqlite::Connection, key: &str, default: bool) -> bool {
    conn.query_row("SELECT value FROM prefs WHERE key=?1", rusqlite::params![key], |r| r.get::<_, String>(0))
        .ok()
        .map(|v| matches!(v.trim(), "1" | "true" | "on" | "yes"))
        .unwrap_or(default)
}

pub(crate) fn options(conn: &rusqlite::Connection) -> Options {
    Options {
        live: pref_bool(conn, PREF_LIVE, true),
        notes: pref_bool(conn, PREF_NOTES, false),
        organize: pref_bool(conn, PREF_ORGANIZE, false),
    }
}

fn options_json(o: Options) -> Value {
    // Who a recording can be sent to: every worker, isolated ones included
    // (the owner's send reaches them), with what each does.
    let workers: Vec<Value> = super::conversations::fleet_directory_all().into_iter()
        .map(|(n, g, d, iso)| json!({"name": n, "groups": g, "desc": d, "isolated": iso})).collect();
    json!({
        "live": o.live, "notes": o.notes, "organize": o.organize, "workers": workers,
        "defaults": {"live": true, "notes": false, "organize": false},
        "helper": "AMUX_HELPER_MODEL (Settings, helper model) writes notes and files meetings",
    })
}

async fn get_options(State(state): State<AppState>) -> Response {
    match state.store.read() {
        Ok(c) => Json(options_json(options(&c))).into_response(),
        Err(e) => err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    }
}

async fn post_options(State(state): State<AppState>, Json(b): Json<Value>) -> Response {
    let mut sets: Vec<(&'static str, String)> = Vec::new();
    for (field, key) in [("live", PREF_LIVE), ("notes", PREF_NOTES), ("organize", PREF_ORGANIZE)] {
        if let Some(v) = b.get(field) {
            let Some(on) = v.as_bool() else {
                return err(StatusCode::BAD_REQUEST, format!("{field} is true or false"));
            };
            sets.push((key, if on { "1" } else { "0" }.to_string()));
        }
    }
    if sets.is_empty() {
        return err(StatusCode::BAD_REQUEST, "name live, notes or organize");
    }
    let log = sets.clone();
    let w = state
        .store
        .write_async(move |c| {
            for (k, v) in &sets {
                c.execute(
                    "INSERT INTO prefs (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    rusqlite::params![k, v],
                )?;
            }
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    if let Err(e) = w {
        return err(StatusCode::SERVICE_UNAVAILABLE, e.to_string());
    }
    tracing::info!(set = ?log, "recordings: options changed");
    get_options(State(state)).await
}

// ---- clip transcription ----------------------------------------------------------

/// The engine a clip is transcribed with: the one the finished transcript
/// would use on this host.
pub(crate) enum ClipEngine {
    Local { ffmpeg: PathBuf, tr: Transcriber },
    /// The cloud engines the Recordings setting allows, in order (api/stt.rs).
    Cloud { ffmpeg: Option<PathBuf>, chain: Vec<super::stt::Cloud>, vocab: String },
}

impl ClipEngine {
    pub(crate) fn from_plan(plan: &Plan) -> Result<ClipEngine, String> {
        use super::transcription::Engine;
        let (engine, local) = plan.engine();
        match engine {
            Engine::Unavailable(why) => Err(why),
            Engine::Local => local.map(|(ffmpeg, tr)| ClipEngine::Local { ffmpeg, tr }),
            Engine::Cloud => Ok(ClipEngine::Cloud {
                ffmpeg: super::file_viewer::find_bin("ffmpeg"),
                chain: plan.cloud.clone(),
                vocab: plan.vocab.clone(),
            }),
        }
    }
    fn name(&self) -> (&'static str, String) {
        match self {
            ClipEngine::Local { tr, .. } => (
                "whisper.cpp",
                tr.model.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            ),
            ClipEngine::Cloud { chain, .. } => {
                chain.first().map(|c| (c.provider.id(), c.model.clone())).unwrap_or(("none", String::new()))
            }
        }
    }
    /// Clips sent at the same time: a cloud engine takes several, this machine one.
    fn at_once(&self) -> usize {
        if matches!(self, ClipEngine::Cloud { .. }) { 6 } else { 1 }
    }
    /// The engines after the first, for sound the first one heard nothing in.
    fn second(&self) -> Option<ClipEngine> {
        match self {
            ClipEngine::Cloud { ffmpeg, chain, vocab } if chain.len() > 1 => {
                Some(ClipEngine::Cloud { ffmpeg: ffmpeg.clone(), chain: chain[1..].to_vec(), vocab: vocab.clone() })
            }
            _ => None,
        }
    }
    fn ffmpeg(&self) -> Option<&Path> {
        match self {
            ClipEngine::Local { ffmpeg, .. } => Some(ffmpeg),
            ClipEngine::Cloud { ffmpeg, .. } => ffmpeg.as_deref(),
        }
    }
}

/// Transcribe `input` from `from_s` (seconds into it), for `for_s` seconds or
/// to the end. Segment times are milliseconds from `from_s`.
pub(crate) fn transcribe_clip(eng: &ClipEngine, input: &Path, from_s: f64, for_s: Option<f64>, work: &Path) -> Result<Vec<Segment>, String> {
    let ff = eng.ffmpeg().ok_or("ffmpeg is needed for live transcription")?;
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-y", "-i"].iter().map(|s| s.to_string()).collect();
    a.push(input.display().to_string());
    if from_s > 0.0 {
        // After -i: accurate on streams with no index (a WebM prefix).
        a.push("-ss".into());
        a.push(format!("{from_s:.3}"));
    }
    if let Some(t) = for_s {
        // With -ss after -i, -to is a time in the input, so the clip is `t` long.
        a.push("-to".into());
        a.push(format!("{:.3}", from_s + t));
    }
    match eng {
        ClipEngine::Local { tr, .. } => {
            let wav = work.join("clip.wav");
            a.extend(["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"].iter().map(|s| s.to_string()));
            a.push(wav.display().to_string());
            recordings::run_bounded(ff, &a, Duration::from_secs(300))?;
            let lang = if tr.model.file_stem().is_some_and(|s| s.to_string_lossy().ends_with(".en")) { "en" } else { "auto" };
            let out = work.join("clip");
            let w: Vec<String> = vec![
                "-m".into(), tr.model.display().to_string(), "-f".into(), wav.display().to_string(),
                "--threads".into(), tr.threads.to_string(), "-l".into(), lang.into(),
                "-np".into(), "-oj".into(), "-of".into(), out.display().to_string(),
            ];
            recordings::run_bounded(&tr.bin, &w, Duration::from_secs(300))?;
            let raw = std::fs::read(work.join("clip.json")).map_err(|e| format!("whisper-cli wrote no JSON: {e}"))?;
            let v: Value = serde_json::from_slice(&raw).map_err(|e| format!("whisper-cli JSON is unreadable: {e}"))?;
            let mut said = recordings::parse_whisper_json(&v);
            said.retain(|s| !only_tags(&s.text));
            Ok(said)
        }
        ClipEngine::Cloud { chain, vocab, .. } => {
            let mp3 = work.join("clip.mp3");
            a.extend(["-ac", "1", "-ar", "16000", "-b:a", "32k"].iter().map(|s| s.to_string()));
            a.push(mp3.display().to_string());
            recordings::run_bounded(ff, &a, Duration::from_secs(300))?;
            let bytes = std::fs::read(&mp3).map_err(|e| e.to_string())?;
            let dur_ms = (bytes.len() as i64 * 8 * 1000) / 32_000;
            let ask = |vocab: &str| recordings::block_on(super::stt::transcribe_chain(super::stt::Use::Recordings, chain, "audio/mpeg", &bytes, vocab, 120));
            let mut text = ask(vocab)?.text.trim().to_string();
            // On sound it cannot make out, an engine reads back the spellings it
            // was given: "Mixpeek. Batch. MVS. ..." was filed as a line of a real
            // meeting (2026-12-26). It is asked again without them.
            if only_vocab(&text, vocab) {
                tracing::info!(words = text.split_whitespace().count(), measured = true, n_considered = 1, verdict = "recording_vocab_read_back",
                    "recordings: an engine answered with the spellings it was given; asked again without them");
                // No answer is no words: what it said first was never speech. One
                // name alone ("mixpeek", filed over noise) stands only when it is
                // heard without being suggested.
                text = ask("").map(|h| h.text.trim().to_string()).unwrap_or_default();
                if only_vocab(&text, vocab) && text.split_whitespace().count() >= 4 { text.clear(); }
            }
            Ok(if text.is_empty() || only_tags(&text) { vec![] } else { vec![Segment { from_ms: 0, to_ms: dur_ms, text }] })
        }
    }
}

/// The one word these lines hold, without case or punctuation; None when they
/// hold more, or nothing. Asked three times about the same 1.6 s of noise, one
/// engine said "mixpeek", "<noise>" and "hacer" (2026-12-26).
fn lone_word(segs: &[Segment]) -> Option<String> {
    let mut words = segs.iter().flat_map(|s| s.text.split_whitespace())
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()).filter(|w| !w.is_empty());
    let one = words.next()?;
    words.next().is_none().then_some(one)
}

/// The text names a sound and says nothing: `<noise>`, `[BLANK_AUDIO]`,
/// `(music)`. Gemini's `<noise>` was filed as a line of a meeting (2026-12-26).
/// A tag inside a sentence leaves the sentence alone.
fn only_tags(text: &str) -> bool {
    let mut close: Option<char> = None;
    let mut tags = 0;
    for c in text.chars() {
        if let Some(e) = close {
            if c == e {
                close = None;
                tags += 1;
            }
            continue;
        }
        close = match c {
            '<' => Some('>'),
            '[' => Some(']'),
            '(' => Some(')'),
            c if c.is_alphanumeric() => return false,
            _ => None,
        };
    }
    tags > 0 && close.is_none()
}

/// Every word of the text is in the vocabulary prompt, so it may be the prompt
/// read back. A sentence has words no list of names has.
fn only_vocab(text: &str, vocab: &str) -> bool {
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
    };
    let known: std::collections::HashSet<String> = words(vocab).into_iter().collect();
    let said = words(text);
    !said.is_empty() && said.iter().all(|w| known.contains(w))
}

// ---- live transcription ----------------------------------------------------------

pub(crate) fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

pub(crate) fn write_atomic(p: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = p.with_file_name(format!(".{}.tmp", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, p)
}

pub(crate) fn speaker(track: &str) -> &'static str {
    if track == "system" { "Them" } else { "You" }
}

/// Who said a line: the name the notetaker saw speaking, else the track's side.
pub(crate) fn who(s: &Value) -> &str {
    s["who"].as_str().filter(|w| !w.is_empty()).unwrap_or_else(|| speaker(s["track"].as_str().unwrap_or("")))
}

/// A cut shorter than this goes with its neighbour: a word is not a turn.
const MIN_TURN_MS: i64 = 700;

/// `stretches` cut where the speaker changes, each piece with its speaker.
/// `turns` is `[[from_ms, to_ms, name], ...]` (notetaker.rs). The cut falls
/// halfway through the silence between two people. Without turns a stretch
/// comes back whole, with no name.
pub(crate) fn by_turn(stretches: &[(i64, i64)], turns: &Value) -> Vec<(i64, i64, String)> {
    let mut ts: Vec<(i64, i64, &str)> = turns.as_array().into_iter().flatten()
        .filter_map(|t| Some((t[0].as_i64()?, t[1].as_i64()?, t[2].as_str()?))).filter(|t| t.1 - t.0 >= MIN_TURN_MS).collect();
    ts.sort_by_key(|t| t.0);
    let mut out = Vec::new();
    for &(a, b) in stretches {
        let mut at = a;
        let mut last: Option<(i64, &str)> = None;
        for &(from, to, name) in ts.iter().filter(|t| t.1 > a && t.0 < b) {
            if let Some((end, was)) = last.filter(|l| l.1 != name) {
                let cut = if from > end { (from + end) / 2 } else { from };
                if cut - at >= MIN_TURN_MS && b - cut >= MIN_TURN_MS {
                    out.push((at, cut, was.to_string()));
                    at = cut;
                }
            }
            last = Some((to, name));
        }
        out.push((at, b, last.map(|l| l.1.to_string()).unwrap_or_default()));
    }
    out
}

/// Every track's lines on one timeline, as they are read in a file: labelled by
/// speaker when there is more than one track, and without the microphone lines
/// that only repeat the call's sound (recording_stream.rs).
pub(crate) fn merged(tracks: &Map<String, Value>) -> Vec<Segment> {
    let all = stream::lines(tracks);
    let shown: Vec<Value> = all.into_iter().filter(|s| s["echo"] != true).collect();
    labelled(&shown, tracks.len() > 1).iter().filter_map(|s| Some(Segment {
        from_ms: s["from_ms"].as_i64()?, to_ms: s["to_ms"].as_i64().unwrap_or(0), text: s["text"].as_str()?.to_string(),
    })).collect()
}

/// Lines as the finished transcript keeps them: `text` with the speaker in
/// front for anyone reading the file, and `said`, the words alone, for the page.
fn labelled(lines: &[Value], two_sides: bool) -> Vec<Value> {
    lines.iter().map(|s| {
        let mut s = s.clone();
        if two_sides || s["who"].is_string() {
            s["said"] = s["text"].clone();
            s["text"] = json!(format!("{}: {}", who(&s), s["text"].as_str().unwrap_or("")));
        }
        s
    }).collect()
}

pub(crate) fn render_live(m: &Value, live: &Value) -> String {
    let mut s = format!("# Live transcript\n\nRecording {} (started {}). Updated as the meeting goes; the finished transcript replaces it.\n\n",
        m["id"].as_str().unwrap_or(""), m["started_at"].as_i64().unwrap_or(0));
    let tracks = live["tracks"].as_object().cloned().unwrap_or_default();
    let segs = merged(&tracks);
    if segs.is_empty() {
        s.push_str("(nothing transcribed yet)\n");
    }
    for seg in segs {
        let sec = seg.from_ms / 1000;
        s.push_str(&format!("[{}:{:02}:{:02}] {}\n", sec / 3600, sec / 60 % 60, sec % 60, seg.text));
    }
    s
}

/// The live state of a session folder, or an empty one.
pub(crate) fn read_live(sdir: &Path) -> Value {
    read_json(&sdir.join(LIVE_FILE)).unwrap_or_else(|| json!({"tracks": {}}))
}

/// Chunks of one track, by seq: (seq, start_ms, dur_ms).
fn track_chunks(m: &Value, track: &str) -> Vec<(u64, i64, i64)> {
    let mut v: Vec<(u64, i64, i64)> = m["chunks"][track].as_object().map(|o| o.iter().filter_map(|(k, c)| {
        Some((k.parse().ok()?, c["start_ms"].as_i64()?, c["dur_ms"].as_i64().unwrap_or(0)))
    }).collect()).unwrap_or_default();
    v.sort_by_key(|c| c.0);
    v
}

/// One live pass over every open session in `dir`. Returns windows transcribed.
pub(crate) fn live_tick_in(dir: &Path, eng: &ClipEngine, now: i64, budget: Duration) -> usize {
    let t0 = Instant::now();
    let root = dir.join(".sessions");
    let Ok(rd) = std::fs::read_dir(&root) else { return 0 };
    let mut done = 0;
    for e in rd.flatten() {
        if t0.elapsed() > budget {
            break;
        }
        let sdir = e.path();
        let Some(m) = super::recording_sessions::read_manifest_pub(&sdir) else { continue };
        if m["state"] != "open" {
            continue;
        }
        let tracks: Vec<String> = m["tracks"].as_array().cloned().unwrap_or_default().iter()
            .filter_map(|t| t.as_str().map(str::to_string))
            // The picture has no words, and `speaker` would call it You.
            .filter(|t| t != super::recording_sessions::VIDEO).collect();
        let started = m["started_at"].as_i64().unwrap_or(0);
        let live = read_live(&sdir);
        for t in &tracks {
            let st = live["tracks"][t].clone();
            if st["retry_at"].as_i64().is_some_and(|r| r > now) {
                continue;
            }
            let mut next = st["next_seq"].as_u64().unwrap_or(0);
            let chunks = track_chunks(&m, t);
            let covered = covered_of(&st);
            let streamed = stream::streamed(&st);
            if let Some(c) = chunks.last() { stream::note_stall(&sdir, &m, t, &st, c.1 + c.2 - started, now); }
            // Pieces the app's recognizer covered need nothing from here.
            let done_already = |c: &(u64, i64, i64)| streamed && c.2 > 0 && covered.holes(c.1 - started, c.1 - started + c.2).is_empty();
            let before = next;
            while chunks.iter().any(|c| c.0 == next && done_already(c)) {
                next += 1;
            }
            // While the app is sending, a stretch is its to settle for a while.
            let streaming = stream::streaming(&st, now);
            // The contiguous run from `next`: a hole stops it until filled.
            let mut run: Vec<(u64, i64, i64)> = Vec::new();
            let mut total = 0;
            for (want, c) in (next..).zip(chunks.iter().filter(|c| c.0 >= next)) {
                if c.0 != want || total >= LIVE_MAX_MS || done_already(c) || (streaming && now - (c.1 + c.2) < stream::YIELD_MS) {
                    break;
                }
                total += c.2.max(0);
                run.push(*c);
            }
            if next != before {
                update_live(&sdir, &m, |l| l["tracks"][t]["next_seq"] = json!(next));
            }
            let Some(last) = run.last().copied() else { continue };
            let last_end = last.1 + last.2;
            // A piece whose first words went with the window before it.
            let begun = !streamed && covered.has(run[0].1 - started);
            // Its rest waits for the next piece, which has the rest of the sentence.
            let wait = if begun { run.len() == 1 && now - last_end < LIVE_TAIL_MS } else { total < LIVE_WINDOW_MS && now - last_end < LIVE_IDLE_MS };
            if wait {
                continue;
            }
            let work = match tempfile::tempdir() { Ok(w) => w, Err(_) => continue };
            let (input, from_s, offset_ms) = if m["chunk_kind"] == "segment" {
                // Independently decodable pieces: the window is their bytes, joined.
                let p = work.path().join("window.aac");
                let mut buf = Vec::new();
                for c in &run {
                    if let Ok(b) = std::fs::read(sdir.join(t).join(format!("{:08}.chunk", c.0))) { buf.extend(b); }
                }
                if std::fs::write(&p, &buf).is_err() { continue; }
                (p, 0.0, run[0].1 - started)
            } else {
                // One continuous stream: only the first fragment has the header,
                // so the window is cut out of the whole prefix.
                let p = work.path().join(format!("prefix.{}", if m["mime"].as_str().unwrap_or("").contains("mp4") { "mp4" } else { "webm" }));
                let mut buf = Vec::new();
                for c in chunks.iter().filter(|c| c.0 <= last.0) {
                    if let Ok(b) = std::fs::read(sdir.join(t).join(format!("{:08}.chunk", c.0))) { buf.extend(b); }
                }
                if std::fs::write(&p, &buf).is_err() { continue; }
                let from = (run[0].1 - started).max(0);
                (p, from as f64 / 1000.0, from)
            };
            let tw = Instant::now();
            // `level` is on the input's clock, `shift` behind the recording's.
            let shift = offset_ms - (from_s * 1000.0) as i64;
            let level = eng.ffmpeg().and_then(|ff| sound::measure(ff, &input, work.path()));
            // A window ends in a pause, not in the middle of a word; what comes
            // after it is heard with the next one. Words the app settles are
            // cut by the app.
            let (begin, end) = (run[0].1 - started, last_end - started);
            let first = covered.holes(begin, end).first().map_or(begin, |h| h.0);
            let end = match level.as_ref().filter(|_| !streamed && now - last_end < LIVE_TAIL_MS).and_then(|l| l.pause_in(first - shift, end - shift)) {
                Some(p) if end - (p + shift) >= 1_000 => p + shift,
                _ => end,
            };
            // Only what nobody covered, and only where there is sound: an
            // engine given silence makes words up, or is paid to say nothing.
            let holes = covered.holes(begin, end);
            let quiet = |a: i64, b: i64| level.as_ref().is_some_and(|l| l.within(a - shift, b - shift) == 0);
            let mut got: Result<Vec<Value>, String> = Ok(Vec::new());
            for (a, b, name) in by_turn(&holes, &st["turns"]).into_iter().filter(|h| !quiet(h.0, h.1)) {
                let whole = a <= offset_ms && b >= last_end - started;
                let at = if whole { offset_ms } else { a };
                let secs = if whole { None } else { Some((b - a) as f64 / 1000.0) };
                match transcribe_clip(eng, &input, from_s + (at - offset_ms) as f64 / 1000.0, secs, work.path()) {
                    Ok(segs) => { if let Ok(v) = got.as_mut() { v.extend(stream::said_by(stream::own_segments(t, segs, at), &name)); } }
                    Err(e) => { got = Err(e); break; }
                }
            }
            match got {
                Ok(segs) => {
                    let n = segs.len();
                    let mut shown = Vec::new();
                    update_live(&sdir, &m, |live| {
                        let tr = &mut live["tracks"][t];
                        // The app may have settled some of it while this ran: its words win.
                        let mut cov = covered_of(tr);
                        let theirs = cov.clone();
                        let had = stream::streamed(tr);
                        let mut all = tr["segments"].as_array().cloned().unwrap_or_default();
                        for x in segs {
                            if !(had && theirs.has(stream::mid(&x))) { shown.push(x.clone()); all.push(x); }
                        }
                        tr["segments"] = json!(all);
                        if had {
                            for &(a, b) in &holes { cov.add(a, b); }
                            tr["covered"] = cov.json();
                        }
                        tr["next_seq"] = json!(run.iter().find(|c| c.1 + c.2 - started > end).map_or(last.0 + 1, |c| c.0));
                        tr["through_ms"] = json!(end);
                        tr["windows"] = json!(tr["windows"].as_i64().unwrap_or(0) + 1);
                        if let Some(o) = tr.as_object_mut() { o.remove("error"); o.remove("retry_at"); }
                        if !had { live["engine"] = json!(eng.name().0); }
                    });
                    stream::announce(m["id"].as_str().unwrap_or(""), t, &shown);
                    done += 1;
                    tracing::info!(id = m["id"].as_str().unwrap_or(""), track = %t, window_ms = total, holes = holes.len(), segments = n,
                        secs = tw.elapsed().as_secs_f64(), measured = true, n_considered = run.len(),
                        verdict = "recording_live_transcribed", "recordings: live transcript advanced");
                }
                Err(e) => {
                    tracing::warn!(id = m["id"].as_str().unwrap_or(""), track = %t, error = %e,
                        measured = true, n_considered = run.len(), verdict = "recording_live_failed",
                        "recordings: a live window could not be transcribed; it is retried, and the finished transcript covers it either way");
                    update_live(&sdir, &m, |live| {
                        live["tracks"][t]["error"] = json!(e);
                        live["tracks"][t]["retry_at"] = json!(now + LIVE_RETRY_MS);
                    });
                }
            }
        }
    }
    done
}

static LIVE_UNAVAILABLE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// The `recordings-live` job's tick.
pub async fn live_pending(state: AppState) {
    let Ok(dir) = recordings::folder_path(&state).await else { return };
    let store = state.store.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let (plan, opts) = match store.read() {
            Ok(c) => (Plan::read(&c), options(&c)),
            Err(_) => return 0,
        };
        if !opts.live {
            return 0;
        }
        match ClipEngine::from_plan(&plan) {
            Ok(eng) => {
                LIVE_UNAVAILABLE.lock().unwrap_or_else(|p| p.into_inner()).clear();
                live_tick_in(&dir, &eng, now_ms(), Duration::from_secs(30))
            }
            Err(why) => {
                // Said once per reason, not every tick: an open recording is
                // then transcribed only when it is finished.
                let mut last = LIVE_UNAVAILABLE.lock().unwrap_or_else(|p| p.into_inner());
                if *last != why {
                    tracing::warn!(why = %why, measured = true, n_considered = 0, verdict = "recording_live_unavailable",
                        "recordings: live transcription is on but nothing can transcribe here; recordings are transcribed when they finish, if at all");
                    *last = why;
                }
                0
            }
        }
    })
    .await;
}

/// What a filed recording carries from its session: the live transcript and
/// the notes typed during it.
pub(crate) fn session_extras(sdir: &Path) -> Map<String, Value> {
    let mut out = Map::new();
    // Workers tagged during the recording, and any @worker typed in the notes.
    let mut add: Vec<(String, String)> = read_json(&sdir.join(SEND_TO_FILE)).and_then(|v| v.as_array().cloned()).unwrap_or_default()
        .iter().filter_map(|w| Some((w["worker"].as_str()?.to_string(), w["instructions"].as_str().unwrap_or("").to_string()))).collect();
    if let Ok(n) = std::fs::read_to_string(sdir.join(NOTES_FILE)) {
        let names: Vec<String> = super::conversations::fleet_directory_all().into_iter().map(|f| f.0).collect();
        for w in mentioned_workers(&n, &names) {
            if !add.iter().any(|(x, _)| *x == w) { add.push((w, String::new())); }
        }
    }
    if !add.is_empty() {
        out.insert("send_to".into(), add_send_to(&Value::Null, &add));
    }
    let live = read_live(sdir);
    if live["tracks"].as_object().is_some_and(|t| !t.is_empty()) {
        out.insert("live".into(), live);
    }
    let asks = super::recording_ask::asks_of(sdir);
    if asks.as_array().is_some_and(|a| !a.is_empty()) { out.insert("asks".into(), asks); }
    if let Some(id) = sdir.file_name().and_then(|n| n.to_str()) { stream::forget(id); }
    if let Ok(n) = std::fs::read_to_string(sdir.join(NOTES_FILE)) {
        if !n.trim().is_empty() {
            out.insert("user_notes".into(), json!(n));
        }
    }
    out
}

/// What of a filed recording nobody transcribed while it ran, by track. The
/// silence that fills a pause or a gap is not a hole: whisper writes words
/// into silence.
fn owed_stretches(sidecar: &Value, track: &str, v: &Value) -> Vec<(i64, i64)> {
    let mut cov = covered_of(v);
    if stream::streamed(v) {
        for g in sidecar["session"]["gaps"].as_array().into_iter().flatten().filter(|g| g["track"] == track) {
            let at = g["at_ms"].as_i64().unwrap_or(0);
            cov.add(at, at + g["dur_ms"].as_i64().unwrap_or(0));
        }
    }
    cov.holes(0, sidecar["dur_ms"].as_i64().unwrap_or(0))
}

/// The app's recognizer covered all of it, so it needs no engine here.
pub(crate) fn needs_no_engine(sidecar: &Value) -> bool {
    sidecar["live"]["tracks"].as_object().is_some_and(|t| !t.is_empty()
        && t.iter().all(|(k, v)| stream::streamed(v) && owed_stretches(sidecar, k, v).is_empty()))
}

/// The finished transcript of a recording that was transcribed live: the live
/// pieces plus what they lack, which is every stretch nobody transcribed and
/// every stretch with sound in it and no words (recording_sound.rs). `fresh`
/// on the transcript state (Transcribe again) starts from the audio instead.
/// None when it was not transcribed live, or needs an engine this host lacks.
pub(crate) fn transcribe_with_live(dir: &Path, sidecar: &Value, eng: Option<&ClipEngine>) -> Option<Result<Value, String>> {
    let live_tracks = sidecar["live"]["tracks"].as_object()?.clone();
    if !live_tracks.values().any(|v| v["segments"].as_array().is_some_and(|a| !a.is_empty()) || v["through_ms"].as_i64().unwrap_or(0) > 0
        || stream::streamed(v) || v["turns"].is_array()) {
        return None;
    }
    let t0 = Instant::now();
    let dur = sidecar["dur_ms"].as_i64().unwrap_or(0);
    let fresh = sidecar["transcript"]["fresh"] == true;
    // The last try keeps the words there are and says what is missing.
    let last_try = !fresh && sidecar["transcript"]["attempts"].as_i64().unwrap_or(0) + 1 >= recordings::MAX_TRANSCRIBE_ATTEMPTS;
    let ffmpeg = eng.and_then(|e| e.ffmpeg().map(Path::to_path_buf)).or_else(|| super::file_viewer::find_bin("ffmpeg"));
    let second = eng.and_then(ClipEngine::second);
    let track_files = sidecar["session"]["track_files"].as_object().cloned().unwrap_or_default();
    let mut tracks = live_tracks.clone();
    let (mut filled, mut sound_ms, mut found_ms, mut measured) = (0, 0, 0, 0);
    let mut unheard: Vec<Value> = Vec::new();
    let mut sides = Map::new();
    let mut why: Option<String> = None;
    for (t, v) in live_tracks.iter() {
        // Live windows are a few seconds long, for speed. The finished words of a
        // track the server heard are made again from whole clips; the app's own
        // recognizer hears whole sentences, so its words are kept.
        let again = fresh || (eng.is_some() && ffmpeg.is_some() && !stream::streamed(v));
        let mut all = if again { vec![] } else { v["segments"].as_array().cloned().unwrap_or_default() };
        let owed = if again { vec![(0, dur)] } else { owed_stretches(sidecar, t, v) };
        let Some(input) = track_files.get(t).and_then(Value::as_str).or(sidecar["file"].as_str()).map(|f| dir.join(f)) else { continue };
        if !owed.is_empty() && eng.is_none() { return None; }
        let work = match tempfile::tempdir() { Ok(w) => w, Err(e) => return Some(Err(e.to_string())) };
        let level = ffmpeg.as_deref().and_then(|ff| sound::measure(ff, &input, work.path()));
        let mut want = stream::Ranges::default();
        let wordless = level.as_ref().map(|l| l.unheard(&spans(&all), dur)).unwrap_or_default();
        for &(a, b) in owed.iter().chain(&wordless) { want.add(a, b); }
        let clips: Vec<(i64, i64, String)> = by_turn(&want.list(), &v["turns"]).into_iter().flat_map(|(a, b, name)| {
            level.as_ref().map_or_else(|| vec![(a, b)], |l| l.clips(a, b)).into_iter().map(move |(a, b)| (a, b, name.clone())).collect::<Vec<_>>()
        }).collect();
        let hear = |eng: &ClipEngine, c: &(i64, i64, String)| -> Result<Vec<Segment>, String> {
            let work = tempfile::tempdir().map_err(|e| e.to_string())?;
            let (a, b) = (c.0, c.1);
            let ask = |e: &ClipEngine| transcribe_clip(e, &input, a as f64 / 1000.0, Some((b - a) as f64 / 1000.0), work.path());
            let got = ask(eng)?;
            // Sound and no words: ask another engine before believing it. If
            // that one cannot answer, the first one's answer stands.
            if got.is_empty() && level.as_ref().is_some_and(|l| l.within(a, b) >= sound::OWED_MS) {
                if let Some(Ok(more)) = second.as_ref().map(ask) { return Ok(more); }
            }
            // One word where the app's recognizer heard none is a guess until
            // another engine hears it too.
            if !again && lone_word(&got).is_some() {
                if let Some(Ok(more)) = second.as_ref().map(ask) {
                    if lone_word(&more) != lone_word(&got) {
                        tracing::info!(from_ms = a, to_ms = b, measured = true, n_considered = 2, verdict = "recording_lone_word_dropped",
                            "recordings: one engine heard a single word in a stretch and another did not; it is not a line");
                        return Ok(vec![]);
                    }
                }
            }
            Ok(got)
        };
        'track: for batch in clips.chunks(eng.map_or(1, ClipEngine::at_once)) {
            let Some(eng) = eng else { break };
            let heard: Vec<Result<Vec<Segment>, String>> = if batch.len() == 1 { vec![hear(eng, &batch[0])] } else {
                let hear = &hear;
                std::thread::scope(|s| {
                    let all: Vec<_> = batch.iter().map(|c| s.spawn(move || hear(eng, c))).collect();
                    all.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("the transcription of a clip crashed".into()))).collect()
                })
            };
            for ((a, b, name), got) in batch.iter().zip(heard) {
                match got {
                    Ok(segs) => {
                        if !segs.is_empty() { found_ms += b - a; }
                        all.extend(stream::said_by(stream::own_segments(t, segs, *a), name));
                        filled += 1;
                    }
                    Err(e) if last_try && live_tracks.values().any(|v| !spans(v["segments"].as_array().map_or(&[][..], Vec::as_slice)).is_empty()) => {
                        why = Some(e);
                        // Half of it made again is worse than the live words whole.
                        if again { all = v["segments"].as_array().cloned().unwrap_or_default(); break 'track; }
                    }
                    Err(e) => return Some(Err(format!("the {t} track from {} s, which has no words yet: {e}", a / 1000))),
                }
            }
        }
        if let Some(l) = &level {
            measured += 1;
            sound_ms += l.within(0, dur);
            sides.insert(t.clone(), l.summary());
            unheard.extend(l.unheard(&spans(&all), dur).into_iter()
                .map(|(a, b)| json!({"track": t, "from_ms": a, "to_ms": b, "sound_ms": l.within(a, b)})));
        }
        tracks[t]["segments"] = json!(all);
    }
    let unheard_ms: i64 = unheard.iter().filter_map(|u| u["sound_ms"].as_i64()).sum();
    let segs = merged(&tracks);
    let (engine, model) = eng.map(ClipEngine::name).unwrap_or(("", String::new()));
    let engine = stream::engines(&tracks, engine);
    let mut res = recordings::write_transcript_pub(dir, sidecar, &segs, &engine, if engine == "apple-speech" { "" } else { &model }, Value::Null, t0);
    if let Ok(v) = res.as_mut() {
        // The page's copy: every line with its id and track, and the ones that
        // only repeat the call marked in place of left out.
        let lines = stream::lines(&tracks);
        let hidden = lines.iter().filter(|s| s["echo"] == true).count();
        if let Some(p) = v["segments_file"].as_str().map(|f| dir.join(f)) {
            if let Some(mut j) = read_json(&p) {
                j["segments"] = json!(labelled(&lines, tracks.len() > 1));
                if let Err(e) = write_atomic(&p, &serde_json::to_vec_pretty(&j).unwrap_or_default()) { return Some(Err(e.to_string())); }
            }
        }
        if hidden > 0 { v["echo_lines"] = json!(hidden); }
        // How the words stand against the sound, for the page and for anyone asking.
        v["checked"] = json!({"measured": measured == live_tracks.len(), "sound_ms": sound_ms, "found_ms": found_ms,
            "unheard_ms": unheard_ms, "unheard": unheard, "tracks": sides, "why": why});
        tracing::info!(id = sidecar["id"].as_str().unwrap_or(""), segments = segs.len(), tails = filled, echo_lines = hidden, fresh,
            sound_ms, found_ms, unheard_ms, p50_ms = sidecar["live"]["stream"]["p50_ms"].as_i64(), p95_ms = sidecar["live"]["stream"]["p95_ms"].as_i64(),
            measured = measured == live_tracks.len(), n_considered = live_tracks.len(), verdict = "recording_transcript_from_live",
            "recordings: the finished transcript is the live pieces plus every stretch that had sound and no words");
        v["live"] = json!(!fresh);
    }
    Some(res)
}

/// The words a filed recording had while it ran, for the page until its
/// finished transcript is there.
pub(crate) fn live_lines(sidecar: &Value) -> Vec<Value> {
    let tracks = sidecar["live"]["tracks"].as_object().cloned().unwrap_or_default();
    labelled(&stream::lines(&tracks), tracks.len() > 1)
}

/// The time each line with words in it takes up.
fn spans(lines: &[Value]) -> Vec<(i64, i64)> {
    lines.iter().filter(|s| s["text"].as_str().is_some_and(|t| !t.trim().is_empty()))
        .filter_map(|s| Some((s["from_ms"].as_i64()?, s["to_ms"].as_i64()?))).collect()
}

// ---- routes for the Record tab -----------------------------------------------------

async fn get_live(State(state): State<AppState>, AxPath(id): AxPath<String>) -> Response {
    let dir = match recordings::folder(&state).await { Ok(d) => d, Err(r) => return r };
    let dir = super::recording_sessions::opened_in(dir, &id);
    let sdir = super::recording_sessions::session_dir(&dir, &id);
    if sdir.is_dir() {
        let live = read_live(&sdir);
        let tracks = live["tracks"].as_object().cloned().unwrap_or_default();
        let mut segs = stream::lines(&tracks);
        // The unsettled words too: a page that is polling sees what the others do.
        segs.extend(stream::partials(&id));
        let streaming = tracks.values().any(|t| stream::streaming(t, now_ms()));
        let errors: Vec<Value> = tracks.iter().filter_map(|(t, v)| v["error"].as_str().map(|e| json!({"track": t, "error": e}))).collect();
        return Json(json!({"id": id, "state": "recording", "segments": segs, "errors": errors, "streaming": streaming, "stream": live["stream"], "asks": super::recording_ask::asks_of(&sdir), "tracks": tracks.keys().collect::<Vec<_>>(),
            "through_ms": tracks.values().filter_map(|v| v["through_ms"].as_i64()).min(), "updated_at": live["updated_at"],
            "measured": true, "n_considered": segs.len()})).into_response();
    }
    // Filed already: the finished transcript if there is one, else what was live.
    match recordings::find_sidecar_pub(&dir, &id) {
        Some((_, v)) => {
            let tracks = v["live"]["tracks"].as_object().cloned().unwrap_or_default();
            let segs = stream::lines(&tracks);
            Json(json!({"id": id, "state": "filed", "segments": segs, "transcript": v["transcript"], "measured": true,
                "n_considered": segs.len()})).into_response()
        }
        None => err(StatusCode::NOT_FOUND, "no recording or session with that id"),
    }
}

/// The notes typed in the Record tab during a meeting; replaced whole.
async fn put_notes(State(state): State<AppState>, AxPath(id): AxPath<String>, body: axum::body::Bytes) -> Response {
    if body.len() > MAX_USER_NOTES {
        return err(StatusCode::PAYLOAD_TOO_LARGE, "notes are at most 200 KB");
    }
    let dir = match recordings::folder(&state).await { Ok(d) => d, Err(r) => return r };
    let dir = super::recording_sessions::opened_in(dir, &id);
    let sdir = super::recording_sessions::session_dir(&dir, &id);
    if !sdir.join("manifest.json").is_file() {
        // Filed already: the notes go on the sidecar, and owed notes are rewritten with them.
        let text = String::from_utf8_lossy(&body).to_string();
        return match recordings::find_sidecar_pub(&dir, &id) {
            Some((p, _)) => match recordings::update_sidecar(&p, |v| {
                v["user_notes"] = json!(text);
                if v["notes"]["status"] == "done" { v["notes"]["stale"] = json!(true); }
            }) {
                Ok(_) => Json(json!({"ok": true, "id": id, "on": "recording"})).into_response(),
                Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            },
            None => err(StatusCode::NOT_FOUND, "no recording or session with that id"),
        };
    }
    match write_atomic(&sdir.join(NOTES_FILE), &body) {
        Ok(()) => Json(json!({"ok": true, "id": id, "on": "session", "bytes": body.len()})).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn parse_workers(b: &Value) -> Result<Vec<(String, String)>, String> {
    let names: Vec<String> = super::conversations::fleet_directory_all().into_iter().map(|f| f.0).collect();
    let mut out = Vec::new();
    for w in b["workers"].as_array().cloned().unwrap_or_default() {
        let (n, ins) = match &w {
            Value::String(n) => (n.clone(), String::new()),
            o => (o["worker"].as_str().unwrap_or("").to_string(), o["instructions"].as_str().unwrap_or("").to_string()),
        };
        let n = n.trim().trim_start_matches('@').to_string();
        if !names.contains(&n) {
            return Err(format!("no worker named {n}"));
        }
        out.push((n, ins.chars().take(4000).collect()));
    }
    if out.is_empty() {
        return Err("name at least one worker".into());
    }
    Ok(out)
}

/// Tag workers on a recording in progress: they receive it once it is transcribed.
async fn put_session_send_to(State(state): State<AppState>, AxPath(id): AxPath<String>, Json(b): Json<Value>) -> Response {
    let dir = match recordings::folder(&state).await { Ok(d) => d, Err(r) => return r };
    let dir = super::recording_sessions::opened_in(dir, &id);
    let sdir = super::recording_sessions::session_dir(&dir, &id);
    let list = if b["workers"].as_array().is_some_and(|a| a.is_empty()) { Ok(vec![]) } else { parse_workers(&b) };
    let list = match list { Ok(l) => l, Err(e) => return err(StatusCode::BAD_REQUEST, e) };
    if !sdir.join("manifest.json").is_file() {
        return err(StatusCode::NOT_FOUND, "no recording in progress with that id; use POST /api/recordings/<id>/send");
    }
    let v = json!(list.iter().map(|(w, i)| json!({"worker": w, "instructions": i})).collect::<Vec<_>>());
    match write_atomic(&sdir.join(SEND_TO_FILE), &serde_json::to_vec(&v).unwrap_or_default()) {
        Ok(()) => Json(json!({"ok": true, "id": id, "send_to": v})).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Send a filed recording to workers (now, or once it is transcribed).
async fn send_now(State(state): State<AppState>, AxPath(id): AxPath<String>, Json(b): Json<Value>) -> Response {
    let list = match parse_workers(&b) { Ok(l) => l, Err(e) => return err(StatusCode::BAD_REQUEST, e) };
    let dir = match recordings::folder(&state).await { Ok(d) => d, Err(r) => return r };
    let Some((p, _)) = recordings::find_sidecar_pub(&dir, &id) else { return err(StatusCode::NOT_FOUND, "no recording with that id") };
    if let Err(e) = recordings::update_sidecar(&p, |s| { s["send_to"] = add_send_to(&s["send_to"], &list); }) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    send_pass(&state, &dir).await;
    match recordings::find_sidecar_pub(&dir, &id) {
        Some((_, v)) => Json(json!({"ok": true, "send_to": v["send_to"],
            "waiting": v["transcript"]["status"] != "done"})).into_response(),
        None => err(StatusCode::NOT_FOUND, "the recording went away"),
    }
}

/// Rename a recording, or tick an action item.
async fn edit_recording(State(state): State<AppState>, AxPath(id): AxPath<String>, Json(b): Json<Value>) -> Response {
    let dir = match recordings::folder(&state).await { Ok(d) => d, Err(r) => return r };
    let Some((p, _)) = recordings::find_sidecar_pub(&dir, &id) else { return err(StatusCode::NOT_FOUND, "no recording with that id") };
    let title = b["title"].as_str().map(|t| t.trim().chars().take(200).collect::<String>());
    let done = b["action_done"].as_object().and_then(|o| Some((o.get("index")?.as_u64()? as usize, o.get("done")?.as_bool()?)));
    let block = b["block"].as_object().and_then(|o| Some((o.get("id")?.as_str()?.to_string(), o.get("text")?.as_str()?.to_string())));
    // Who the other side is ("" goes back to the calendar's), and the shape of the notes ("" lets the helper pick).
    let them = b["them"].as_str().map(|t| t.trim().chars().take(80).collect::<String>());
    let format = b["format"].as_str().map(str::to_string);
    if format.as_deref().is_some_and(|f| !f.is_empty() && !super::recording_insights::FORMATS.iter().any(|x| x.0 == f)) {
        return err(StatusCode::BAD_REQUEST, "no notes format with that id");
    }
    if title.is_none() && done.is_none() && block.is_none() && them.is_none() && format.is_none() {
        return err(StatusCode::BAD_REQUEST, "send title, them, format, action_done {index, done}, or block {id, text}");
    }
    let mut refused = None;
    let res = recordings::update_sidecar(&p, |s| {
        if let Some((id, text)) = &block { refused = blocks::edit(&mut s["notes"]["blocks"], id, text).err(); }
        if let Some(t) = &title { s["title"] = json!(t); }
        if let Some(t) = &them { s["them"] = json!(t); }
        if let Some(f) = &format { s["format"] = json!(f); }
        if let Some((i, d)) = done { if s["notes"]["action_items"][i].is_object() { s["notes"]["action_items"][i]["done"] = json!(d); } }
    });
    if let Some(e) = refused {
        return err(StatusCode::BAD_REQUEST, e);
    }
    // The notes file workers read says what the page says.
    if let (Some(_), Ok(v)) = (&block, &res) {
        let n = &v["notes"];
        if let Some(md) = n["md"].as_str() {
            let text = notes_md(v, n["title"].as_str().unwrap_or("Meeting"), n, n["action_items"].as_array().map(Vec::as_slice).unwrap_or(&[]), "");
            if let Err(e) = write_atomic(&dir.join(md), text.as_bytes()) { return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()); }
        }
    }
    match res {
        Ok(v) => Json(json!({"ok": true, "title": v["title"], "notes": v["notes"]})).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Write (or rewrite) a recording's notes now, whatever the option says.
async fn write_notes_now(State(state): State<AppState>, AxPath(id): AxPath<String>) -> Response {
    let dir = match recordings::folder(&state).await { Ok(d) => d, Err(r) => return r };
    let Some((p, v)) = recordings::find_sidecar_pub(&dir, &id) else { return err(StatusCode::NOT_FOUND, "no recording with that id") };
    if v["transcript"]["status"] != "done" {
        return err(StatusCode::CONFLICT, "the transcript is not done yet; notes follow it");
    }
    let organize = state.store.read().map(|c| options(&c).organize).unwrap_or(false);
    let _ = recordings::update_sidecar(&p, |s| { 
        let kept = blocks::yours(&s["notes"]);
        s["notes"] = json!({"status": "pending", "organize": organize, "asked": true, "kept": kept});
    });
    notes_pass(&state, &dir).await;
    match recordings::find_sidecar_pub(&dir, &id) {
        Some((_, v)) => Json(json!({"ok": v["notes"]["status"] == "done", "notes": v["notes"], "about": v["about"]})).into_response(),
        None => err(StatusCode::NOT_FOUND, "the recording went away"),
    }
}

// ---- notes, understanding, the calendar, sending to workers ----------------------

/// Called when a transcript finishes: notes are owed when an option asks, and
/// a recording somebody tagged a worker on is owed to that worker.
pub(crate) fn owe_notes(sidecar: &mut Value, opts: Options) {
    if (opts.notes || opts.organize) && sidecar["notes"].is_null() {
        sidecar["notes"] = json!({"status": "pending", "organize": opts.organize, "write": opts.notes});
    }
}

fn notes_owed(v: &Value) -> bool {
    match v["notes"]["status"].as_str() {
        Some("pending") => true,
        Some("failed") => v["notes"]["attempts"].as_i64().unwrap_or(0) < MAX_NOTES_ATTEMPTS,
        _ => false,
    }
}

/// The finished transcript's lines, without the ones that only repeat the call.
pub(crate) fn transcript_lines(dir: &Path, v: &Value) -> Vec<Value> {
    v["transcript"]["segments_file"].as_str()
        .and_then(|f| read_json(&dir.join(f)))
        .and_then(|j| j["segments"].as_array().cloned())
        .unwrap_or_default().into_iter().filter(|s| s["echo"] != true && s["text"].is_string()).collect()
}

/// The transcript as the helper reads it: each line with its id and time.
fn transcript_text(lines: &[Value]) -> String {
    lines.iter().map(|s| {
        let sec = s["from_ms"].as_i64().unwrap_or(0) / 1000;
        format!("{}[{}:{:02}] {}", s["id"].as_str().map(|i| format!("[{i}] ")).unwrap_or_default(), sec / 60, sec % 60, s["text"].as_str().unwrap_or(""))
    }).collect::<Vec<_>>().join("\n")
}

/// `@name` words in the typed notes that name a worker in `names`.
pub(crate) fn mentioned_workers(text: &str, names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in text.split(|c: char| c.is_whitespace() || ",;()".contains(c)) {
        if let Some(n) = w.strip_prefix('@') {
            let n = n.trim_end_matches(|c: char| ".:!?".contains(c));
            if names.iter().any(|x| x == n) && !out.iter().any(|x| x == n) {
                out.push(n.to_string());
            }
        }
    }
    out
}

fn prompt_for(transcript: &str, user_notes: &str, meeting: &Value, format: &str, fleet: &[(String, Vec<String>, String)]) -> String {
    let mut p = String::from(
        "You turn a meeting recording into notes. Below is the transcript (each line starts with its [id]; You: and Them: are \
         the two sides of a call, or a line starts with the name of who said it), the calendar event it matched if any, and the notes the person typed during \
         it. Write notes the way a careful colleague would: what the meeting was about, what was decided, who \
         will do what. Use the typed notes as the spine and fill them in from the transcript; never invent \
         anything the transcript does not say.\n\n\
         The notes are a list of blocks, each a heading or one short bullet. Put every typed line in as a bullet of its \
         own, word for word, with its number in note_line, and add bullets of your own under it. For each bullet, src \
         lists the ids of the transcript lines it comes from. Chapters are the parts of the meeting in order, three to eight \
         of them, fewer for a short one, each with two to four short points saying what was said in it; topics are at most eight names or subjects someone would search for.\n\nAnswer with ONE JSON object and nothing else:\n\
         {\"title\": \"<a short title for the meeting>\", \"summary\": \"<two to four sentences>\", \
         \"key_points\": [\"...\"], \"blocks\": [{\"kind\": \"heading|bullet\", \"text\": \"...\", \"note_line\": <number or null>, \"src\": [\"<line id>\"]}], \"decisions\": [\"...\"], \
         \"chapters\": [{\"title\": \"<two to six words>\", \"src\": \"<id of the line it starts at>\", \"points\": [\"<one short line>\"]}], \"topics\": [\"<one to three words>\"], \
         \"action_items\": [{\"text\": \"...\", \"owner\": \"<a person's name, or empty>\"}], \
         \"format\": \"<id>\", \"workers\": [\"<worker name>\"], \"groups\": [\"<group name>\"], \"why\": \"<one sentence>\"}\n\n\
         For workers and groups, choose ONLY names from the fleet list below, and only those this meeting is \
         actually about (they are suggested to the person, who decides); an empty list is a fine answer.\n\n\
         Fleet (name | groups | what it does):\n",
    );
    for (n, g, d) in fleet {
        p.push_str(&format!("- {n} | {} | {}\n", g.join(","), d.chars().take(200).collect::<String>()));
    }
    if meeting.is_object() {
        p.push_str(&format!("\nCalendar event: {}\n", meeting));
    }
    if let Some(n) = meeting["with"].as_str() {
        p.push_str(&format!("\nThem: is one person, {n}. Use that name in the notes, never \"Them\".\n"));
    }
    p.push_str(&format!("\n{}\n", super::recording_insights::format_ask(format)));
    p.push_str("\nTyped notes:\n");
    let typed = blocks::typed_lines(user_notes);
    if typed.is_empty() { p.push_str("(none)"); }
    for (i, t) in typed.iter().enumerate() { p.push_str(&format!("{i}: {}\n", t.text)); }
    p.push_str("\n\nTranscript:\n");
    p.push_str(transcript);
    p
}

/// The first JSON object in a model's answer.
pub(crate) fn parse_answer(s: &str) -> Option<Value> {
    let a = s.find('{')?;
    let b = s.rfind('}')?;
    serde_json::from_str(&s[a..=b]).ok()
}

/// Action items as {text, owner, done}, from either shape a model answers in.
fn action_items(a: &Value) -> Vec<Value> {
    a["action_items"].as_array().map(|x| x.iter().filter_map(|i| match i {
        Value::String(t) => Some(json!({"text": t, "owner": "", "done": false})),
        Value::Object(o) => o.get("text").and_then(Value::as_str).map(|t| json!({"text": t,
            "owner": o.get("owner").and_then(Value::as_str).unwrap_or(""), "done": false})),
        _ => None,
    }).collect()).unwrap_or_default()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|x| x.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default()
}

fn notes_md(sidecar: &Value, title: &str, a: &Value, items: &[Value], user_notes: &str) -> String {
    let mut s = format!("# {title}\n\n");
    s.push_str(&format!("Recorded {} · {}\n", sidecar["recorded_at_local"].as_str().unwrap_or(""), sidecar["file"].as_str().unwrap_or("")));
    let people = strings(&sidecar["meeting"]["attendees"]);
    if !people.is_empty() {
        s.push_str(&format!("Participants: {}\n", people.join(", ")));
    }
    s.push('\n');
    if let Some(sum) = a["summary"].as_str() { s.push_str(&format!("{sum}\n\n")); }
    let kp = strings(&a["key_points"]);
    if !kp.is_empty() {
        s.push_str("## Key points\n\n");
        for k in kp { s.push_str(&format!("- {k}\n")); }
        s.push('\n');
    }
    let ch = a["chapters"].as_array().filter(|c| !c.is_empty());
    if let Some(ch) = ch {
        s.push_str("## Chapters\n\n");
        for c in ch {
            let sec = c["at_ms"].as_i64().unwrap_or(0) / 1000;
            s.push_str(&format!("- {}:{:02} {}\n", sec / 60, sec % 60, c["title"].as_str().unwrap_or("")));
            for p in strings(&c["points"]) { s.push_str(&format!("  - {p}\n")); }
        }
        s.push('\n');
    }
    let own = blocks::markdown(&a["blocks"]);
    if !own.is_empty() { s.push_str(&own); s.push('\n'); } else if let Some(n) = a["notes_md"].as_str() { s.push_str(n.trim()); s.push_str("\n\n"); }
    let dec = strings(&a["decisions"]);
    if !dec.is_empty() {
        s.push_str("## Decisions\n\n");
        for d in dec { s.push_str(&format!("- {d}\n")); }
        s.push('\n');
    }
    if !items.is_empty() {
        s.push_str("## Action items\n\n");
        for i in items {
            let o = i["owner"].as_str().unwrap_or("");
            s.push_str(&format!("- [ ] {}{}\n", i["text"].as_str().unwrap_or(""), if o.is_empty() { String::new() } else { format!(" ({o})") }));
        }
        s.push('\n');
    }
    // Blocks hold every typed line already.
    if own.is_empty() && !user_notes.trim().is_empty() {
        s.push_str("## Your notes, as typed\n\n");
        s.push_str(user_notes.trim());
        s.push('\n');
    }
    s
}

/// The calendar event a recording overlaps most: amux's own events and every
/// connected Google account. At least half the recording, or ten minutes, must
/// fall inside it.
pub(crate) async fn meeting_for(state: &AppState, start_ms: i64, end_ms: i64) -> Option<Value> {
    use chrono::{DateTime, TimeZone, Utc};
    let to_dt = |ms: i64| Utc.timestamp_millis_opt(ms).single();
    let (s, e) = (to_dt(start_ms - 30 * 60_000)?, to_dt(end_ms + 30 * 60_000)?);
    let parse = |t: &str| -> Option<i64> {
        DateTime::parse_from_rfc3339(t).map(|d| d.timestamp_millis()).ok()
            .or_else(|| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S").ok()
                .or_else(|| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M").ok())
                .and_then(|n| chrono::Local.from_local_datetime(&n).single()).map(|d| d.timestamp_millis()))
    };
    let mut cands: Vec<Value> = Vec::new();
    if let Ok(c) = state.store.read() {
        if let Ok(mut q) = c.prepare("SELECT id, title, start, end, location, description FROM cal_events WHERE deleted IS NULL AND all_day=0") {
            let rows = q.query_map([], |r| Ok(json!({"source": "amux", "id": r.get::<_, String>(0)?, "title": r.get::<_, String>(1)?,
                "start": r.get::<_, String>(2)?, "end": r.get::<_, Option<String>>(3)?, "location": r.get::<_, Option<String>>(4)?,
                "description": r.get::<_, Option<String>>(5)?, "attendees": []})));
            if let Ok(rows) = rows { cands.extend(rows.flatten()); }
        }
    }
    let (g, _) = super::gcal::events_between(state, &s.to_rfc3339(), &e.to_rfc3339()).await;
    for ev in g {
        if ev["all_day"] == true || ev["status"] == "cancelled" { continue; }
        let attendees: Vec<String> = ev["attendees"].as_array().map(|a| a.iter().filter_map(|x| {
            x.as_str().map(str::to_string).or_else(|| x["displayName"].as_str().or(x["display_name"].as_str()).or(x["email"].as_str()).map(str::to_string))
        }).collect()).unwrap_or_default();
        cands.push(json!({"source": "google", "id": ev["event_id"], "title": ev["title"], "start": ev["start_time"], "end": ev["end_time"],
            "location": ev["location"], "meeting_url": ev["meeting_url"], "organizer": ev["organizer"], "attendees": attendees,
            "with": super::recording_insights::only_other(&ev["attendees"]),
            "calendar": ev["calendar_name"], "html_link": ev["html_link"]}));
    }
    let dur = (end_ms - start_ms).max(1);
    let mut best: Option<(i64, Value)> = None;
    for c in cands {
        let (Some(cs), Some(ce)) = (c["start"].as_str().and_then(parse), c["end"].as_str().and_then(parse)) else { continue };
        let overlap = end_ms.min(ce) - start_ms.max(cs);
        if overlap <= 0 || (overlap * 2 < dur && overlap < 10 * 60_000) { continue; }
        if best.as_ref().is_none_or(|(o, _)| overlap > *o) {
            best = Some((overlap, c));
        }
    }
    best.map(|(_, c)| c)
}

/// Write the owed notes of every recording in `dir`: the calendar event, the
/// notes, the suggested workers, and (organize on) the group channel posts.
pub async fn notes_pass(state: &AppState, dir: &Path) -> usize {
    let d = dir.to_path_buf();
    let owed: Vec<(PathBuf, Value)> = tokio::task::spawn_blocking(move || {
        recordings::read_sidecars(&d).into_iter().filter(|(_, v)| v["transcript"]["status"] == "done" && notes_owed(v)).collect()
    }).await.unwrap_or_default();
    let mut done = 0;
    if !owed.is_empty() {
        let fleet = super::conversations::fleet_directory();
        for (path, v) in owed {
            if write_notes_one(state, dir, &path, &v, &fleet).await {
                done += 1;
            }
        }
    }
    send_pass(state, dir).await;
    done
}

async fn write_notes_one(state: &AppState, dir: &Path, path: &Path, v: &Value, fleet: &[(String, Vec<String>, String)]) -> bool {
    let id = v["id"].as_str().unwrap_or("").to_string();
    let attempts = v["notes"]["attempts"].as_i64().unwrap_or(0) + 1;
    let organize = v["notes"]["organize"].as_bool().unwrap_or(false);
    let user_notes = v["user_notes"].as_str().unwrap_or("").to_string();
    let lines = transcript_lines(dir, v);
    let transcript = transcript_text(&lines);
    // The calendar first: its title and people name the meeting in the notes.
    let start = v["started_at"].as_i64().unwrap_or(0);
    let meeting = if v["meeting"].is_object() { v["meeting"].clone() } else {
        meeting_for(state, start, start + v["dur_ms"].as_i64().unwrap_or(0)).await.unwrap_or(Value::Null)
    };
    if transcript.trim().is_empty() && user_notes.trim().is_empty() {
        let _ = recordings::update_sidecar(path, |s| {
            s["notes"] = json!({"status": "skipped", "why": "nothing was said and nothing was typed"});
            if meeting.is_object() { s["meeting"] = meeting.clone(); }
        });
        return false;
    }
    // A name somebody typed for the other side wins over the calendar's.
    let mut asked = meeting.clone();
    if let Some(n) = v["them"].as_str().filter(|n| !n.is_empty()) { asked["with"] = json!(n); }
    let t0 = Instant::now();
    let answer = super::lookup::helper_answer(&prompt_for(&transcript, &user_notes, &asked, v["format"].as_str().unwrap_or(""), fleet)).await;
    let parsed = match answer {
        Ok((model, text)) => parse_answer(&text).map(|a| (model, a)).ok_or_else(|| format!("the helper's answer was not JSON: {}", text.chars().take(200).collect::<String>())),
        Err((_, e)) => Err(e),
    };
    let (model, mut a) = match parsed {
        Ok(x) => x,
        Err(e) => {
            tracing::warn!(id, attempts, error = %e, measured = true, n_considered = 1, verdict = "recording_notes_failed",
                "recordings: meeting notes could not be written; retried on the next pass");
            let _ = recordings::update_sidecar(path, |s| {
                s["notes"]["status"] = json!("failed"); s["notes"]["error"] = json!(e); s["notes"]["attempts"] = json!(attempts);
                if meeting.is_object() { s["meeting"] = meeting.clone(); }
            });
            return false;
        }
    };
    let title = v["title"].as_str().filter(|t| !t.is_empty()).map(str::to_string)
        .or_else(|| meeting["title"].as_str().filter(|t| !t.is_empty()).map(str::to_string))
        .or_else(|| a["title"].as_str().map(str::to_string)).unwrap_or_else(|| "Meeting".into());
    let items = action_items(&a);
    let kept = blocks::yours(&v["notes"]);
    if a["blocks"].as_array().is_some_and(|b| !b.is_empty()) || !kept.is_empty() {
        a["blocks"] = json!(blocks::checked(&a["blocks"], &blocks::typed_lines(&user_notes), &lines, &kept));
    }
    a["chapters"] = json!(super::recording_insights::chapters(&a["chapters"], &lines));
    let topics: Vec<String> = strings(&a["topics"]).into_iter().take(8).collect();
    let mut sc = v.clone();
    if meeting.is_object() { sc["meeting"] = meeting.clone(); }
    let base = v["file"].as_str().and_then(|f| f.rsplit_once('.')).map(|(b, _)| b.to_string()).unwrap_or_else(|| id.clone());
    let md_name = format!("{base}.notes.md");
    if let Err(e) = write_atomic(&dir.join(&md_name), notes_md(&sc, &title, &a, &items, &user_notes).as_bytes()) {
        let _ = recordings::update_sidecar(path, |s| { s["notes"]["status"] = json!("failed"); s["notes"]["error"] = json!(e.to_string()); s["notes"]["attempts"] = json!(attempts); });
        return false;
    }
    // Only real names survive: a model's guess at a worker that does not exist files nothing.
    let names: Vec<&str> = fleet.iter().map(|f| f.0.as_str()).collect();
    let groups: Vec<String> = fleet.iter().flat_map(|f| f.1.clone()).collect();
    let workers: Vec<String> = strings(&a["workers"]).into_iter().filter(|w| names.contains(&w.as_str())).collect();
    let mut gs: Vec<String> = strings(&a["groups"]).into_iter().map(|g| g.to_lowercase()).filter(|g| groups.contains(g)).collect();
    gs.sort();
    gs.dedup();
    let summary = a["summary"].as_str().unwrap_or("").to_string();
    let about = json!({"title": title, "summary": summary, "workers": workers, "groups": gs, "why": a["why"], "filed": organize});
    let _ = recordings::update_sidecar(path, |s| {
        s["notes"] = json!({"status": "done", "md": md_name, "title": title, "summary": summary, "key_points": strings(&a["key_points"]), "blocks": a["blocks"],
            "chapters": a["chapters"], "topics": topics, "decisions": strings(&a["decisions"]), "action_items": items, "model": model, "attempts": attempts,
            "format": super::recording_insights::format_id(&a["format"]),
            "secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0, "finished_at": now_ms()});
        s["about"] = about.clone();
        if meeting.is_object() { s["meeting"] = meeting.clone(); }
    });
    tracing::info!(id, model = %model, calendar = meeting.is_object(), secs = t0.elapsed().as_secs_f64(), measured = true, n_considered = 1,
        verdict = "recording_notes_written", "recordings: meeting notes written");
    if organize && (!workers.is_empty() || !gs.is_empty()) {
        let mut posted = 0;
        for g in &gs {
            let body = format!("Meeting filed here: **{title}**\n\n{summary}\n\nWorkers it concerns: {}. Notes: {md_name}",
                if workers.is_empty() { "none named".to_string() } else { workers.join(", ") });
            if super::conversations::recorder_post(state, g, &body).await.is_ok() {
                posted += 1;
            }
        }
        tracing::info!(id, workers = ?workers, groups = ?gs, posted, measured = true, n_considered = fleet.len(),
            verdict = "recording_filed_with_workers", "recordings: a meeting was filed with the workers and groups it concerns");
    }
    true
}

/// What a tagged worker receives: what the meeting was and where its files
/// are, and to handle it as fits the worker's own role.
fn send_text(dir: &Path, v: &Value, instructions: &str) -> String {
    let abs = |f: Option<&str>| f.map(|f| dir.join(f).display().to_string());
    let title = v["title"].as_str().or(v["notes"]["title"].as_str()).or(v["meeting"]["title"].as_str()).unwrap_or("A recording");
    let dur = v["dur_ms"].as_i64().unwrap_or(0) / 1000;
    let mut s = format!("A recording for you, sent from the Record tab: {title}\n\n");
    s.push_str(&format!("When: {} ({}m {:02}s)\n", v["recorded_at_local"].as_str().unwrap_or(""), dur / 60, dur % 60));
    let people = strings(&v["meeting"]["attendees"]);
    s.push_str(&format!("Participants: {}\n", if people.is_empty() { "not known (no calendar event matched)".to_string() } else { people.join(", ") }));
    if let Some(m) = v["meeting"]["title"].as_str() {
        s.push_str(&format!("Calendar event: {m}{}\n", v["meeting"]["meeting_url"].as_str().map(|u| format!(" ({u})")).unwrap_or_default()));
    }
    if let Some(p) = abs(v["file"].as_str()) { s.push_str(&format!("{}: {p}\n", if v["media"] == "video" { "Video with sound" } else { "Audio" })); }
    for (t, f) in v["session"]["track_files"].as_object().cloned().unwrap_or_default() {
        if let Some(p) = abs(f.as_str()) { s.push_str(&format!("Audio, {} only: {p}\n", if t == "system" { "the other side" } else { "the microphone" })); }
    }
    if let Some(p) = abs(v["transcript"]["md"].as_str()) { s.push_str(&format!("Transcript: {p}\n")); }
    if let Some(p) = abs(v["notes"]["md"].as_str()) { s.push_str(&format!("Meeting notes: {p}\n")); }
    if let Some(sum) = v["notes"]["summary"].as_str() { s.push_str(&format!("\nSummary: {sum}\n")); }
    if !instructions.trim().is_empty() {
        s.push_str(&format!("\nThe owner's instructions for you: {}\n", instructions.trim()));
    }
    s.push_str("\nHandle it as fits your role: for example, catalogue the meeting in your own directory with its transcript, \
        date and participants, and follow up on anything in it that is yours. Reply here with what you did.");
    s
}

/// Deliver every recording that is owed to a worker: after its transcript,
/// and after its notes when notes are being written (not forever: a failed
/// or skipped note does not hold it).
pub(crate) async fn send_pass(state: &AppState, dir: &Path) -> usize {
    let d = dir.to_path_buf();
    let owed: Vec<(PathBuf, Value)> = tokio::task::spawn_blocking(move || {
        recordings::read_sidecars(&d).into_iter().filter(|(_, v)| {
            v["transcript"]["status"] == "done" && v["notes"]["status"] != "pending"
                && !(v["notes"]["status"] == "failed" && notes_owed(v))
                && v["send_to"].as_array().is_some_and(|a| a.iter().any(|w| w["state"].is_null()))
        }).collect()
    }).await.unwrap_or_default();
    let mut sent = 0;
    let routable: Vec<String> = super::conversations::fleet_directory().into_iter().map(|f| f.0).collect();
    for (path, v) in owed {
        let id = v["id"].as_str().unwrap_or("").to_string();
        let list = v["send_to"].as_array().cloned().unwrap_or_default();
        let mut out = Vec::new();
        for w in list {
            if !w["state"].is_null() { out.push(w); continue; }
            let name = w["worker"].as_str().unwrap_or("").to_string();
            let text = send_text(dir, &v, w["instructions"].as_str().unwrap_or(""));
            // A Messages worker gets it in its thread, as the owner (two-way: it
            // answers there); an isolated worker by a direct owner send.
            let res = if routable.contains(&name) {
                super::conversations::owner_post_to_worker(state, &name, &text).await
            } else {
                super::conversations::owner_send_direct(state, &name, &text).await
            };
            let (st, err) = match res { Ok(s) => (s, Value::Null), Err(e) => ("failed".to_string(), json!(e)) };
            if st == "failed" {
                tracing::warn!(id, worker = %name, error = %err, measured = true, n_considered = 1, verdict = "recording_send_failed",
                    "recordings: a recording could not be sent to the worker it was tagged for");
            } else {
                sent += 1;
                tracing::info!(id, worker = %name, state = %st, measured = true, n_considered = 1, verdict = "recording_sent_to_worker",
                    "recordings: a recording was sent to the worker it was tagged for");
            }
            let mut w2 = w.clone();
            w2["state"] = json!(st);
            w2["at"] = json!(now_ms());
            if !err.is_null() { w2["error"] = err; }
            out.push(w2);
        }
        let _ = recordings::update_sidecar(&path, |s| { s["send_to"] = json!(out); });
    }
    sent
}

/// Add workers to a recording's send list (existing entries keep their state).
pub(crate) fn add_send_to(list: &Value, add: &[(String, String)]) -> Value {
    let mut out: Vec<Value> = list.as_array().cloned().unwrap_or_default();
    for (w, ins) in add {
        match out.iter_mut().find(|x| x["worker"] == w.as_str()) {
            Some(x) if x["state"].is_null() => { if !ins.is_empty() { x["instructions"] = json!(ins); } }
            Some(x) => { // sent already: a second send is a new entry
                if !ins.is_empty() && x["instructions"] != json!(ins) {
                    out.push(json!({"worker": w, "instructions": ins}));
                }
            }
            None => out.push(json!({"worker": w, "instructions": ins})),
        }
    }
    json!(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_tracks_merge_on_one_timeline_labelled_by_side() {
        let tracks = json!({
            "mic": {"segments": [{"from_ms": 0, "to_ms": 2000, "text": "hello"}, {"from_ms": 2000, "to_ms": 4000, "text": "  "},
                                 {"from_ms": 9000, "to_ms": 9500, "text": "bye"}]},
            "system": {"segments": [{"from_ms": 4000, "to_ms": 6000, "text": "hi there"}, {"from_ms": 6000, "to_ms": 8000, "text": ""}]},
        });
        let m = merged(tracks.as_object().unwrap());
        let texts: Vec<&str> = m.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["You: hello", "Them: hi there", "You: bye"], "a window with no words is no line");
        let one = json!({"mic": {"segments": [{"from_ms": 0, "to_ms": 1, "text": "solo"}]}});
        assert_eq!(merged(one.as_object().unwrap())[0].text, "solo", "one track has no labels");
    }

    #[test]
    fn the_picture_of_a_meeting_is_never_transcribed() {
        let d = tempfile::tempdir().unwrap();
        let sdir = d.path().join(".sessions/sess-live");
        for t in ["mic", "video"] {
            std::fs::create_dir_all(sdir.join(t)).unwrap();
            std::fs::write(sdir.join(t).join("00000000.chunk"), b"x").unwrap();
        }
        let piece = json!({"0": {"start_ms": 1000, "dur_ms": 20_000}});
        std::fs::write(sdir.join("manifest.json"), json!({"id": "sess-live", "state": "open", "started_at": 1000, "chunk_kind": "segment",
            "tracks": ["mic", "video"], "chunks": {"mic": piece, "video": piece}}).to_string()).unwrap();
        // An engine that cannot run marks every track it was asked to read.
        let eng = ClipEngine::Cloud { ffmpeg: None, chain: Vec::new(), vocab: String::new() };
        live_tick_in(d.path(), &eng, 100_000, Duration::from_secs(5));
        let live = read_live(&sdir);
        assert!(live["tracks"]["mic"]["error"].is_string(), "the sound was read: {live}");
        assert!(live["tracks"].get("video").is_none(), "the picture was not: {live}");
    }

    #[test]
    fn a_model_answer_is_read_from_its_json_even_with_words_around_it() {
        let a = parse_answer("Sure! ```json\n{\"title\": \"Q4 plan\", \"workers\": [\"amux\"]}\n```").unwrap();
        assert_eq!(a["title"], "Q4 plan");
        assert!(parse_answer("no json here").is_none());
    }

    #[test]
    fn notes_are_owed_only_when_an_option_asks_and_only_once() {
        let mut v = json!({});
        owe_notes(&mut v, Options { live: true, notes: false, organize: false });
        assert!(v["notes"].is_null(), "both options off: nothing is owed");
        owe_notes(&mut v, Options { live: true, notes: true, organize: false });
        assert!(notes_owed(&v));
        v["notes"]["status"] = json!("done");
        owe_notes(&mut v, Options { live: true, notes: true, organize: true });
        assert_eq!(v["notes"]["status"], "done", "done notes are not owed again");
        assert!(!notes_owed(&v));
    }

    #[test]
    fn the_prompt_lists_only_the_fleet_and_says_to_choose_from_it() {
        let fleet = vec![("amux".to_string(), vec!["amux".to_string()], "Builds amux".to_string())];
        let p = prompt_for("[0:00] You: we need the board fixed", "", &json!({"title": "Sync", "attendees": ["Ann"], "with": "Ann"}), "standup", &fleet);
        assert!(p.contains("Them: is one person, Ann") && p.contains("Standup notes"));
        assert!(p.contains("- amux | amux | Builds amux") && p.contains("choose ONLY names from the fleet list"));
        assert!(p.contains("Calendar event:") && p.contains("Ann"));
        assert!(!prompt_for("x", "", &Value::Null, "", &fleet).contains("Calendar event:"));
    }

    #[test]
    fn at_names_in_typed_notes_pick_real_workers_only_once() {
        let names = vec!["mxp-presales".to_string(), "amux".to_string()];
        assert_eq!(mentioned_workers("send to @mxp-presales, and @mxp-presales. also @nobody @amux:", &names), ["mxp-presales", "amux"]);
        assert!(mentioned_workers("email me at a@b.com", &names).is_empty());
    }

    #[test]
    fn a_send_list_keeps_sent_entries_and_adds_new_ones() {
        let l = add_send_to(&Value::Null, &[("a".into(), "catalogue it".into())]);
        assert_eq!(l[0]["instructions"], "catalogue it");
        let mut sent = l.clone();
        sent[0]["state"] = json!("posted");
        let again = add_send_to(&sent, &[("a".into(), String::new()), ("b".into(), String::new())]);
        let arr = again.as_array().unwrap();
        assert_eq!(arr.len(), 2, "a repeat with no new instructions is not sent twice: {again}");
        assert_eq!(arr[0]["state"], "posted");
    }

    #[test]
    fn action_items_read_in_either_shape() {
        let a = json!({"action_items": ["call Ann", {"text": "ship it", "owner": "Owner"}, 3]});
        let i = action_items(&a);
        assert_eq!(i.len(), 2);
        assert_eq!(i[1]["owner"], "Owner");
        assert_eq!(i[0]["done"], false);
    }

    /// A stand-in engine: it notes each stretch it was asked for and hears two words.
    fn fake_engine(d: &Path) -> (ClipEngine, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let log = d.join("asked.log");
        let write = |name: &str, body: String| {
            let p = d.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let ffmpeg = write("ff", format!("#!/bin/sh\ncase \"$*\" in *'-f s16le'*) for o; do :; done; cp '{}' \"$o\"; exit;; esac\nss=0; t=end\nwhile [ $# -gt 1 ]; do case $1 in -ss) ss=$2;; -to) t=$(awk -v a=$2 -v b=$ss 'BEGIN{{printf \"%.3f\", a-b}}');; esac; shift; done\necho \"$ss $t\" >> '{}'\n: > \"$1\"\n", d.join("level.s16").display(), log.display()));
        let bin = write("wh", "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -of ] && of=$2; shift; done\necho '{\"transcription\":[{\"offsets\":{\"from\":0,\"to\":800},\"text\":\" server words\"}]}' > \"$of.json\"\n".into());
        (ClipEngine::Local { ffmpeg, tr: Transcriber { bin, model: d.join("ggml-small.bin"), threads: 1 } }, log)
    }

    #[test]
    fn the_finished_transcript_fills_only_the_stretches_nobody_heard() {
        let d = tempfile::tempdir().unwrap();
        let (eng, log) = fake_engine(d.path());
        std::fs::write(d.path().join("a-mic.m4a"), b"x").unwrap();
        let mut side = json!({"id": "a", "file": "a.m4a", "started_at": "2026-12-21T10:00:00", "dur_ms": 60_000,
            "session": {"track_files": {"mic": "a-mic.m4a"}, "gaps": [{"track": "mic", "at_ms": 30_000, "dur_ms": 10_000}]},
            "live": {"tracks": {"mic": {"stream_at": 1, "covered": [[0, 12_000], [20_000, 30_000], [40_000, 60_000]],
                "segments": [{"id": "mic-0-1", "rev": 1, "from_ms": 500, "to_ms": 4000, "text": "app words"}]}}}});
        assert!(!needs_no_engine(&side));
        let v = transcribe_with_live(d.path(), &side, Some(&eng)).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "12.000 8.000\n", "one hole, and the pause is not one");
        let j = read_json(&d.path().join(v["segments_file"].as_str().unwrap())).unwrap();
        let got: Vec<(&str, &str, i64)> = j["segments"].as_array().unwrap().iter().map(|s| (s["id"].as_str().unwrap(), s["track"].as_str().unwrap(), s["from_ms"].as_i64().unwrap())).collect();
        assert_eq!(got, [("mic-0-1", "mic", 500), ("w-mic-12000", "mic", 12_000)]);
        assert_eq!(v["engine"], "apple-speech, whisper.cpp");
        // Heard to the end by the app: nothing to run, engine or none.
        side["live"]["tracks"]["mic"]["covered"] = json!([[0, 30_000], [40_000, 60_000]]);
        assert!(needs_no_engine(&side));
        let v = transcribe_with_live(d.path(), &side, None).unwrap().unwrap();
        assert_eq!(v["engine"], "apple-speech");
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
    }

    /// Sound for the stand-in ffmpeg: (seconds, loud) runs at 8 kHz.
    fn set_level(d: &Path, runs: &[(usize, bool)]) {
        let pcm: Vec<u8> = runs.iter().flat_map(|&(s, on)| vec![if on { 3_000i16 } else { 0 }; s * 8_000]).flat_map(i16::to_le_bytes).collect();
        std::fs::write(d.join("level.s16"), pcm).unwrap();
    }

    /// The 27-minute call of 2026-12-24: the app's recognizer said it had
    /// covered the other side to the end, with no words after 3:21.
    #[test]
    fn sound_the_app_called_covered_with_no_words_is_transcribed_when_filed() {
        let d = tempfile::tempdir().unwrap();
        let (eng, log) = fake_engine(d.path());
        std::fs::write(d.path().join("c.system.m4a"), b"x").unwrap();
        set_level(d.path(), &[(10, true), (20, false), (20, true), (10, false)]);
        let mut side = json!({"id": "c", "file": "c.m4a", "started_at": 0, "dur_ms": 60_000,
            "session": {"track_files": {"system": "c.system.m4a"}, "gaps": []},
            "live": {"tracks": {"system": {"stream_at": 1, "covered": [[0, 60_000]],
                "segments": [{"id": "system-0-1", "rev": 1, "from_ms": 0, "to_ms": 10_000, "text": "app words"}]}}}});
        let v = transcribe_with_live(d.path(), &side, Some(&eng)).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "29.800 20.400\n", "the sound, and none of the silence");
        assert_eq!(v["checked"]["sound_ms"], 30_000);
        assert_eq!(v["checked"]["found_ms"], 20_400);
        assert_eq!(v["checked"]["tracks"]["system"]["last_ms"], 50_000);
        // The stand-in's line is 0.8 s long, so most of that sound still has no words, and the transcript says so.
        assert_eq!(v["checked"]["unheard"][0]["track"], "system");
        assert!(v["checked"]["unheard_ms"].as_i64().unwrap() > 18_000, "{v}");
        // Transcribe again starts from the audio: the app's words are not kept.
        side["transcript"] = json!({"status": "pending", "fresh": true});
        let v = transcribe_with_live(d.path(), &side, Some(&eng)).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().skip(1).collect::<Vec<_>>(), ["0 10.200", "29.800 20.400"]);
        assert_eq!((v["engine"].as_str(), v["live"].as_bool()), (Some("whisper.cpp"), Some(false)));
    }

    /// Live windows are short; the finished words come from whole clips.
    #[test]
    fn a_track_the_server_heard_live_is_made_again_from_the_audio_when_filed() {
        let d = tempfile::tempdir().unwrap();
        let (eng, log) = fake_engine(d.path());
        std::fs::write(d.path().join("r.m4a"), b"x").unwrap();
        set_level(d.path(), &[(20, true), (10, false)]);
        let side = json!({"id": "r", "file": "r.m4a", "started_at": 0, "dur_ms": 30_000,
            "live": {"tracks": {"mic": {"through_ms": 30_000, "segments": [{"from_ms": 0, "to_ms": 4_000, "text": "chopped", "by": "server"}]}}}});
        assert_eq!(live_lines(&side)[0]["text"], "chopped", "shown until the finished one is there");
        let v = transcribe_with_live(d.path(), &side, Some(&eng)).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "0 20.200\n", "one whole clip");
        let j = read_json(&d.path().join(v["segments_file"].as_str().unwrap())).unwrap();
        assert_eq!(j["segments"].as_array().unwrap().len(), 1);
        assert_eq!(j["segments"][0]["text"], "server words");
    }

    #[test]
    fn the_spellings_read_back_are_not_words_anybody_said() {
        let vocab = "Spell these terms EXACTLY as written: Mixpeek, Batch, MVS, Kubernetes, GS12, WisprFlow";
        assert!(only_vocab("Mixpeek. Batch. MVS. Kubernetes. GS12. WisprFlow.", vocab));
        assert!(!only_vocab("Mixpeek runs the batch on MVS for Kubernetes.", vocab), "a sentence about them");
        assert!(only_vocab("mixpeek", vocab), "one name alone is asked again too");
        assert!(!only_vocab("", vocab));
    }

    #[test]
    fn a_lone_word_is_compared_without_case_or_punctuation() {
        let said = |t: &str| vec![Segment { from_ms: 0, to_ms: 900, text: t.into() }];
        assert_eq!(lone_word(&said("Yeah.")), lone_word(&said("yeah")));
        assert_ne!(lone_word(&said("hacer")), lone_word(&said("mixpeek")));
        assert_ne!(lone_word(&said("hacer")), lone_word(&[]), "the other engine heard nothing");
        for t in ["", "...", "I get it"] {
            assert_eq!(lone_word(&said(t)), None, "{t}");
        }
    }

    #[test]
    fn the_name_of_a_sound_is_not_a_line() {
        for t in ["<noise>", "[BLANK_AUDIO]", " (music) ", "<noise> [cough]."] {
            assert!(only_tags(t), "{t}");
        }
        for t in ["", "...", "Yeah. <noise>", "[laughs] I get it", "a < b", "<noise", "42"] {
            assert!(!only_tags(t), "{t}");
        }
    }

    #[test]
    fn an_engine_that_is_down_does_not_cost_the_words_there_are() {
        let d = tempfile::tempdir().unwrap();
        let (ok, _) = fake_engine(d.path());
        let ff = ok.ffmpeg().unwrap().to_path_buf();
        let down = ClipEngine::Cloud { ffmpeg: Some(ff), chain: Vec::new(), vocab: String::new() };
        std::fs::write(d.path().join("e.m4a"), b"x").unwrap();
        set_level(d.path(), &[(30, true)]);
        let mut side = json!({"id": "e", "file": "e.m4a", "started_at": 0, "dur_ms": 30_000, "transcript": {"attempts": 0},
            "live": {"tracks": {"mic": {"through_ms": 30_000, "segments": [{"from_ms": 0, "to_ms": 10_000, "text": "kept", "by": "server"}]}}}});
        assert!(transcribe_with_live(d.path(), &side, Some(&down)).unwrap().is_err(), "tried again first");
        side["transcript"]["attempts"] = json!(2);
        let v = transcribe_with_live(d.path(), &side, Some(&down)).unwrap().unwrap();
        assert_eq!(v["words"], 1);
        assert_eq!(v["checked"]["unheard_ms"], 20_000);
        assert!(v["checked"]["why"].is_string());
    }

    #[test]
    fn a_live_window_ends_in_a_pause_and_silence_is_sent_to_nobody() {
        let d = tempfile::tempdir().unwrap();
        let (eng, log) = fake_engine(d.path());
        let sdir = super::super::recording_sessions::session_dir(d.path(), "live-cut");
        std::fs::create_dir_all(sdir.join("mic")).unwrap();
        let t0 = 1_793_000_000_000i64;
        let chunks: Map<String, Value> = (0..2).map(|i| {
            std::fs::write(sdir.join("mic").join(format!("{i:08}.chunk")), b"x").unwrap();
            (i.to_string(), json!({"start_ms": t0 + i * 10_000, "dur_ms": 10_000}))
        }).collect();
        std::fs::write(sdir.join("manifest.json"), json!({"id": "live-cut", "state": "open", "started_at": t0, "tracks": ["mic"], "chunk_kind": "segment", "chunks": {"mic": chunks}}).to_string()).unwrap();
        // Speech, a pause from 14 to 16 s, and the start of the next sentence.
        set_level(d.path(), &[(14, true), (2, false), (4, true)]);
        assert_eq!(live_tick_in(d.path(), &eng, t0 + 21_000, Duration::from_secs(60)), 1);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "0 15.000\n");
        let live = read_live(&sdir);
        assert_eq!((live["tracks"]["mic"]["through_ms"].as_i64(), live["tracks"]["mic"]["next_seq"].as_i64()), (Some(15_000), Some(1)));
        assert_eq!(live_tick_in(d.path(), &eng, t0 + 35_000, Duration::from_secs(60)), 0, "it waits for the rest of the sentence");
        // Nothing more came: the rest is heard from where the window ended.
        set_level(d.path(), &[(10, true)]);
        assert_eq!(live_tick_in(d.path(), &eng, t0 + 50_000, Duration::from_secs(60)), 1);
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().last(), Some("5.000 5.000"));
        assert_eq!(read_live(&sdir)["tracks"]["mic"]["next_seq"], 2);
        // A silent track asks no engine and is still finished with.
        update_live(&sdir, &json!({"id": "live-cut", "started_at": t0}), |l| l["tracks"] = json!({})).unwrap();
        set_level(d.path(), &[(20, false)]);
        assert_eq!(live_tick_in(d.path(), &eng, t0 + 90_000, Duration::from_secs(60)), 1);
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2, "no call for silence");
        assert_eq!(read_live(&sdir)["tracks"]["mic"]["through_ms"], 20_000);
    }

    #[test]
    fn a_live_pass_leaves_the_app_its_time_and_then_transcribes_only_its_hole() {
        let d = tempfile::tempdir().unwrap();
        let (eng, log) = fake_engine(d.path());
        let sdir = super::super::recording_sessions::session_dir(d.path(), "live-hole");
        std::fs::create_dir_all(sdir.join("mic")).unwrap();
        let t0 = 1_793_000_000_000i64;
        let chunks: Map<String, Value> = (0..4).map(|i| {
            std::fs::write(sdir.join("mic").join(format!("{i:08}.chunk")), b"x").unwrap();
            (i.to_string(), json!({"start_ms": t0 + i * 10_000, "dur_ms": 10_000}))
        }).collect();
        std::fs::write(sdir.join("manifest.json"), json!({"id": "live-hole", "state": "open", "started_at": t0, "tracks": ["mic"], "chunk_kind": "segment", "chunks": {"mic": chunks}}).to_string()).unwrap();
        // The app settled the first 12 s and is still sending.
        stream::take(d.path(), "live-hole", &json!({"covered": {"mic": [[0, 12_000]]},
            "segments": [{"id": "mic-0-1", "rev": 1, "track": "mic", "from_ms": 0, "to_ms": 3000, "text": "app words", "final": true}]}), t0 + 40_000).unwrap();
        assert_eq!(live_tick_in(d.path(), &eng, t0 + 41_000, Duration::from_secs(60)), 0, "the app still has time to settle these");
        // It went quiet.
        assert_eq!(live_tick_in(d.path(), &eng, t0 + 80_000, Duration::from_secs(60)), 1);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "2.000 28.000\n", "from 12 s, inside the piece that starts at 10 s");
        let live = read_live(&sdir);
        assert_eq!(live["tracks"]["mic"]["covered"], json!([[0, 40_000]]));
        assert!(live["tracks"]["mic"]["stalled"].is_i64(), "the stall is recorded");
        assert_eq!(live["tracks"]["mic"]["segments"].as_array().unwrap().len(), 2);
        assert_eq!(live_tick_in(d.path(), &eng, t0 + 200_000, Duration::from_secs(60)), 0, "nothing is transcribed twice");
    }
}
