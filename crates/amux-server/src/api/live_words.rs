//! Sound in, words out while they are being said (owner, 2026-12-24,
//! MSG-165186: "Record transcription should be streamed like what granola
//! does"). The engine half of `POST /api/recordings/sessions/{id}/sound/{track}`;
//! recording_stt.rs is the route.
//!
//! [`Ear`] cuts the sound into turns: the model takes no voice detection of its
//! own, and silence is neither sent nor paid for. [`listen`] keeps one OpenAI
//! realtime transcription socket per track, sends each turn as it is spoken and
//! hands back lines in the shape recording_stream.rs takes from the app: a line
//! grows under one id, then settles. A turn's sound is kept until its words are
//! settled, so a lost socket is opened again and the turn is sent again. What
//! cannot be heard at all is left uncovered, and the 15 s windows of
//! recording_live.rs transcribe it from the audio file.

use base64::Engine as _;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest, Message};

/// Who heard the lines this file makes.
pub(crate) const BY: &str = "openai-live";
/// Samples in a millisecond: the model takes 24 kHz mono, 16 bit.
const PER_MS: i64 = 24;
const FRAME: usize = 480; // 20 ms
const FRAME_MS: i64 = 20;
/// Kept from before a voice is noticed, so the first sound of a word is not cut.
const LEAD: usize = 15;
/// A voice is this many loud frames in a row.
const HOT: usize = 4;
/// A pause this long ends a turn.
const PAUSE_MS: i64 = 700;
/// A turn already this long ends at a shorter pause, and one past `MAX_MS` anywhere.
const LONG_MS: i64 = 12_000;
const LONG_PAUSE_MS: i64 = 240;
const MAX_MS: i64 = 25_000;
/// The quietest sound that is ever a voice, and how far above the room it must be.
const VOICE: f32 = 0.004;
const OVER_ROOM: f32 = 2.5;
/// The room is the quietest moment of the last 3 s.
const ROOM_FRAMES: usize = 150;
/// Sound that starts this far from where the last ended is a gap, or a repeat.
const JITTER_MS: i64 = 120;
/// Words of a line go out at most this often.
const SHOW_EVERY: Duration = Duration::from_millis(150);
/// A turn's words that never came: the turn is left to the audio file.
const NO_WORDS: Duration = Duration::from_secs(12);
/// A track that went quiet in the middle of a turn was paused or stopped.
const WENT_QUIET: Duration = Duration::from_millis(1500);
/// After a stop, how long the last words may take.
const LAST_WORDS: Duration = Duration::from_secs(6);
const IDLE: Duration = Duration::from_secs(600);
const MAX_FAILS: u32 = 4;

// ---- turns ---------------------------------------------------------------------

#[derive(Debug, PartialEq)]
pub(crate) enum Cut {
    /// Nobody spoke between these.
    Quiet(i64, i64),
    Open(i64),
    Sound(Vec<i16>),
    Close(i64),
}

#[derive(Default)]
pub(crate) struct Ear {
    /// Where the samples in `rest` start; None before any sound.
    at: Option<i64>,
    rest: Vec<i16>,
    lead: VecDeque<Vec<i16>>,
    room: VecDeque<f32>,
    hot: usize,
    quiet_ms: i64,
    open_at: Option<i64>,
    quiet_from: i64,
}

impl Ear {
    pub(crate) fn speaking(&self) -> bool {
        self.open_at.is_some()
    }

    /// Sound that starts at `at_ms` of the recording.
    pub(crate) fn hear(&mut self, at_ms: i64, mut sound: &[i16]) -> Vec<Cut> {
        let mut out = Vec::new();
        match self.at {
            None => {
                self.at = Some(at_ms);
                self.quiet_from = at_ms;
            }
            Some(at) => {
                let next = at + self.rest.len() as i64 / PER_MS;
                if at_ms > next + JITTER_MS {
                    out = self.stop();
                    self.at = Some(at_ms);
                    self.quiet_from = at_ms;
                } else if at_ms < next - JITTER_MS {
                    // Sent twice: only what is new counts.
                    sound = &sound[(((next - at_ms) * PER_MS) as usize).min(sound.len())..];
                }
            }
        }
        self.rest.extend_from_slice(sound);
        let mut said: Vec<i16> = Vec::new();
        let whole = self.rest.len() / FRAME * FRAME;
        let frames: Vec<i16> = self.rest.drain(..whole).collect();
        for f in frames.chunks_exact(FRAME) {
            let from = self.at.unwrap_or(at_ms);
            let to = from + FRAME_MS;
            self.at = Some(to);
            let level = (f.iter().map(|s| (*s as f32 / 32768.0).powi(2)).sum::<f32>() / FRAME as f32).sqrt();
            self.room.push_back(level);
            if self.room.len() > ROOM_FRAMES {
                self.room.pop_front();
            }
            // Too little heard to know the room: a voice is anything above the least.
            let room = if self.room.len() < 25 { 0.0 } else { self.room.iter().copied().fold(f32::MAX, f32::min) };
            let loud = level > VOICE.max(room * OVER_ROOM);
            if let Some(began) = self.open_at {
                said.extend_from_slice(f);
                self.quiet_ms = if loud { 0 } else { self.quiet_ms + FRAME_MS };
                let long = to - began;
                if self.quiet_ms >= PAUSE_MS || (long >= LONG_MS && self.quiet_ms >= LONG_PAUSE_MS) || long >= MAX_MS {
                    out.push(Cut::Sound(std::mem::take(&mut said)));
                    out.push(Cut::Close(to));
                    self.open_at = None;
                    self.hot = 0;
                    self.quiet_from = to;
                }
                continue;
            }
            self.lead.push_back(f.to_vec());
            if self.lead.len() > LEAD {
                self.lead.pop_front();
            }
            self.hot = if loud { self.hot + 1 } else { 0 };
            if self.hot >= HOT {
                let began = (to - self.lead.len() as i64 * FRAME_MS).max(self.quiet_from);
                if began > self.quiet_from {
                    out.push(Cut::Quiet(self.quiet_from, began));
                }
                out.push(Cut::Open(began));
                said = self.lead.drain(..).flatten().collect();
                self.open_at = Some(began);
                self.quiet_ms = 0;
            }
        }
        if !said.is_empty() {
            out.push(Cut::Sound(said));
        }
        // A long silence is settled as it goes, all but what may still be a lead.
        let at = self.at.unwrap_or(at_ms) - LEAD as i64 * FRAME_MS;
        if self.open_at.is_none() && at - self.quiet_from > 2_000 {
            out.push(Cut::Quiet(self.quiet_from, at));
            self.quiet_from = at;
        }
        out
    }

    /// Nothing more comes for now: whatever is open ends here.
    pub(crate) fn stop(&mut self) -> Vec<Cut> {
        let Some(at) = self.at else { return vec![] };
        self.lead.clear();
        self.rest.clear();
        self.hot = 0;
        let from = std::mem::replace(&mut self.quiet_from, at);
        match self.open_at.take() {
            Some(_) => vec![Cut::Close(at)],
            None if at > from => vec![Cut::Quiet(from, at)],
            None => vec![],
        }
    }
}

// ---- the socket ------------------------------------------------------------------

pub(crate) struct Engine {
    pub base: String,
    pub key: String,
    pub model: String,
    pub keywords: Vec<String>,
    pub language: Option<String>,
}

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Why the engine said no: (HTTP status or 0, its code, its message).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct No(pub u16, pub String, pub String);

pub(crate) fn realtime_url(base: &str) -> String {
    let b = base.trim_end_matches('/');
    let ws = match (b.strip_prefix("https://"), b.strip_prefix("http://")) {
        (Some(r), _) => format!("wss://{r}"),
        (_, Some(r)) => format!("ws://{r}"),
        _ => b.to_string(),
    };
    format!("{ws}/realtime?intent=transcription")
}

async fn connect(e: &Engine) -> Result<Socket, No> {
    let own = |m: String| No(0, String::new(), m);
    let mut req = realtime_url(&e.base).into_client_request().map_err(|x| own(x.to_string()))?;
    req.headers_mut().insert("authorization", format!("Bearer {}", e.key).parse().map_err(|_| own("the key is not a valid header".into()))?);
    let mut ws = match tokio::time::timeout(Duration::from_secs(8), tokio_tungstenite::connect_async(req)).await {
        Ok(Ok((ws, _))) => ws,
        Ok(Err(tungstenite::Error::Http(r))) => {
            let body = r.body().as_ref().map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
            let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            return Err(No(r.status().as_u16(), v["error"]["code"].as_str().unwrap_or("").into(), v["error"]["message"].as_str().unwrap_or("").into()));
        }
        Ok(Err(x)) => return Err(own(x.to_string())),
        Err(_) => return Err(own("no answer within 8 seconds".into())),
    };
    let mut stt = json!({"model": e.model, "delay": "low"});
    if !e.keywords.is_empty() {
        stt["keywords"] = json!(e.keywords);
    }
    if let Some(l) = &e.language {
        stt["languages"] = json!([l]);
    }
    let hello = json!({"type": "session.update", "session": {"type": "transcription", "audio": {"input": {
        "format": {"type": "audio/pcm", "rate": 24_000}, "transcription": stt, "turn_detection": null}}}});
    ws.send(Message::Text(hello.to_string())).await.map_err(|x| own(x.to_string()))?;
    Ok(ws)
}

struct Turn {
    n: u64,
    from: i64,
    to: Option<i64>,
    pcm: Vec<i16>,
    sent: usize,
    committed: Option<Instant>,
    /// The engine's name for it, once it used one.
    item: Option<String>,
    text: String,
    shown: String,
}

pub(crate) enum In {
    Sound(i64, Vec<i16>),
    /// The recording stopped; answered once the last words are out.
    Finish(oneshot::Sender<()>),
}

#[derive(Default, Debug, Clone, PartialEq)]
pub(crate) struct Tally {
    pub turns: u64,
    pub settled: u64,
    pub sent_ms: i64,
    pub connects: u32,
}

/// Lines and covered stretches for one track, in the app's own shape. The
/// answer is false when the recording is gone, None when it could not be kept.
pub(crate) type Kept = Option<bool>;

/// Listen until the recording stops. `out` gets `(lines, covered)`; `fatal`
/// says whether a refusal can be tried again. Ends with why it gave up, if it did.
pub(crate) async fn listen<F, Fut>(e: Engine, track: String, epoch: i64, mut rx: mpsc::Receiver<In>, mut out: F, fatal: impl Fn(&No) -> bool) -> (Tally, Option<No>)
where
    F: FnMut(Vec<Value>, Vec<(i64, i64)>) -> Fut,
    Fut: Future<Output = Kept>,
{
    let (mut ear, mut ws, mut tally) = (Ear::default(), None::<Socket>, Tally::default());
    let mut turns: VecDeque<Turn> = VecDeque::new();
    let mut over: HashSet<String> = HashSet::new();
    let (mut lines, mut covered): (Vec<Value>, Vec<(i64, i64)>) = (vec![], vec![]);
    let (mut rev, mut fails) = (0i64, 0u32);
    let (mut heard_at, mut last_at, mut retry_at) = (Instant::now(), 0i64, Instant::now());
    let mut closing: Option<(Instant, Vec<oneshot::Sender<()>>)> = None;
    let mut tick = tokio::time::interval(SHOW_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut why = None;
    let line = |rev: &mut i64, t: &Turn, to: i64, text: &str, fin: bool| {
        *rev += 1;
        json!({"id": format!("{track}-g{epoch}-{}", t.n), "rev": *rev, "track": track, "from_ms": t.from, "to_ms": to.max(t.from),
            "text": text.trim(), "final": fin, "by": BY})
    };
    loop {
        let mut cuts = Vec::new();
        let mut lost: Option<No> = None;
        tokio::select! {
            m = rx.recv(), if closing.is_none() => match m {
                Some(In::Sound(at, s)) => {
                    heard_at = Instant::now();
                    last_at = last_at.max(at + s.len() as i64 / PER_MS);
                    cuts = ear.hear(at, &s);
                }
                Some(In::Finish(done)) => { cuts = ear.stop(); closing = Some((Instant::now() + LAST_WORDS, vec![done])); }
                None => { cuts = ear.stop(); closing = Some((Instant::now() + LAST_WORDS, vec![])); }
            },
            m = async { match ws.as_mut() { Some(s) => s.next().await, None => None } }, if ws.is_some() => match m {
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                    let item = v["item_id"].as_str().unwrap_or("").to_string();
                    let kind = v["type"].as_str().unwrap_or("");
                    // Items come in the order of the turns, and name themselves
                    // by their first word or by the end of their sound.
                    let at = if item.is_empty() || over.contains(&item) { None } else {
                        turns.iter().position(|x| x.item.as_deref() == Some(&item)).or_else(|| {
                            let i = turns.iter().position(|x| x.item.is_none() && x.sent > 0)?;
                            turns[i].item = Some(item.clone());
                            Some(i)
                        })
                    };
                    if kind == "error" {
                        let no = No(0, v["error"]["code"].as_str().unwrap_or("").into(), v["error"]["message"].as_str().unwrap_or("").into());
                        lost = Some(no);
                    } else if let Some(i) = at {
                        if kind.ends_with("input_audio_transcription.delta") {
                            turns[i].text.push_str(v["delta"].as_str().unwrap_or(""));
                        } else if kind.ends_with("input_audio_transcription.completed") || kind.ends_with("input_audio_transcription.failed") {
                            if let Some(t) = turns.remove(i) {
                                let ok = kind.ends_with("completed");
                                let to = t.to.unwrap_or(last_at);
                                let text = v["transcript"].as_str().unwrap_or("").trim();
                                if ok || !t.shown.is_empty() {
                                    lines.push(line(&mut rev, &t, to, if ok { text } else { "" }, true));
                                }
                                if ok {
                                    covered.push((t.from, to));
                                    tally.settled += 1;
                                    fails = 0;
                                }
                                over.insert(item);
                            }
                        }
                    }
                }
                Some(Ok(Message::Close(c))) => lost = Some(No(0, String::new(), format!("the engine closed the connection {}", c.map(|c| c.reason.to_string()).unwrap_or_default()))),
                Some(Ok(_)) => {}
                Some(Err(x)) => lost = Some(No(0, String::new(), x.to_string())),
                None => lost = Some(No(0, String::new(), "the connection ended".into())),
            },
            _ = tick.tick() => {
                if ear.speaking() && heard_at.elapsed() > WENT_QUIET {
                    cuts = ear.stop();
                }
                for t in turns.iter_mut().filter(|t| t.text.trim() != t.shown) {
                    t.shown = t.text.trim().to_string();
                    lines.push(line(&mut rev, t, t.to.unwrap_or(last_at), &t.shown, false));
                }
                if turns.front().is_some_and(|t| t.committed.is_some_and(|c| c.elapsed() > NO_WORDS)) {
                    if let Some(t) = turns.pop_front() {
                        if !t.shown.is_empty() { lines.push(line(&mut rev, &t, t.from, "", true)); }
                    }
                    lost = Some(No(0, String::new(), "a turn got no words back".into()));
                }
                if !lines.is_empty() || !covered.is_empty() {
                    match out(lines.clone(), covered.clone()).await {
                        Some(true) => { lines.clear(); covered.clear(); }
                        Some(false) => break,
                        None => lines.retain(|l| l["final"] == true),
                    }
                }
                if closing.is_none() && turns.is_empty() && heard_at.elapsed() > IDLE { break; }
            }
        }
        for c in cuts {
            match c {
                Cut::Quiet(a, b) => covered.push((a, b)),
                Cut::Open(from) => {
                    tally.turns += 1;
                    turns.push_back(Turn { n: tally.turns, from, to: None, pcm: vec![], sent: 0, committed: None, item: None, text: String::new(), shown: String::new() });
                }
                Cut::Sound(s) => if let Some(t) = turns.back_mut() { tally.sent_ms += s.len() as i64 / PER_MS; t.pcm.extend(s); },
                Cut::Close(to) => if let Some(t) = turns.back_mut() { t.to = Some(to); },
            }
        }
        // Opened with the first sound, so the first words do not wait for it.
        if lost.is_none() && ws.is_none() && (!turns.is_empty() || tally.connects + fails == 0) && Instant::now() >= retry_at {
            match connect(&e).await {
                Ok(s) => { ws = Some(s); tally.connects += 1; }
                Err(no) => lost = Some(no),
            }
        }
        if let (Some(s), None) = (ws.as_mut(), &lost) {
            if let Err(x) = send_turns(s, &mut turns).await {
                lost = Some(No(0, String::new(), x));
            }
        }
        if let Some(no) = lost {
            ws = None;
            // A connection that ended while nobody spoke is opened for the next voice.
            if !turns.is_empty() || tally.connects == 0 {
                fails += 1;
            }
            retry_at = Instant::now() + Duration::from_millis(400 * fails as u64);
            // Every turn still open is sent again, whole.
            for t in turns.iter_mut() {
                (t.sent, t.committed, t.item) = (0, None, None);
                t.text.clear();
            }
            if fatal(&no) || fails >= MAX_FAILS {
                why = Some(no);
                break;
            }
        }
        if closing.as_ref().is_some_and(|(end, _)| (turns.is_empty() && lines.is_empty() && covered.is_empty()) || Instant::now() > *end) {
            break;
        }
    }
    // Unsettled words of turns given up on are taken back; the file has them.
    lines.retain(|l| l["final"] == true);
    for t in turns.iter().filter(|t| !t.shown.is_empty()) {
        lines.push(line(&mut rev, t, t.from, "", true));
    }
    if (!lines.is_empty() || !covered.is_empty()) && out(lines, covered).await.is_none() {
        why = why.or_else(|| Some(No(0, String::new(), "the last lines could not be kept".into())));
    }
    if let Some(mut s) = ws {
        if !matches!(tokio::time::timeout(Duration::from_secs(1), s.close(None)).await, Ok(Ok(()))) {
            tracing::debug!(%track, "[live words] the engine was gone before goodbye");
        }
    }
    for done in closing.map(|c| c.1).unwrap_or_default() {
        if done.send(()).is_err() {
            tracing::debug!(%track, "[live words] nobody waited for the last words");
        }
    }
    (tally, why)
}

async fn send_turns(ws: &mut Socket, turns: &mut VecDeque<Turn>) -> Result<(), String> {
    for t in turns.iter_mut() {
        while t.sent < t.pcm.len() {
            let end = (t.sent + 24_000).min(t.pcm.len());
            let bytes: Vec<u8> = t.pcm[t.sent..end].iter().flat_map(|s| s.to_le_bytes()).collect();
            let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
            ws.send(Message::Text(json!({"type": "input_audio_buffer.append", "audio": b64}).to_string())).await.map_err(|e| e.to_string())?;
            t.sent = end;
        }
        if t.to.is_some() && t.committed.is_none() {
            ws.send(Message::Text(json!({"type": "input_audio_buffer.commit"}).to_string())).await.map_err(|e| e.to_string())?;
            t.committed = Some(Instant::now());
        }
        if t.to.is_none() {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn quiet(ms: i64) -> Vec<i16> {
        (0..ms * PER_MS).map(|i| if i % 2 == 0 { 20 } else { -20 }).collect()
    }
    fn voice(ms: i64) -> Vec<i16> {
        // Loud and soft by turns, as speech is.
        (0..ms * PER_MS).map(|i| ((i as f32 * 0.05).sin() * if i / 2400 % 4 == 3 { 100.0 } else { 6000.0 }) as i16).collect()
    }
    /// Feed `s` in pieces of 250 ms and join the sound of each turn to its length.
    fn hear(e: &mut Ear, at: i64, s: &[i16]) -> Vec<Cut> {
        s.chunks((250 * PER_MS) as usize).enumerate().flat_map(|(i, c)| e.hear(at + i as i64 * 250, c)).collect()
    }
    fn spans(c: &[Cut]) -> Vec<(i64, i64)> {
        let mut out = vec![];
        for x in c {
            match x { Cut::Open(a) => out.push((*a, -1)), Cut::Close(b) => out.last_mut().unwrap().1 = *b, _ => {} }
        }
        out
    }

    #[test]
    fn a_turn_starts_before_the_voice_and_ends_after_a_pause() {
        let mut e = Ear::default();
        let mut s = quiet(3000);
        s.extend(voice(2000));
        s.extend(quiet(4000));
        let c = hear(&mut e, 0, &s);
        let t = spans(&c);
        assert_eq!(t.len(), 1, "{t:?}");
        assert!((2600..3000).contains(&t[0].0) && (5500..5900).contains(&t[0].1), "{t:?}");
        let sent: usize = c.iter().map(|x| if let Cut::Sound(s) = x { s.len() } else { 0 }).sum();
        assert_eq!(sent as i64 / PER_MS, t[0].1 - t[0].0, "exactly the turn is sent, and none of the silence");
        // Quiet and turns together leave no hole.
        let mut at = 0;
        for x in &c {
            match x { Cut::Quiet(a, b) => { assert_eq!(*a, at); at = *b; } Cut::Open(a) => assert_eq!(*a, at), Cut::Close(b) => at = *b, _ => {} }
        }
        assert!(at > 7000, "a long silence is settled as it goes: {at}");
    }

    #[test]
    fn a_steady_noise_is_a_room_and_a_repeat_is_not_heard_twice() {
        let mut e = Ear::default();
        let fan: Vec<i16> = (0..20_000 * PER_MS).map(|i| ((i as f32 * 0.3).sin() * 900.0) as i16).collect();
        let t = spans(&hear(&mut e, 0, &fan));
        assert!(t.len() <= 1 && t.iter().all(|x| x.1 >= 0 && x.1 < 3000), "a fan is a voice for a moment at most: {t:?}");

        let mut e = Ear::default();
        let v = voice(500);
        let n = |c: Vec<Cut>| c.iter().map(|x| if let Cut::Sound(s) = x { s.len() } else { 0 }).sum::<usize>();
        let first = n(e.hear(0, &v));
        assert!(first > 0);
        assert_eq!(n(e.hear(0, &v)), 0, "the same half second, sent again");
        assert!(n(e.hear(500, &v)) > 0);
        // A pause of the recording ends the turn where the sound ended.
        assert_eq!(e.hear(9000, &quiet(20)).first(), Some(&Cut::Close(1000)));
    }

    /// An engine that writes `w<n>` for every half second it is sent, and can hang
    /// up once in the middle of a turn.
    async fn engine(hang_up: bool) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let said = log.clone();
        tokio::spawn(async move {
            let mut hang = hang_up;
            let mut item = 0;
            loop {
                let (s, _) = l.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
                said.lock().unwrap().push("open".into());
                item += 1;
                let (mut n, mut got) = (0, 0usize);
                while let Some(Ok(Message::Text(t))) = ws.next().await {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    let mut say = vec![];
                    match v["type"].as_str().unwrap() {
                        "input_audio_buffer.append" => {
                            got += v["audio"].as_str().unwrap().len() * 3 / 4 / 2;
                            while got as i64 >= (n + 1) * 500 * PER_MS {
                                n += 1;
                                say.push(json!({"type": "conversation.item.input_audio_transcription.delta", "item_id": format!("i{item}"), "delta": format!(" w{n}")}));
                            }
                            if hang && n >= 2 { hang = false; break; }
                        }
                        "input_audio_buffer.commit" => {
                            let all: Vec<String> = (1..=n).map(|i| format!("w{i}")).collect();
                            say.push(json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": format!("i{item}"), "transcript": all.join(" ")}));
                            item += 1; n = 0; got = 0;
                        }
                        k => said.lock().unwrap().push(k.into()),
                    }
                    for s in say { ws.send(Message::Text(s.to_string())).await.unwrap(); }
                }
            }
        });
        (url, log)
    }

    type Heard = (Vec<Value>, Vec<(i64, i64)>);

    async fn run(hang_up: bool) -> (Vec<Value>, Vec<(i64, i64)>, Tally, Vec<String>) {
        let (base, log) = engine(hang_up).await;
        let e = Engine { base, key: "k".into(), model: "m".into(), keywords: vec![], language: None };
        let (tx, rx) = mpsc::channel(256);
        let got: Arc<Mutex<Heard>> = Arc::default();
        let g = got.clone();
        let h = tokio::spawn(listen(e, "mic".into(), 7, rx, move |l, c| { let g = g.clone(); async move { let mut g = g.lock().unwrap(); g.0.extend(l); g.1.extend(c); Some(true) } }, |_| false));
        let mut s = quiet(1000);
        s.extend(voice(2000)); s.extend(quiet(1500)); s.extend(voice(1200)); s.extend(quiet(300));
        for (i, c) in s.chunks((250 * PER_MS) as usize).enumerate() {
            tx.send(In::Sound(i as i64 * 250, c.to_vec())).await.unwrap();
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        let (d, done) = oneshot::channel();
        tx.send(In::Finish(d)).await.unwrap();
        done.await.unwrap();
        let (t, why) = h.await.unwrap();
        assert_eq!(why, None);
        let g = got.lock().unwrap();
        let l = log.lock().unwrap().clone();
        (g.0.clone(), g.1.clone(), t, l)
    }

    #[tokio::test]
    async fn words_show_while_they_are_said_and_settle_under_one_id() {
        let (lines, covered, t, _) = run(false).await;
        let fin: Vec<&Value> = lines.iter().filter(|l| l["final"] == true).collect();
        assert_eq!(fin.len(), 2, "{lines:?}");
        assert_eq!((fin[0]["id"].as_str(), fin[1]["id"].as_str()), (Some("mic-g7-1"), Some("mic-g7-2")));
        let first = lines.iter().position(|l| l["final"] == false).unwrap();
        assert!(first < lines.iter().position(|l| l["final"] == true).unwrap(), "words first, the settled line after");
        let revs: Vec<i64> = lines.iter().map(|l| l["rev"].as_i64().unwrap()).collect();
        assert!(revs.windows(2).all(|w| w[0] < w[1]), "{revs:?}");
        let (a, b) = (covered.iter().map(|c| c.0).min().unwrap(), covered.iter().map(|c| c.1).max().unwrap());
        assert_eq!((a, b), (0, 6000), "all of it is settled: {covered:?}");
        assert_eq!(covered.iter().map(|c| c.1 - c.0).sum::<i64>(), 6000, "once: {covered:?}");
        assert_eq!((t.turns, t.settled, t.connects), (2, 2, 1));
    }

    #[tokio::test]
    async fn a_lost_connection_loses_no_words() {
        let (lines, _, t, log) = run(true).await;
        let fin: Vec<&str> = lines.iter().filter(|l| l["final"] == true).filter_map(|l| l["text"].as_str()).collect();
        assert_eq!(fin.len(), 2, "{lines:?}");
        assert!(fin[0].starts_with("w1 w2 w3 w4"), "the turn it hung up in is whole: {fin:?}");
        assert_eq!((t.settled, t.connects, log.iter().filter(|l| *l == "open").count()), (2, 2, 2));
    }
}
