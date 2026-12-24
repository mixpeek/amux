//! Words as they are said (owner, 2026-12-21, MSG-160399): the server's half
//! of `desktop/amux-livescribe-core.swift`. recording_live.rs has the overview.
//!
//! `POST /api/recordings/sessions/{id}/live`
//! ```text
//! {"engine":"apple-speech","sent_at":1793000003900,
//!  "segments":[{"id":"system-1-42","rev":3,"track":"system","from_ms":61200,"to_ms":63900,
//!               "text":"so the plan is","final":false,"conf":0.91}],
//!  "covered":{"system":[[0,61200]],"mic":[[0,60100]]}}
//! ```
//! A settled line is written to `live.json` under its id; the highest `rev`
//! wins, so a repeated or late post changes nothing. An unsettled line is held
//! in memory, never written, and dropped when it is settled, emptied, or not
//! refreshed for `PARTIAL_TTL`. Both are broadcast on `/api/events` through a
//! channel of their own (as api/typing.rs does) and are in `GET .../live`.
//!
//! **The call's own sound in the microphone.** On speakers the microphone
//! hears the other side too, so their words came twice, once as You. A
//! microphone line whose words repeat what the call's sound said at that moment
//! is marked `echo`. Marked, never removed: the audio, the file and the "show"
//! switch keep it. Notes and the readable transcript leave it out.

use super::recording_live::{options, read_live, render_live, LIVE_FILE, LIVE_MD};
/// A line this server heard as it was said. Any other line with a `rev` came
/// from the app's own recognizer.
use super::live_words::BY as OPENAI_LIVE;
use super::AppState;
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// With the app sending words, the server leaves a stretch alone until it is
/// this old: the app settles most lines within a few seconds.
pub(crate) const YIELD_MS: i64 = 30_000;
/// The app is still sending when its last post is younger than this.
const STREAM_MS: i64 = 30_000;
/// An unsettled line nobody refreshed for this long is dropped.
const PARTIAL_TTL: Duration = Duration::from_secs(20);
/// Uncovered stretches shorter than this are not worth transcribing.
const HOLE_MS: i64 = 1_000;
const MAX_SEGMENTS: usize = 20_000;
/// The whole of a long meeting is posted once more before it is filed.
pub(crate) const MAX_BODY: usize = 16 * 1024 * 1024;
/// Lines this recent can still turn out to be an echo of a line that settles later.
const ECHO_LOOKBACK_MS: i64 = 60_000;
/// The picture of a meeting has no words.
const VIDEO: &str = "video";

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({"ok": false, "error": msg.into()}))).into_response()
}

fn now_ms() -> i64 {
    (crate::config::now_f64() * 1000.0) as i64
}

// ---- covered stretches -------------------------------------------------------

/// Stretches of a track in ms, sorted and joined (50 ms apart is joined).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Ranges(Vec<(i64, i64)>);

impl Ranges {
    pub(crate) fn of(v: &Value) -> Ranges {
        let mut r = Ranges::default();
        for x in v.as_array().into_iter().flatten() {
            if let (Some(a), Some(b)) = (x[0].as_i64(), x[1].as_i64()) {
                r.add(a, b);
            }
        }
        r
    }
    pub(crate) fn add(&mut self, from: i64, to: i64) {
        if to <= from {
            return;
        }
        let (mut a, mut b) = (from, to);
        self.0.retain(|&(x, y)| {
            let apart = y + 50 < a || x - 50 > b;
            if !apart {
                a = a.min(x);
                b = b.max(y);
            }
            apart
        });
        self.0.push((a, b));
        self.0.sort_unstable();
    }
    pub(crate) fn json(&self) -> Value {
        json!(self.0.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>())
    }
    pub(crate) fn has(&self, at: i64) -> bool {
        self.0.iter().any(|&(a, b)| a <= at && at < b)
    }
    fn end(&self) -> i64 {
        self.0.last().map(|r| r.1).unwrap_or(0)
    }
    /// What of `from..to` is in none of them, leaving out slivers.
    pub(crate) fn holes(&self, from: i64, to: i64) -> Vec<(i64, i64)> {
        let mut out = Vec::new();
        let mut at = from;
        for &(a, b) in &self.0 {
            if b <= at {
                continue;
            }
            if a >= to {
                break;
            }
            if a - at >= HOLE_MS {
                out.push((at, a));
            }
            at = at.max(b);
        }
        if to - at >= HOLE_MS {
            out.push((at, to));
        }
        out
    }
}

/// The app sent words for this track at some point.
pub(crate) fn streamed(track: &Value) -> bool {
    track["stream_at"].is_i64()
}

/// The app is sending words for this track now.
pub(crate) fn streaming(track: &Value, now: i64) -> bool {
    track["stream_at"].as_i64().is_some_and(|at| now - at < STREAM_MS)
}

/// What of a track is transcribed already, by the app or here. A track the app
/// never sent words for says only how far the server had got.
pub(crate) fn covered_of(track: &Value) -> Ranges {
    if track["covered"].is_array() {
        return Ranges::of(&track["covered"]);
    }
    let mut r = Ranges::default();
    r.add(0, track["through_ms"].as_i64().unwrap_or(0));
    r
}

pub(crate) fn mid(s: &Value) -> i64 {
    (s["from_ms"].as_i64().unwrap_or(0) + s["to_ms"].as_i64().unwrap_or(0)) / 2
}

// ---- the live file --------------------------------------------------------------

/// Every change to a session's `live.json` is read, changed and written under
/// this, so a window the server transcribed and a post from the app never lose
/// each other's lines. Never held while audio is transcribed.
static LIVE_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn update_live(sdir: &Path, m: &Value, f: impl FnOnce(&mut Value)) -> Option<Value> {
    let _g = LIVE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    // Filed while we worked: the folder is gone and must not come back.
    if !sdir.join("manifest.json").is_file() {
        return None;
    }
    let mut live = read_live(sdir);
    f(&mut live);
    live["updated_at"] = json!(now_ms());
    super::recording_live::write_atomic(&sdir.join(LIVE_FILE), &serde_json::to_vec_pretty(&live).unwrap_or_default()).ok()?;
    if let Err(e) = super::recording_live::write_atomic(&sdir.join(LIVE_MD), render_live(m, &live).as_bytes()) {
        tracing::warn!(error = %e, measured = true, n_considered = 1, verdict = "recording_live_md_not_written",
            "recordings: the live transcript's readable copy was not written; the lines themselves are saved");
    }
    Some(live)
}

// ---- lines ------------------------------------------------------------------------

/// Every settled line of every track on one timeline, each naming its track,
/// with the microphone lines that repeat the call's sound marked. `text` is
/// what was said, with no speaker in it.
pub(crate) fn lines(tracks: &Map<String, Value>) -> Vec<Value> {
    let mut all: Vec<Value> = tracks.iter().flat_map(|(t, v)| {
        // A window with no words (a quiet room) is not a line: a meeting with
        // a silent microphone filed fifteen "[mm:ss] You" lines (2026-11-08).
        v["segments"].as_array().into_iter().flatten()
            .filter(|s| s["from_ms"].is_i64() && s["text"].as_str().is_some_and(|x| !x.trim().is_empty()))
            .map(move |s| {
                let mut s = s.clone();
                if s["id"].as_str().is_none() {
                    s["id"] = json!(format!("w-{t}-{}", s["from_ms"].as_i64().unwrap_or(0)));
                }
                s["track"] = json!(t);
                s["final"] = json!(true);
                s
            })
    }).collect();
    all.sort_by_key(|s| s["from_ms"].as_i64());
    mark_echo(&mut all);
    all
}

fn words(s: &Value) -> Vec<String> {
    s["text"].as_str().unwrap_or("").split_whitespace()
        .map(|w| w.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>())
        .filter(|w| !w.is_empty()).collect()
}

/// How many words of `a` are in `b` in the same order.
fn in_order(a: &[String], b: &[String]) -> usize {
    let mut row = vec![0usize; b.len() + 1];
    for x in a {
        let mut diag = 0;
        for (j, y) in b.iter().enumerate() {
            let up = row[j + 1];
            row[j + 1] = if x == y { diag + 1 } else { up.max(row[j]) };
            diag = up;
        }
    }
    row[b.len()]
}

/// Mark each microphone line that repeats the call's own sound: at least four
/// words, and 70% of its words, in order, among what the call said from 0.5 s
/// before the line to 2.5 s after it. A short reply ("yes, that works") is
/// always the person's own, and talking over somebody adds words the call did
/// not say, so neither is marked. `lines` are sorted by time.
pub(crate) fn mark_echo(lines: &mut [Value]) {
    const EARLY: i64 = 500;
    const LATE: i64 = 2_500;
    // Each word of the call with about when it was said: a line carries one
    // time range, so its words are spread evenly over it.
    let mut call: Vec<(i64, String)> = Vec::new();
    for s in lines.iter().filter(|s| s["track"] == "system") {
        let w = words(s);
        let (a, b) = (s["from_ms"].as_i64().unwrap_or(0), s["to_ms"].as_i64().unwrap_or(0));
        let n = w.len().max(1) as i64;
        call.extend(w.into_iter().enumerate().map(|(i, w)| (a + (b - a).max(0) * (2 * i as i64 + 1) / (2 * n), w)));
    }
    call.sort_by_key(|x| x.0);
    for s in lines.iter_mut().filter(|s| s["track"] == "mic") {
        let mine = words(s);
        let (a, b) = (s["from_ms"].as_i64().unwrap_or(0), s["to_ms"].as_i64().unwrap_or(0));
        // A word's place inside its line is a guess, up to about a second out.
        let i = call.partition_point(|x| x.0 < a - EARLY - 1_000);
        let j = call.partition_point(|x| x.0 <= b + LATE);
        let theirs: Vec<String> = call[i..j.max(i)].iter().map(|x| x.1.clone()).collect();
        let hit = if mine.len() < 4 || theirs.len() < 4 { 0 } else { in_order(&mine, &theirs) };
        let echo = hit >= 4 && hit * 10 >= mine.len() * 7;
        s["echo"] = json!(echo);
    }
}

// ---- what is in memory for an open session --------------------------------------

#[derive(Default)]
struct Session {
    /// Unsettled lines by id. NEVER written anywhere.
    partials: HashMap<String, (Value, Instant)>,
    /// Settled lines of the last minute: an echo is judged against them.
    recent: VecDeque<Value>,
    /// Whether a line was last sent out as an echo.
    echo: HashMap<String, bool>,
    /// The highest rev settled, by id, for a late copy.
    settled: HashMap<String, i64>,
    /// ms from the end of the heard audio to the app sending the words.
    latency: VecDeque<i64>,
    saved_at: Option<Instant>,
    seen: Option<Instant>,
    /// Tracks already announced in the log.
    started: Vec<String>,
}

fn sessions() -> &'static Mutex<HashMap<String, Session>> {
    static S: OnceLock<Mutex<HashMap<String, Session>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The broadcast every `/api/events` connection subscribes to.
pub fn channel() -> &'static tokio::sync::broadcast::Sender<String> {
    static TX: OnceLock<tokio::sync::broadcast::Sender<String>> = OnceLock::new();
    TX.get_or_init(|| tokio::sync::broadcast::channel(512).0)
}

/// What a page that missed some is told: read the whole transcript again.
pub(crate) fn missed_payload() -> String {
    json!({"type": "recording_live", "missed": true}).to_string()
}

fn send(id: &str, segments: &[Value]) {
    if !segments.is_empty() {
        // Err means nobody has the Record tab open, which is the usual case.
        if channel().send(json!({"type": "recording_live", "id": id, "segments": segments}).to_string()).is_err() {
            tracing::trace!(id, "recordings: no page is listening for live words");
        }
    }
}

/// Lines the server transcribed itself, to every open page.
pub(crate) fn announce(id: &str, track: &str, segs: &[Value]) {
    let out: Vec<Value> = segs.iter().map(|s| {
        let mut s = s.clone();
        s["track"] = json!(track);
        s["final"] = json!(true);
        s
    }).collect();
    send(id, &out);
}

/// The unsettled lines of an open session, oldest first.
pub(crate) fn partials(id: &str) -> Vec<Value> {
    let mut all = sessions().lock().unwrap_or_else(|p| p.into_inner());
    let Some(s) = all.get_mut(id) else { return vec![] };
    s.partials.retain(|_, p| p.1.elapsed() < PARTIAL_TTL);
    let mut out: Vec<Value> = s.partials.values().map(|p| p.0.clone()).collect();
    out.sort_by_key(|s| s["from_ms"].as_i64());
    out
}

fn percentile(v: &VecDeque<i64>, p: usize) -> Option<i64> {
    let mut s: Vec<i64> = v.iter().copied().collect();
    s.sort_unstable();
    s.get((s.len().max(1) - 1) * p / 100).copied()
}

// ---- the route -------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Seg {
    id: String,
    track: String,
    rev: i64,
    fin: bool,
    text: String,
    v: Value,
}

fn plain_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 80 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn read_segment(s: &Value, tracks: &[String]) -> Result<Seg, String> {
    let id = s["id"].as_str().unwrap_or("");
    let track = s["track"].as_str().unwrap_or("");
    if !plain_id(id) {
        return Err("a segment needs an id of letters, digits, - and _".into());
    }
    if !tracks.iter().any(|t| t == track) || track == VIDEO {
        return Err(format!("segment {id} names a sound track this recording does not have: {track}"));
    }
    let (Some(from), Some(to), Some(rev)) = (s["from_ms"].as_i64(), s["to_ms"].as_i64(), s["rev"].as_i64()) else {
        return Err(format!("segment {id} needs from_ms, to_ms and rev"));
    };
    let text = s["text"].as_str().unwrap_or("").trim();
    if from < 0 || to < from || text.len() > 20_000 {
        return Err(format!("segment {id} has a time range or a text that cannot be right"));
    }
    let fin = s["final"].as_bool().unwrap_or(false);
    let mut v = json!({"id": id, "rev": rev, "from_ms": from, "to_ms": to, "text": text});
    if let Some(c) = s["conf"].as_f64() {
        v["conf"] = json!(c);
    }
    if s["by"] == OPENAI_LIVE {
        v["by"] = json!(OPENAI_LIVE);
    }
    Ok(Seg { id: id.into(), track: track.into(), rev, fin, text: text.into(), v })
}

/// Put a post's settled lines and covered stretches into `live`. Returns the
/// lines it changed. Only settled lines ever come here.
fn settle(live: &mut Value, finals: &[Seg], covered: &Map<String, Value>, now: i64) -> usize {
    let mut changed = 0;
    let mut touched: Vec<&str> = finals.iter().map(|s| s.track.as_str()).chain(covered.keys().map(String::as_str)).collect();
    touched.sort_unstable();
    touched.dedup();
    for t in touched {
        let tr = &mut live["tracks"][t];
        let mut cov = covered_of(tr);
        let theirs = Ranges::of(&covered.get(t).cloned().unwrap_or(Value::Null));
        for &(a, b) in &theirs.0 {
            cov.add(a, b);
        }
        let mut all = tr["segments"].as_array().cloned().unwrap_or_default();
        // The app's words replace what the server heard in the same stretch,
        // for words that waited out a lost connection.
        all.retain(|s| !(s["by"] == "server" && theirs.has(mid(s))));
        let mut at: HashMap<String, usize> = all.iter().enumerate().filter_map(|(i, s)| Some((s["id"].as_str()?.to_string(), i))).collect();
        for s in finals.iter().filter(|s| s.track == t) {
            match at.get(&s.id) {
                Some(&i) if all[i]["rev"].as_i64().unwrap_or(0) >= s.rev => continue,
                Some(&i) => all[i] = s.v.clone(),
                None if s.text.is_empty() => continue,
                None => { at.insert(s.id.clone(), all.len()); all.push(s.v.clone()); }
            }
            changed += 1;
        }
        all.retain(|s| !s["text"].as_str().unwrap_or("").is_empty());
        tr["segments"] = json!(all);
        tr["covered"] = cov.json();
        tr["stream_at"] = json!(now);
    }
    changed
}

/// `POST /api/recordings/sessions/{id}/live`: what the app's recognizer heard.
pub(crate) async fn post_live(State(state): State<AppState>, AxPath(id): AxPath<String>, Json(b): Json<Value>) -> Response {
    // Off means off: the app stops listening when it reads this.
    if !state.store.read().map(|c| options(&c).live).unwrap_or(true) {
        return Json(json!({"ok": true, "live": false})).into_response();
    }
    if !plain_id(&id) {
        return err(StatusCode::BAD_REQUEST, "that is not a recording id");
    }
    let dir = match super::recordings::folder(&state).await { Ok(d) => d, Err(r) => return r };
    match tokio::task::spawn_blocking(move || take(&dir, &id, &b, now_ms())).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err((st, e))) => err(st, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub(crate) fn take(dir: &Path, id: &str, b: &Value, now: i64) -> Result<Value, (StatusCode, String)> {
    let sdir = super::recording_sessions::session_dir(dir, id);
    let Some(m) = super::recording_sessions::read_manifest_pub(&sdir) else {
        return Err((StatusCode::NOT_FOUND, "no recording in progress with that id".into()));
    };
    let tracks: Vec<String> = m["tracks"].as_array().into_iter().flatten().filter_map(|t| t.as_str().map(str::to_string)).collect();
    let raw = b["segments"].as_array().cloned().unwrap_or_default();
    if raw.len() > MAX_SEGMENTS {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, format!("at most {MAX_SEGMENTS} segments in one post")));
    }
    let bad = |e: String| (StatusCode::BAD_REQUEST, e);
    let segs = raw.iter().map(|s| read_segment(s, &tracks)).collect::<Result<Vec<Seg>, String>>().map_err(bad)?;
    let covered: Map<String, Value> = b["covered"].as_object().cloned().unwrap_or_default().into_iter()
        .filter(|(t, _)| tracks.contains(t) && t != VIDEO).collect();
    let started = m["started_at"].as_i64().unwrap_or(0);

    // Memory first: a page sees the words before the disk does.
    let (finals, save, out, stats) = {
        let mut all = sessions().lock().unwrap_or_else(|p| p.into_inner());
        all.retain(|k, s| k == id || s.seen.is_some_and(|t| t.elapsed() < Duration::from_secs(3600)));
        let s = all.entry(id.to_string()).or_insert_with(|| {
            // After a restart the last minute is read back from the file.
            let live = read_live(&sdir);
            let mut l = lines(live["tracks"].as_object().unwrap_or(&Map::new()));
            let end = l.last().and_then(|x| x["to_ms"].as_i64()).unwrap_or(0);
            let settled = l.iter().filter_map(|x| Some((x["id"].as_str()?.to_string(), x["rev"].as_i64()?))).collect();
            l.retain(|x| x["to_ms"].as_i64().unwrap_or(0) > end - ECHO_LOOKBACK_MS);
            Session { recent: l.into(), settled, ..Default::default() }
        });
        s.seen = Some(Instant::now());
        for t in segs.iter().map(|x| &x.track).chain(covered.keys()) {
            if !s.started.contains(t) {
                s.started.push(t.clone());
                tracing::info!(id, track = %t, engine = b["engine"].as_str().unwrap_or(""), measured = true, n_considered = segs.len(),
                    verdict = "recording_live_stream_started", "recordings: the app is sending words as they are said");
            }
        }
        let mut finals = Vec::new();
        let mut changed: Vec<String> = Vec::new();
        for g in segs {
            if s.settled.get(&g.id).is_some_and(|r| *r >= g.rev) {
                continue; // a late or repeated copy
            }
            if g.fin {
                let had = s.settled.insert(g.id.clone(), g.rev).is_some() | s.partials.remove(&g.id).is_some();
                s.recent.retain(|x| x["id"] != g.id.as_str());
                let mut v = g.v.clone();
                v["track"] = json!(g.track);
                v["final"] = json!(true);
                if !g.text.is_empty() || had { changed.push(g.id.clone()); }
                s.recent.push_back(v);
                finals.push(g);
            } else {
                if s.partials.get(&g.id).is_some_and(|p| p.0["rev"].as_i64().unwrap_or(0) >= g.rev) || s.settled.contains_key(&g.id) {
                    continue;
                }
                if let (Some(sent), Some(to)) = (b["sent_at"].as_i64(), g.v["to_ms"].as_i64()) {
                    s.latency.push_back(sent - started - to);
                    if s.latency.len() > 2_000 { s.latency.pop_front(); }
                }
                let mut v = g.v.clone();
                v["track"] = json!(g.track);
                v["final"] = json!(false);
                changed.push(g.id.clone());
                s.partials.insert(g.id.clone(), (v, Instant::now()));
            }
        }
        s.partials.retain(|_, p| p.1.elapsed() < PARTIAL_TTL);
        let end = s.recent.iter().filter_map(|x| x["to_ms"].as_i64()).max().unwrap_or(0);
        s.recent.retain(|x| x["to_ms"].as_i64().unwrap_or(0) > end - ECHO_LOOKBACK_MS);
        // Judge echoes over the last minute with the unsettled lines in it, and
        // send every line that changed or whose verdict did.
        let mut near: Vec<Value> = s.recent.iter().cloned().chain(s.partials.values().map(|p| p.0.clone())).collect();
        near.sort_by_key(|x| x["from_ms"].as_i64());
        mark_echo(&mut near);
        let mut out = Vec::new();
        for x in near {
            let k = x["id"].as_str().unwrap_or("").to_string();
            let e = x["echo"].as_bool().unwrap_or(false);
            let flipped = s.echo.insert(k.clone(), e).unwrap_or(false) != e;
            if changed.contains(&k) || flipped {
                out.push(x);
            }
        }
        s.recent.retain(|x| !x["text"].as_str().unwrap_or("").is_empty());
        for (k, p) in s.partials.iter_mut() {
            p.0["echo"] = json!(s.echo.get(k).copied().unwrap_or(false));
        }
        let live_ids: std::collections::HashSet<String> = s.recent.iter().filter_map(|x| x["id"].as_str().map(str::to_string)).chain(s.partials.keys().cloned()).collect();
        s.echo.retain(|k, _| live_ids.contains(k));
        // A post with only a longer covered stretch is written now and then.
        let due = s.saved_at.is_none_or(|t| t.elapsed() > Duration::from_secs(5));
        let save = !finals.is_empty() || (!covered.is_empty() && due);
        if save { s.saved_at = Some(Instant::now()); }
        let stats = json!({"p50_ms": percentile(&s.latency, 50), "p95_ms": percentile(&s.latency, 95), "n_considered": s.latency.len()});
        (finals, save, out, stats)
    };
    send(id, &out);
    let mut kept = 0;
    if save {
        let engine = b["engine"].as_str().unwrap_or("apple-speech").chars().take(40).collect::<String>();
        let done = update_live(&sdir, &m, |live| {
            kept = settle(live, &finals, &covered, now);
            live["engine"] = json!(engine);
            live["stream"] = stats;
        });
        if done.is_none() {
            // Never acknowledged as kept: the app holds settled words until it is.
            forget(id);
            return Err((StatusCode::SERVICE_UNAVAILABLE, "the live transcript could not be written; send it again".into()));
        }
    }
    Ok(json!({"ok": true, "live": true, "kept": kept, "shown": out.len(), "measured": true, "n_considered": raw.len()}))
}

/// The session is filed, or its memory cannot be trusted: drop it.
pub(crate) fn forget(id: &str) {
    sessions().lock().unwrap_or_else(|p| p.into_inner()).remove(id);
}

/// Sound arrived and the app that was sending words went quiet: said once, and
/// the server transcribes the stretch it left.
pub(crate) fn note_stall(sdir: &Path, m: &Value, track: &str, st: &Value, audio_end: i64, now: i64) {
    let behind = audio_end - covered_of(st).end();
    if !streamed(st) || streaming(st, now) || st["stalled"].is_i64() || behind < 15_000 {
        return;
    }
    tracing::warn!(id = m["id"].as_str().unwrap_or(""), track, behind_ms = behind, measured = true, n_considered = 1,
        verdict = "recording_live_stream_stalled", "recordings: the app stopped sending words while sound still arrives; the server transcribes what it left");
    update_live(sdir, m, |l| l["tracks"][track]["stalled"] = json!(now));
}

/// One stretch the server transcribed itself, with ids of its own.
pub(crate) fn own_segments(track: &str, segs: Vec<super::recordings::Segment>, at: i64) -> Vec<Value> {
    segs.into_iter().filter(|s| !s.text.trim().is_empty()).map(|s| {
        let from = s.from_ms + at;
        json!({"id": format!("w-{track}-{from}"), "from_ms": from, "to_ms": s.to_ms + at, "text": s.text, "by": "server"})
    }).collect()
}

/// What a filed recording's transcript came from, for its engine line.
pub(crate) fn engines(tracks: &Map<String, Value>, server: &str) -> String {
    let of = |s: &Value| if s["by"] == OPENAI_LIVE { 0 } else if s["rev"].is_i64() { 1 } else { 2 };
    let have: std::collections::BTreeSet<usize> = tracks.values().flat_map(|t| t["segments"].as_array().into_iter().flatten()).map(of).collect();
    let live = super::recording_stt::model();
    let names: Vec<&str> = have.into_iter().map(|i| [live.as_str(), "apple-speech", server][i]).collect();
    if names.is_empty() { server.to_string() } else { names.join(", ") }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: i64 = 1_793_000_000_000;

    fn open(id: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let s = super::super::recording_sessions::session_dir(d.path(), id);
        std::fs::create_dir_all(&s).unwrap();
        std::fs::write(s.join("manifest.json"), json!({"id": id, "started_at": START, "tracks": ["mic", "system", "video"], "chunks": {}}).to_string()).unwrap();
        (d, s)
    }
    fn seg(id: &str, rev: i64, track: &str, at: (i64, i64), text: &str, fin: bool) -> Value {
        json!({"id": id, "rev": rev, "track": track, "from_ms": at.0, "to_ms": at.1, "text": text, "final": fin})
    }
    fn texts(s: &Path) -> Vec<String> {
        lines(read_live(s)["tracks"].as_object().unwrap_or(&Map::new())).iter().map(|x| x["text"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn covered_stretches_join_and_name_their_holes() {
        let mut r = Ranges::default();
        r.add(0, 1000); r.add(5000, 9000); r.add(1040, 2000);
        assert_eq!(r.json(), json!([[0, 2000], [5000, 9000]]));
        assert_eq!(r.holes(0, 12_000), [(2000, 5000), (9000, 12_000)]);
        assert_eq!(r.holes(6000, 9500), [], "half a second is not worth an engine");
        assert!(r.has(5000) && !r.has(9000));
        assert_eq!(covered_of(&json!({"through_ms": 7000})).json(), json!([[0, 7000]]), "a track the app never sent words for");
    }

    #[test]
    fn a_transcript_names_every_engine_it_came_from() {
        let t = |segs: Value| json!({"mic": {"segments": segs}}).as_object().unwrap().clone();
        let (live, app, own) = (json!({"rev": 1, "by": OPENAI_LIVE}), json!({"rev": 1}), json!({"by": "server"}));
        assert_eq!(engines(&t(json!([live])), "gemini"), super::super::recording_stt::model());
        assert_eq!(engines(&t(json!([own, app])), "gemini"), "apple-speech, gemini");
        assert_eq!(engines(&t(json!([])), "gemini"), "gemini");
        let s = read_segment(&json!({"id": "a", "rev": 1, "track": "mic", "from_ms": 0, "to_ms": 1, "text": "x", "final": true, "by": "server"}), &["mic".into()]).unwrap();
        assert!(s.v["by"].is_null(), "an app cannot claim the server's own lines");
    }

    #[test]
    fn a_partial_is_shown_and_never_written_and_a_final_is_written_once() {
        let id = "stream-partial";
        let (d, s) = open(id);
        let mut rx = channel().subscribe();
        take(d.path(), id, &json!({"segments": [seg("system-0-1", 1, "system", (0, 900), "secretpartial", false)]}), START + 1500).unwrap();
        assert_eq!(partials(id)[0]["text"], "secretpartial");
        for f in std::fs::read_dir(&s).unwrap().flatten() {
            assert!(!std::fs::read_to_string(f.path()).unwrap().contains("secretpartial"), "a partial was written to {:?}", f.path());
        }
        let fin = json!({"segments": [seg("system-0-1", 4, "system", (0, 1200), "the plan is ready", true)], "covered": {"system": [[0, 1200]]}});
        for _ in 0..2 { take(d.path(), id, &fin, START + 2500).unwrap(); }
        // Late copies of an older revision, unsettled and settled.
        take(d.path(), id, &json!({"segments": [seg("system-0-1", 2, "system", (0, 900), "the plan", false)]}), START + 2600).unwrap();
        take(d.path(), id, &json!({"segments": [seg("system-0-1", 3, "system", (0, 900), "older", true)]}), START + 2700).unwrap();
        assert_eq!(texts(&s), ["the plan is ready"]);
        assert!(partials(id).is_empty());
        let mut sent = vec![];
        while let Ok(p) = rx.try_recv() {
            let v: Value = serde_json::from_str(&p).unwrap();
            if v["id"] == id { sent.push(v["segments"][0]["text"].as_str().unwrap().to_string()); }
        }
        assert_eq!(sent, ["secretpartial", "the plan is ready"], "each change is broadcast once");
        // After a restart the memory is empty and a repeat still changes nothing.
        forget(id);
        take(d.path(), id, &fin, START + 3000).unwrap();
        assert_eq!(texts(&s), ["the plan is ready"]);
    }

    #[test]
    fn a_final_with_no_text_takes_its_partial_away() {
        let id = "stream-gone";
        let (d, s) = open(id);
        let mut rx = channel().subscribe();
        take(d.path(), id, &json!({"segments": [seg("mic-0-1", 1, "mic", (0, 900), "um", false)]}), START).unwrap();
        take(d.path(), id, &json!({"segments": [seg("mic-0-1", 2, "mic", (0, 0), "", true)]}), START).unwrap();
        assert!(partials(id).is_empty() && texts(&s).is_empty());
        let mut last = Value::Null;
        while let Ok(p) = rx.try_recv() { let v: Value = serde_json::from_str(&p).unwrap(); if v["id"] == id { last = v; } }
        assert_eq!((last["segments"][0]["text"].as_str(), last["segments"][0]["final"].as_bool()), (Some(""), Some(true)), "pages are told to drop it");
    }

    #[test]
    fn the_apps_words_replace_the_servers_in_the_stretch_they_cover() {
        let id = "stream-replace";
        let (d, s) = open(id);
        let m = json!({"id": id, "started_at": START});
        update_live(&s, &m, |l| l["tracks"]["mic"] = json!({"covered": [[0, 20_000]], "stream_at": START, "segments": [
            {"id": "w-mic-1000", "from_ms": 1000, "to_ms": 4000, "text": "server one", "by": "server"},
            {"id": "w-mic-12000", "from_ms": 12_000, "to_ms": 15_000, "text": "server two", "by": "server"}]})).unwrap();
        take(d.path(), id, &json!({"segments": [seg("mic-0-1", 5, "mic", (900, 4100), "app one", true)], "covered": {"mic": [[0, 5000]]}}), START).unwrap();
        assert_eq!(texts(&s), ["app one", "server two"]);
        assert_eq!(read_live(&s)["tracks"]["mic"]["covered"], json!([[0, 20_000]]), "what the server heard stays covered");
    }

    #[test]
    fn a_post_is_refused_for_the_picture_a_missing_recording_or_a_bad_line() {
        let id = "stream-refuse";
        let (d, s) = open(id);
        for (what, v) in [("video", seg("video-0-1", 1, "video", (0, 5), "x", true)), ("unknown track", seg("a", 1, "tv", (0, 5), "x", true)),
                          ("backwards", seg("a", 1, "mic", (9, 5), "x", true)), ("a path for an id", seg("../a", 1, "mic", (0, 5), "x", true))] {
            assert_eq!(take(d.path(), id, &json!({"segments": [v]}), START).unwrap_err().0, StatusCode::BAD_REQUEST, "{what}");
        }
        assert_eq!(take(d.path(), "nobody", &json!({"segments": []}), START).unwrap_err().0, StatusCode::NOT_FOUND);
        take(d.path(), id, &json!({"covered": {"video": [[0, 9000]], "mic": [[0, 9000]]}}), START).unwrap();
        assert!(read_live(&s)["tracks"]["video"].is_null() && streamed(&read_live(&s)["tracks"]["mic"]));
    }

    fn echoes(all: &[(&str, i64, i64, &str)]) -> Vec<bool> {
        let mut l: Vec<Value> = all.iter().enumerate().map(|(i, x)| seg(&i.to_string(), 1, x.0, (x.1, x.2), x.3, true)).collect();
        l.sort_by_key(|x| x["from_ms"].as_i64());
        mark_echo(&mut l);
        l.iter().filter(|x| x["track"] == "mic").map(|x| x["echo"].as_bool().unwrap()).collect()
    }

    #[test]
    fn a_microphone_line_that_repeats_the_call_is_an_echo_and_a_reply_is_not() {
        let call = ("system", 10_000, 14_000, "the launch moves to the end of March because the review took longer");
        assert_eq!(echoes(&[call, ("mic", 10_300, 14_400, "the launch moves to the end of march because review took longer")]), [true]);
        // Misheard here and there, as a room microphone does.
        assert_eq!(echoes(&[call, ("mic", 10_300, 14_400, "a launch moves to the end of March because the view took longer")]), [true]);
        assert_eq!(echoes(&[call, ("mic", 14_500, 15_200, "the review took")]), [false], "short replies are always kept");
        assert_eq!(echoes(&[call, ("mic", 11_000, 14_000, "sorry can I stop you there for one second")]), [false], "talking over somebody");
        assert_eq!(echoes(&[call, ("mic", 40_000, 44_000, "the launch moves to the end of March because the review took longer")]), [false], "repeating it back later");
        assert_eq!(echoes(&[("mic", 0, 4000, "nobody else is on this call today")]), [false]);
        // The same words in another order are another sentence.
        assert_eq!(echoes(&[call, ("mic", 10_300, 14_400, "longer took review the because March of end the to moves")]), [false]);
    }

    #[test]
    fn an_echo_is_marked_when_the_calls_line_settles_later_and_pages_are_told() {
        let id = "stream-echo";
        let (d, s) = open(id);
        let mut rx = channel().subscribe();
        take(d.path(), id, &json!({"segments": [seg("mic-0-1", 1, "mic", (1000, 4000), "please send me the measurements today", true)]}), START).unwrap();
        take(d.path(), id, &json!({"segments": [seg("system-0-1", 1, "system", (900, 3900), "please send me the measurements today", true)]}), START).unwrap();
        let mut verdicts = vec![];
        while let Ok(p) = rx.try_recv() {
            let v: Value = serde_json::from_str(&p).unwrap();
            if v["id"] == id { verdicts.extend(v["segments"].as_array().unwrap().iter().filter(|x| x["track"] == "mic").map(|x| x["echo"] == true)); }
        }
        assert_eq!(verdicts, [false, true]);
        let l = lines(read_live(&s)["tracks"].as_object().unwrap());
        assert_eq!(l.len(), 2, "marked, never removed");
        let shown = super::super::recording_live::merged(read_live(&s)["tracks"].as_object().unwrap());
        assert_eq!(shown.iter().map(|x| x.text.as_str()).collect::<Vec<_>>(), ["Them: please send me the measurements today"]);
    }

    #[test]
    fn a_filed_recording_never_comes_back() {
        let id = "stream-filed";
        let (_d, s) = open(id);
        std::fs::remove_dir_all(&s).unwrap();
        assert!(update_live(&s, &json!({}), |_| ()).is_none() && !s.exists());
    }
}
