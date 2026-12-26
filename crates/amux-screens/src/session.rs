//! One viewer's session: grab, encode, send, and act on what the viewer does.

use crate::encoder::{Encoder, Settings};
use crate::flv::Packet;
use crate::{Cursor, Display, Input, Link, Msg, Screen};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::{BTreeSet, VecDeque};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Bytes before the picture: kind, flags, encode time, number, capture time.
pub const HEADER: usize = 16;
/// Pictures sent again once the screen is still, so text settles sharp after
/// a scroll that the bit rate could not carry in full.
const POLISH: u32 = 3;
/// The pointer's place and picture, and the clipboard, are looked at this often.
const POINTER: Duration = Duration::from_millis(33);
const CLIPBOARD: Duration = Duration::from_millis(500);
/// A viewer that says nothing for this long is gone (it pings every second).
const SILENCE: Duration = Duration::from_secs(12);

pub fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// What the viewer asked for, kept within what an encoder can do.
#[derive(Debug, Clone, PartialEq)]
pub struct Want {
    pub w: u32,
    pub h: u32,
    pub fps: u32,
    pub kbps: u32,
    pub window: u32,
    pub paused: bool,
}

impl Default for Want {
    fn default() -> Self {
        Want { w: 1280, h: 800, fps: 60, kbps: 8000, window: 3, paused: true }
    }
}

impl Want {
    pub fn take(&mut self, m: &Value) {
        let n = |k: &str| m[k].as_f64().filter(|v| v.is_finite() && *v > 0.0);
        if let Some(v) = n("w") {
            self.w = v.clamp(160.0, 3840.0) as u32;
        }
        if let Some(v) = n("h") {
            self.h = v.clamp(120.0, 3840.0) as u32;
        }
        if let Some(v) = n("fps") {
            self.fps = v.clamp(5.0, 60.0) as u32;
        }
        if let Some(v) = n("kbps") {
            self.kbps = v.clamp(200.0, 60_000.0) as u32;
        }
        if let Some(v) = n("win") {
            self.window = v.clamp(1.0, 16.0) as u32;
        }
    }

    /// The size to encode: the display fitted into what the viewer shows, never
    /// larger than the display, with even sides (H.264 needs them).
    pub fn fit(&self, source: (u32, u32)) -> (u32, u32) {
        let (sw, sh) = (source.0.max(2) as f64, source.1.max(2) as f64);
        let k = (self.w as f64 / sw).min(self.h as f64 / sh).min(1.0);
        let even = |v: f64| ((v / 2.0).round() as u32 * 2).max(2);
        if k > 0.97 {
            return (source.0 & !1, source.1 & !1);
        }
        (even(sw * k), even(sh * k))
    }
}

pub fn frame(key: bool, encode_ms: f64, seq: u32, captured_ms: f64, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + data.len());
    out.push(1);
    out.push(key as u8);
    out.extend_from_slice(&((encode_ms * 100.0).clamp(0.0, 65535.0) as u16).to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&captured_ms.to_be_bytes());
    out.extend_from_slice(data);
    out
}

/// "avc1.PPCCLL" from an avcC record: the decoder is told what it will get.
pub fn codec_string(avcc: &[u8]) -> Option<String> {
    let [1, p, c, l, ..] = avcc else { return None };
    Some(format!("avc1.{p:02x}{c:02x}{l:02x}"))
}

fn displays_json(all: &[Display], current: &str) -> Value {
    json!({ "t": "displays", "current": current, "displays": all.iter().map(|d| json!({
        "id": d.id, "name": d.name, "x": d.x, "y": d.y, "w": d.w, "h": d.h, "main": d.main })).collect::<Vec<_>>() })
}

fn cursor_json(c: &Cursor) -> Value {
    json!({ "t": "cursor", "rgba": b64(&c.rgba), "w": c.w, "h": c.h, "hx": c.hx, "hy": c.hy, "scale": 1 })
}

enum Event {
    Viewer(Msg),
    Gone,
    Packet(u32, Result<Packet, String>),
}

/// How a session went, for the log line that closes it.
#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub frames: u64,
    pub inputs: u64,
    pub encoders: u32,
    pub seconds: u64,
    pub why: String,
}

/// Runs until the viewer leaves. Blocking: call it on its own thread.
pub fn run(mut screen: Box<dyn Screen>, link: Link) -> Summary {
    let started = Instant::now();
    let Link { tx, mut rx } = link;
    let (events, inbox) = mpsc::channel::<Event>();
    let from_viewer = events.clone();
    std::thread::spawn(move || {
        while let Some(m) = rx.blocking_recv() {
            if from_viewer.send(Event::Viewer(m)).is_err() {
                return;
            }
        }
        crate::unheeded("a last message or release", from_viewer.send(Event::Gone));
    });
    let mut s = Session {
        screen: &mut *screen, tx, events, started,
        want: Want::default(), encoder: None, generation: 0, seq: 0, acked: 0, fed: VecDeque::new(),
        pixels: vec![], dirty: true, polish: 0, last_feed: Instant::now() - Duration::from_secs(1),
        force_key: false, view_only: false, keys: BTreeSet::new(), buttons: BTreeSet::new(),
        at: (0.5, 0.5), moved_by_viewer: Instant::now(), last_pointer: None, current: String::new(),
        failures: 0, sum: Summary::default(),
    };
    let why = s.turn(&inbox);
    s.let_go();
    let mut sum = s.sum;
    sum.seconds = started.elapsed().as_secs();
    sum.why = why;
    sum
}

struct Session<'a> {
    screen: &'a mut dyn Screen,
    tx: tokio::sync::mpsc::Sender<Msg>,
    events: mpsc::Sender<Event>,
    started: Instant,
    want: Want,
    encoder: Option<Encoder>,
    /// Which encoder a packet came from: the last words of a replaced one are dropped.
    generation: u32,
    seq: u32,
    acked: u32,
    /// (captured, handed to the encoder) for pictures still inside it.
    fed: VecDeque<(f64, Instant)>,
    pixels: Vec<u8>,
    dirty: bool,
    polish: u32,
    last_feed: Instant,
    force_key: bool,
    view_only: bool,
    keys: BTreeSet<String>,
    buttons: BTreeSet<u8>,
    at: (f64, f64),
    moved_by_viewer: Instant,
    last_pointer: Option<(f64, f64)>,
    current: String,
    failures: u32,
    sum: Summary,
}

impl Session<'_> {
    fn ms(&self) -> f64 {
        self.started.elapsed().as_secs_f64() * 1000.0
    }

    fn say(&self, v: Value) -> bool {
        self.tx.blocking_send(Msg::Text(v.to_string())).is_ok()
    }

    fn turn(&mut self, inbox: &mpsc::Receiver<Event>) -> String {
        let (mut heard, mut pointer_at, mut clip_at) = (Instant::now(), Instant::now(), Instant::now());
        self.show_displays();
        loop {
            let now = Instant::now();
            let interval = Duration::from_secs_f64(1.0 / self.want.fps as f64);
            // The next moment something is due: a picture, or a look at the pointer.
            let frame_due = (self.last_feed + interval).saturating_duration_since(now);
            let room = !self.want.paused && self.in_flight() < self.want.window;
            let wait = if room { frame_due.min(POINTER) } else { POINTER };
            match inbox.recv_timeout(wait) {
                Ok(Event::Viewer(m)) => {
                    heard = Instant::now();
                    if let Err(why) = self.viewer(m) {
                        return why;
                    }
                    // Everything already waiting is taken before the next grab, so a
                    // burst of pointer moves never queues behind pictures.
                    while let Ok(e) = inbox.try_recv() {
                        if let Err(why) = self.event(e) {
                            return why;
                        }
                    }
                }
                Ok(e) => {
                    if let Err(why) = self.event(e) {
                        return why;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return "viewer closed".into(),
            }
            if heard.elapsed() > SILENCE {
                return "the viewer went silent".into();
            }
            if pointer_at.elapsed() >= POINTER {
                pointer_at = Instant::now();
                if !self.pointer() {
                    return "viewer closed".into();
                }
            }
            if clip_at.elapsed() >= CLIPBOARD {
                clip_at = Instant::now();
                if let Some(text) = self.screen.clipboard() {
                    self.say(json!({ "t": "clip", "text": text }));
                }
            }
            if let Err(why) = self.picture(interval) {
                self.say(json!({ "t": "error", "code": "capture_failed", "error": why }));
                return why;
            }
        }
    }

    fn event(&mut self, e: Event) -> Result<(), String> {
        match e {
            Event::Viewer(m) => self.viewer(m),
            Event::Gone => Err("viewer closed".into()),
            Event::Packet(g, p) if g == self.generation => self.packet(p),
            Event::Packet(..) => Ok(()),
        }
    }

    fn in_flight(&self) -> u32 {
        self.seq.saturating_sub(self.acked) + self.fed.len() as u32
    }

    fn picture(&mut self, interval: Duration) -> Result<(), String> {
        if self.want.paused || self.in_flight() >= self.want.window || self.last_feed.elapsed() < interval {
            return Ok(());
        }
        if self.screen.changed() {
            self.dirty = true;
        }
        let refine = !self.dirty && self.polish > 0 && self.last_feed.elapsed() > Duration::from_millis(90);
        if !self.dirty && !refine && !self.force_key {
            return Ok(());
        }
        let source = self.screen.size();
        let now = Settings { source, out: self.want.fit(source), fps: self.want.fps, kbps: self.want.kbps };
        if self.force_key || self.encoder.as_ref().is_none_or(|e| e.settings.worth_a_restart(&now)) {
            self.start_encoder(now)?;
        }
        let captured = self.ms();
        if self.dirty || self.pixels.is_empty() || self.force_key {
            self.screen.grab(&mut self.pixels)?;
            self.polish = POLISH;
        } else {
            self.polish -= 1;
        }
        if self.pixels.len() != source.0 as usize * source.1 as usize * 4 {
            // The display changed size between the two calls; the next turn sees it.
            self.pixels.clear();
            return Ok(());
        }
        self.dirty = false;
        self.force_key = false;
        self.last_feed = Instant::now();
        self.fed.push_back((captured, Instant::now()));
        let fed = match self.encoder.as_mut() {
            Some(e) => e.feed(&self.pixels),
            None => Ok(()),
        };
        if let Err(why) = fed {
            self.encoder_failed(why)?;
        }
        Ok(())
    }

    fn start_encoder(&mut self, s: Settings) -> Result<(), String> {
        self.generation += 1;
        self.fed.clear();
        let (events, generation) = (self.events.clone(), self.generation);
        self.encoder = Some(Encoder::start(s, move |p| {
            crate::unheeded("a last message or release", events.send(Event::Packet(generation, p)));
        })?);
        self.sum.encoders += 1;
        self.dirty = true;
        Ok(())
    }

    /// An encoder that dies is replaced; one that keeps dying ends the session
    /// with its own words, so the viewer is not left on a still picture.
    fn encoder_failed(&mut self, why: String) -> Result<(), String> {
        self.failures += 1;
        tracing::warn!(why = %why, failures = self.failures, measured = true, n_considered = 1,
            verdict = "screens_encoder_failed", "[screens] the encoder stopped");
        self.encoder = None;
        self.fed.clear();
        self.dirty = true;
        if self.failures > 3 {
            return Err(why);
        }
        Ok(())
    }

    fn packet(&mut self, p: Result<Packet, String>) -> Result<(), String> {
        let sent = match p {
            Err(why) => return self.encoder_failed(why),
            Ok(Packet::Config(avcc)) => {
                let (w, h) = self.encoder.as_ref().map(|e| e.settings.out).unwrap_or((0, 0));
                let codec = codec_string(&avcc).ok_or("the encoder's settings are not H.264")?;
                self.say(json!({ "t": "config", "codec": codec, "desc": b64(&avcc), "w": w, "h": h }))
            }
            Ok(Packet::Frame { key, data }) => {
                let (captured, handed) = self.fed.pop_front().unwrap_or((self.ms(), Instant::now()));
                self.seq += 1;
                self.sum.frames += 1;
                self.failures = 0;
                let ms = handed.elapsed().as_secs_f64() * 1000.0;
                self.tx.blocking_send(Msg::Bin(frame(key, ms, self.seq, captured, &data))).is_ok()
            }
        };
        if sent { Ok(()) } else { Err("viewer closed".into()) }
    }

    fn show_displays(&mut self) {
        let all = self.screen.displays();
        if !all.iter().any(|d| d.id == self.current) {
            self.current = all.iter().find(|d| d.main).or(all.first()).map(|d| d.id.clone()).unwrap_or_default();
        }
        self.say(displays_json(&all, &self.current));
    }

    fn pointer(&mut self) -> bool {
        if let Some(c) = self.screen.cursor() {
            if !self.say(cursor_json(&c)) {
                return false;
            }
        }
        let at = self.screen.pointer();
        if at == self.last_pointer {
            return true;
        }
        self.last_pointer = at;
        // The viewer draws its own pointer; it is told only of moves it did not make.
        match at {
            Some((x, y)) if self.moved_by_viewer.elapsed() > Duration::from_millis(250) => {
                self.at = (x, y);
                self.say(json!({ "t": "pos", "x": x, "y": y }))
            }
            _ => true,
        }
    }

    fn act(&mut self, i: Input) {
        if self.view_only {
            return;
        }
        self.sum.inputs += 1;
        if let Err(why) = self.screen.input(i) {
            self.say(json!({ "t": "note", "note": why }));
        }
    }

    fn viewer(&mut self, m: Msg) -> Result<(), String> {
        let Msg::Text(text) = m else { return Ok(()) };
        let Ok(m) = serde_json::from_str::<Value>(&text) else { return Ok(()) };
        let n = |k: &str| m[k].as_f64().filter(|v| v.is_finite());
        let str_of = |k: &str| m[k].as_str().unwrap_or("").to_string();
        if let (Some(x), Some(y)) = (n("x"), n("y")) {
            self.at = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
        }
        let (x, y) = self.at;
        let down = m["d"].as_i64() == Some(1);
        match m["t"].as_str().unwrap_or("") {
            "ack" => self.acked = self.acked.max(n("seq").unwrap_or(0.0) as u32).min(self.seq),
            "m" => {
                self.moved_by_viewer = Instant::now();
                self.act(Input::Move { x, y });
            }
            "b" => {
                let button = n("b").unwrap_or(0.0).clamp(0.0, 2.0) as u8;
                self.moved_by_viewer = Instant::now();
                if down { self.buttons.insert(button) } else { self.buttons.remove(&button) };
                self.act(Input::Button { x, y, button, down });
            }
            "w" => self.act(Input::Wheel { dx: n("dx").unwrap_or(0.0), dy: n("dy").unwrap_or(0.0) }),
            "k" => {
                let key = str_of("k");
                if !key.is_empty() {
                    if down { self.keys.insert(key.clone()) } else { self.keys.remove(&key) };
                    self.act(Input::Key { key, down });
                }
            }
            "text" => self.act(Input::Text(str_of("s"))),
            "clip" if !self.view_only => self.screen.set_clipboard(str_of("text")),
            "ping" => {
                self.say(json!({ "t": "pong", "at": m["at"], "host": self.ms() }));
            }
            "rate" => self.want.take(&m),
            "start" => {
                self.want.take(&m);
                self.want.paused = false;
                self.view_only = m["view_only"].as_bool().unwrap_or(self.view_only);
                self.acked = self.seq;
                self.force_key = true;
            }
            "pause" => {
                self.want.paused = true;
                self.let_go();
            }
            "key" => self.force_key = true,
            "view_only" => {
                self.let_go();
                self.view_only = m["on"].as_bool().unwrap_or(true);
            }
            "release" => self.let_go(),
            "display" if str_of("id") != self.current => {
                self.let_go();
                let id = str_of("id");
                match self.screen.select(&id) {
                    Ok(()) => {
                        self.current = id;
                        self.pixels.clear();
                        self.force_key = true;
                    }
                    Err(why) => { self.say(json!({ "t": "note", "note": why })); }
                }
                self.show_displays();
            }
            _ => {}
        }
        Ok(())
    }

    /// Nothing the viewer pressed stays down once it cannot let go itself.
    fn let_go(&mut self) {
        for key in std::mem::take(&mut self.keys) {
            crate::unheeded("a last message or release", self.screen.input(Input::Key { key, down: false }));
        }
        let (x, y) = self.at;
        for button in std::mem::take(&mut self.buttons) {
            crate::unheeded("a last message or release", self.screen.input(Input::Button { x, y, button, down: false }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_fits_the_viewer_and_is_never_enlarged() {
        let w = |w, h| Want { w, h, ..Want::default() };
        assert_eq!(w(1280, 1280).fit((2560, 1440)), (1280, 720));
        assert_eq!(w(3840, 2160).fit((1920, 1080)), (1920, 1080));
        assert_eq!(w(1900, 1080).fit((1921, 1081)), (1920, 1080), "nearly the same size is not scaled");
        let (a, b) = w(333, 777).fit((1366, 768));
        assert_eq!((a % 2, b % 2), (0, 0));
    }

    #[test]
    fn a_request_is_kept_within_bounds() {
        let mut w = Want::default();
        w.take(&json!({ "w": 1e9, "h": -4, "fps": 500, "kbps": 1, "win": 99 }));
        assert_eq!((w.w, w.h, w.fps, w.kbps, w.window), (3840, 800, 60, 200, 16));
    }

    #[test]
    fn a_frame_says_what_it_is() {
        let f = frame(true, 1.5, 7, 12.25, &[1, 2]);
        assert_eq!((f[0], f[1], u16::from_be_bytes([f[2], f[3]])), (1, 1, 150));
        assert_eq!(u32::from_be_bytes(f[4..8].try_into().unwrap()), 7);
        assert_eq!(f64::from_be_bytes(f[8..16].try_into().unwrap()), 12.25);
        assert_eq!(&f[HEADER..], [1, 2]);
        assert_eq!(codec_string(&[1, 0x64, 0, 0x33, 0xff]).as_deref(), Some("avc1.640033"));
    }

    mod live {
        use super::*;
        use crate::synthetic::Synthetic;
        use tokio::sync::mpsc::{channel, Receiver, Sender};

        type Heard = std::sync::Arc<std::sync::Mutex<Vec<Input>>>;
        fn open() -> (Sender<Msg>, Receiver<Msg>, Heard, std::thread::JoinHandle<Summary>) {
            let (to_host, rx) = channel(64);
            let (tx, from_host) = channel(64);
            let screen = Synthetic::new(320, 200);
            let log = screen.log.clone();
            (to_host, from_host, log, std::thread::spawn(move || run(Box::new(screen), Link { tx, rx })))
        }
        fn say(tx: &Sender<Msg>, v: Value) {
            tx.blocking_send(Msg::Text(v.to_string())).unwrap();
        }
        fn next(rx: &mut Receiver<Msg>) -> Option<Msg> {
            let until = Instant::now() + Duration::from_millis(1500);
            while Instant::now() < until {
                if let Ok(m) = rx.try_recv() {
                    return Some(m);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            None
        }

        #[test]
        fn the_window_holds_pictures_back_until_the_viewer_has_drawn() {
            if !crate::encoder::available() {
                eprintln!("skipped: no ffmpeg on this machine");
                return;
            }
            let (tx, mut rx, _, h) = open();
            say(&tx, json!({ "t": "start", "w": 320, "h": 200, "fps": 60, "kbps": 2000, "win": 2 }));
            let (mut frames, mut config) = (vec![], false);
            while let Some(m) = next(&mut rx) {
                match m {
                    Msg::Text(t) => config |= t.contains("\"config\""),
                    Msg::Bin(b) => frames.push(b),
                }
            }
            assert!(config);
            assert_eq!(frames.len(), 2, "two may be on their way, and no more without an ack");
            assert_eq!((frames[0][1], frames[1][1]), (1, 0), "a whole picture, then a change to it");
            say(&tx, json!({ "t": "ack", "seq": 2 }));
            let more = std::iter::from_fn(|| next(&mut rx)).filter(|m| matches!(m, Msg::Bin(_))).count();
            assert_eq!(more, 2);
            drop(tx);
            assert_eq!(h.join().unwrap().why, "viewer closed");
        }

        #[test]
        fn what_was_pressed_is_let_go_when_the_viewer_vanishes() {
            let (tx, _rx, log, h) = open();
            say(&tx, json!({ "t": "k", "k": "Meta", "d": 1 }));
            say(&tx, json!({ "t": "b", "b": 0, "d": 1, "x": 0.25, "y": 2 }));
            drop(tx);
            h.join().unwrap();
            assert_eq!(*log.lock().unwrap(), [
                Input::Key { key: "Meta".into(), down: true },
                Input::Button { x: 0.25, y: 1.0, button: 0, down: true },
                Input::Key { key: "Meta".into(), down: false },
                Input::Button { x: 0.25, y: 1.0, button: 0, down: false },
            ]);
        }

        #[test]
        fn view_only_moves_nothing() {
            let (tx, _rx, log, h) = open();
            say(&tx, json!({ "t": "view_only", "on": true }));
            say(&tx, json!({ "t": "text", "s": "rm" }));
            say(&tx, json!({ "t": "b", "b": 0, "d": 1 }));
            drop(tx);
            h.join().unwrap();
            assert!(log.lock().unwrap().iter().all(|i| matches!(i, Input::Button { down: false, .. })));
        }
    }
}
