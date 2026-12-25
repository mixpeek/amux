//! The meeting notetaker: give amux a Google Meet link and it joins the call,
//! says so in the chat, and records and transcribes it with each line under
//! the name of whoever said it (owner, 2026-12-23, MSG-164643: "create a
//! meeting, invite Fireflies, have it join. The full experience that Fireflies
//! offers, we should be building into amux Record").
//!
//! - `POST /api/recordings/notetaker {url, title?}`  join a meeting
//! - `GET  /api/recordings/notetaker`                every notetaker since the server started
//! - `POST /api/recordings/notetaker/{id}/{pause|resume|leave}`
//!
//! Where it joins from: a tab in a minimized window of the owner's Chrome,
//! through the relay `amux cdp` keeps (skills/chrome-cdp/scripts/relay.mjs).
//! Google turns away a browser nobody is signed in to, and a Google sign-in
//! cannot be copied to another browser, so the notetaker uses an account that
//! is signed in there (`recordings_notetaker_account`, an email; empty is the
//! browser's first account). It is let in, or not, like anybody else: amux
//! does not hide what it is or answer a challenge.
//!
//! What it does there is `notetaker_meet.js`. This side writes the sound into
//! an ordinary recording session (recording_sessions.rs), so live words,
//! notes, questions and filing are the ones every recording has, and puts the
//! page's speaker turns on the track (`turns`), where recording_live.rs cuts
//! the sound and names the lines.
//!
//! It leaves when it is told to (here, or "/amux leave" in the chat), when the
//! call ends, or a minute after everybody else has gone. Only the owner may
//! send one: it speaks to people outside in the owner's name.
//!
//! Verdicts: notetaker_joined, notetaker_not_admitted, notetaker_left,
//! notetaker_failed, notetaker_step_failed.

use super::recordings;
use super::{recording_sessions as sessions, recording_stream as stream, AppState};
use crate::integrations::browser::CdpClient;
use axum::extract::{Path as AxPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::Digest as _;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const PAGE_JS: &str = include_str!("notetaker_meet.js");
pub(crate) const PREF_ACCOUNT: &str = "recordings_notetaker_account";
const TRACK: &str = "system";
/// How long it waits to be let in.
const LOBBY: Duration = Duration::from_secs(10 * 60);
/// Alone this long after others were there: the meeting is over.
const ALONE: Duration = Duration::from_secs(60);
/// In the call this long and nobody came.
const NOBODY: Duration = Duration::from_secs(15 * 60);
const MAX_CALL: Duration = Duration::from_secs(5 * 3600);
const POLL: Duration = Duration::from_secs(2);
/// Polls in a row the page may not answer before the tab counts as gone.
const DEAF_POLLS: u32 = 15;
const NOTICE: &str = "Hi, this is the amux notetaker. I am recording this call and writing notes. Type /amux pause, /amux resume or /amux leave.";

/// Every notetaker of this server run, by id (a ULID, so in the order they were sent).
static ALL: Mutex<BTreeMap<String, Value>> = Mutex::new(BTreeMap::new());

fn all() -> std::sync::MutexGuard<'static, BTreeMap<String, Value>> {
    ALL.lock().unwrap_or_else(|p| p.into_inner())
}

fn set(id: &str, f: impl FnOnce(&mut Value)) {
    if let Some(v) = all().get_mut(id) {
        f(v);
        v["updated_at"] = json!(now_ms());
    }
}

/// The word waiting for it (pause, resume, leave), once.
fn told(id: &str) -> Option<String> {
    all().get_mut(id).and_then(|v| v["told"].take().as_str().map(str::to_string))
}

fn now_ms() -> i64 {
    (crate::config::now_f64() * 1000.0) as i64
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/notetaker", get(list).post(send))
        .route("/notetaker/{id}/{action}", post(act))
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({"ok": false, "error": msg.into()}))).into_response()
}

fn not_the_owner(headers: &HeaderMap) -> Option<Response> {
    (!super::standing_approvals::is_owner_request(headers))
        .then(|| err(StatusCode::FORBIDDEN, "only the owner sends a notetaker: it joins a call with other people in the owner's name"))
}

/// The meeting code in a Google Meet link, or in a bare code.
pub(crate) fn meet_code(url: &str) -> Option<String> {
    let u = url.trim();
    let u = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://")).unwrap_or(u);
    let u = u.strip_prefix("meet.google.com/").unwrap_or(u);
    let code = u.split(['?', '#', '/']).next().unwrap_or("").to_lowercase();
    let parts: Vec<&str> = code.split('-').collect();
    (parts.iter().map(|p| p.len()).collect::<Vec<_>>() == [3, 4, 3] && parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_lowercase())))
        .then_some(code)
}

/// The Google account it joins with, or "" for the browser's first one.
fn account(state: &AppState) -> String {
    state.store.read().ok()
        .and_then(|c| c.query_row("SELECT value FROM prefs WHERE key=?1", [PREF_ACCOUNT], |r| r.get::<_, String>(0)).ok())
        .map(|v| serde_json::from_str::<String>(&v).unwrap_or(v)).unwrap_or_default().trim().to_string()
}

async fn list(State(state): State<AppState>) -> Response {
    let rows: Vec<Value> = all().values().rev().cloned().collect();
    Json(json!({"notetakers": rows, "account": account(&state), "measured": true, "n_considered": rows.len()})).into_response()
}

fn over(v: &Value) -> bool {
    matches!(v["state"].as_str(), Some("done" | "failed"))
}

async fn send(State(state): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    if let Some(r) = not_the_owner(&headers) {
        return r;
    }
    let Some(code) = meet_code(b["url"].as_str().unwrap_or("")) else {
        return err(StatusCode::BAD_REQUEST, "that is not a Google Meet link, like https://meet.google.com/abc-defg-hij. Zoom and Teams calls are recorded with Record mic in the Mac app");
    };
    let id = ulid::Ulid::new().to_string();
    let v = {
        let mut all = all();
        if let Some(v) = all.values().find(|v| v["code"] == code.as_str() && !over(v)) {
            return Json(json!({"ok": true, "already": true, "notetaker": v})).into_response();
        }
        let title: String = b["title"].as_str().unwrap_or("").trim().chars().take(200).collect();
        let v = json!({"id": id, "code": code, "url": format!("https://meet.google.com/{code}"), "title": title, "state": "joining", "say": "Opening the meeting",
            "started_at": now_ms(), "updated_at": now_ms(), "recording": Value::Null, "people": [], "paused": false, "told": Value::Null,
            "created_by": super::attribution::origin()});
        all.insert(id.clone(), v.clone());
        v
    };
    // A4: the call task acts for whoever sent the notetaker, so its writes
    // (the recording it opens and files) carry that actor.
    crate::db::interactions::spawn(run(state, id, code));
    (StatusCode::ACCEPTED, Json(json!({"ok": true, "notetaker": v}))).into_response()
}

async fn act(headers: HeaderMap, AxPath((id, action)): AxPath<(String, String)>) -> Response {
    if let Some(r) = not_the_owner(&headers) {
        return r;
    }
    if !matches!(action.as_str(), "pause" | "resume" | "leave") {
        return err(StatusCode::BAD_REQUEST, "pause, resume or leave");
    }
    match all().get_mut(&id) {
        None => err(StatusCode::NOT_FOUND, "no notetaker with that id"),
        Some(v) if over(v) => err(StatusCode::CONFLICT, "that notetaker has left already"),
        Some(v) => {
            // Asked to leave stays asked, whatever is pressed after it.
            if v["told"] != "leave" {
                v["told"] = json!(action);
            }
            Json(json!({"ok": true, "notetaker": v})).into_response()
        }
    }
}

// ---- the tab -----------------------------------------------------------------------

/// Something small did not work and the call goes on.
fn hiccup(what: &str, why: &str) {
    tracing::warn!(what, why, measured = true, n_considered = 1, verdict = "notetaker_step_failed", "[notetaker] a step did not work; it goes on");
}

struct Tab {
    cdp: CdpClient,
    target: String,
    session: String,
}

impl Tab {
    async fn open() -> Result<Tab, String> {
        let port: u16 = std::env::var("CDP_RELAY_PORT").ok().and_then(|p| p.trim().parse().ok()).unwrap_or(9322);
        let url = format!("ws://127.0.0.1:{port}/devtools/browser/relay");
        let mut cdp = match CdpClient::connect(&url).await {
            Ok(c) => c,
            Err(_) => {
                // The relay starts with the first `amux cdp` command.
                let mut c = tokio::process::Command::new(super::boxes::amux_cli());
                c.args(["cdp", "list"]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true);
                if let Ok(mut child) = c.spawn() {
                    if tokio::time::timeout(Duration::from_secs(60), child.wait()).await.is_err() {
                        hiccup("the Chrome relay", "it did not start within 60 s");
                    }
                }
                CdpClient::connect(&url).await.map_err(|_| "amux could not reach Chrome on this Mac. Open Chrome and click Allow if it asks about debugging, then try again".to_string())?
            }
        };
        let t = Duration::from_secs(60);
        let e = |e: anyhow::Error| format!("Chrome did not open a tab: {e}");
        let made = cdp.call("Target.createTarget", json!({"url": "about:blank", "newWindow": true, "background": true}), t).await.map_err(e)?;
        let target = made["targetId"].as_str().unwrap_or("").to_string();
        if let Ok(w) = cdp.call("Browser.getWindowForTarget", json!({"targetId": target}), t).await {
            // Off the owner's screen; it works all the same (`amux cdp open` does this too).
            if let Err(e) = cdp.call("Browser.setWindowBounds", json!({"windowId": w["windowId"], "bounds": {"windowState": "minimized"}}), t).await {
                hiccup("minimizing its window", &e.to_string());
            }
        }
        let at = cdp.call("Target.attachToTarget", json!({"targetId": target, "flatten": true}), t).await.map_err(e)?;
        let mut tab = Tab { cdp, target, session: at["sessionId"].as_str().unwrap_or("").to_string() };
        for (m, p) in [
            ("Emulation.setFocusEmulationEnabled", json!({"enabled": true})),
            ("Page.enable", json!({})),
            ("Page.addScriptToEvaluateOnNewDocument", json!({"source": PAGE_JS})),
        ] {
            if let Err(e) = tab.call(m, p).await {
                tab.close().await;
                return Err(e);
            }
        }
        Ok(tab)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.cdp.call_in(Some(&self.session), method, params, Duration::from_secs(20), None).await.map_err(|e| e.to_string())
    }

    /// Run `js` as if the owner had clicked: a page may only start sound then.
    async fn ask(&mut self, js: &str) -> Result<Value, String> {
        let r = self.call("Runtime.evaluate", json!({"expression": js, "userGesture": true, "awaitPromise": true, "returnByValue": true})).await?;
        if r["exceptionDetails"].is_object() {
            return Err(r["exceptionDetails"]["exception"]["description"].as_str().unwrap_or("the page refused").chars().take(300).collect());
        }
        Ok(r["result"]["value"].clone())
    }

    /// `ask`, where a failure is only worth a line in the log. True when the page did it.
    async fn tell(&mut self, js: &str) -> bool {
        self.ask(js).await.map_err(|e| hiccup(js, &e)).is_ok()
    }

    async fn close(&mut self) {
        let target = self.target.clone();
        if let Err(e) = self.cdp.call("Target.closeTarget", json!({"targetId": target}), Duration::from_secs(10)).await {
            hiccup("closing its tab", &e.to_string());
        }
    }
}

// ---- a call --------------------------------------------------------------------------

async fn run(state: AppState, id: String, code: String) {
    let t0 = Instant::now();
    let title = format!("Notetaker in {code}");
    let say = |now| super::ops::report_soon(&state.store, "notetaker.call", &id, &title, "", now);
    say(super::ops::Now::Running { done: None, total: None, note: "Joining the meeting" }).await;
    let mut tab = match Tab::open().await {
        Ok(t) => t,
        Err(e) => {
            failed(&id, &e);
            return say(super::ops::Now::Failed(&e)).await;
        }
    };
    let out = attend(&state, &id, &code, &mut tab).await;
    tab.close().await;
    match out {
        Ok(why) => {
            say(super::ops::Now::Done(why)).await;
            set(&id, |v| { v["state"] = json!("done"); v["say"] = json!(why); });
            tracing::info!(id = %id, secs = t0.elapsed().as_secs(), why, measured = true, n_considered = 1, verdict = "notetaker_left",
                "[notetaker] it left the meeting; the recording is filed");
        }
        Err(e) => {
            failed(&id, &e);
            say(super::ops::Now::Failed(&e)).await;
        }
    }
}

/// A12: every action the notetaker takes on the owner's Chrome page (join,
/// start, the chat notice with its text, a command it obeys, leave) goes to
/// the durable browser audit record, attributed to whoever sent it.
async fn audit(state: &AppState, id: &str, action: &str, mut data: Value) {
    let by = all().get(id).and_then(|v| v["created_by"]["by"].as_str().map(str::to_string));
    if let Some(o) = data.as_object_mut() {
        o.insert("notetaker".into(), json!(id));
        o.insert("action".into(), json!(action));
    }
    super::browser::record_browser_event(state, by.as_deref(), "notetaker", "notetaker", data).await;
}

fn failed(id: &str, why: &str) {
    set(id, |v| { v["state"] = json!("failed"); v["say"] = json!(why); });
    tracing::warn!(id, why, measured = true, n_considered = 1, verdict = "notetaker_failed", "[notetaker] it did not finish a meeting");
}

/// Join, record until it is over, file the recording. Ok says why it left.
async fn attend(state: &AppState, id: &str, code: &str, tab: &mut Tab) -> Result<&'static str, String> {
    let account = Some(account(state)).filter(|a| !a.is_empty()).unwrap_or_else(|| "0".into());
    // hl=en: the page is read in English whatever language the account uses.
    tab.call("Page.navigate", json!({"url": format!("https://meet.google.com/{code}?hl=en&authuser={}", super::converse::urlencode(&account))})).await?;

    let t0 = Instant::now();
    loop {
        tokio::time::sleep(POLL).await;
        if told(id).as_deref() == Some("leave") {
            return Ok("Cancelled before it was let in");
        }
        // The page is replaced as it loads, so one unanswered question is normal.
        let at = tab.ask("window.__amuxNote && __amuxNote.step()").await.unwrap_or_default();
        match at["at"].as_str() {
            Some("in") => {
                audit(state, id, "joined", json!({"code": code, "waited_s": t0.elapsed().as_secs()})).await;
                break;
            }
            Some("waiting") => set(id, |v| { v["state"] = json!("waiting"); v["say"] = json!("Waiting for someone in the meeting to let it in"); }),
            Some(w @ ("refused" | "ended" | "signed_out")) => {
                tracing::warn!(id, at = w, page = at["why"].as_str().unwrap_or(""), measured = true, n_considered = 1, verdict = "notetaker_not_admitted",
                    "[notetaker] Google Meet did not let it in");
                return Err(match w {
                    "signed_out" => "Chrome is not signed in to Google, so the notetaker cannot join. Sign in to Google in Chrome, then try again".into(),
                    "ended" => "That meeting is over".into(),
                    _ => format!("Google Meet did not let the notetaker in: {}", at["why"].as_str().unwrap_or("")),
                });
            }
            _ => {}
        }
        if t0.elapsed() > LOBBY {
            return Err("Nobody let the notetaker in within 10 minutes".into());
        }
    }

    let recording = tab.ask("__amuxNote.start()").await? == json!(true);
    audit(state, id, "start_recording", json!({"ok": recording})).await;
    if !recording {
        return Err("Chrome did not let the page record its sound".into());
    }
    let started = now_ms();
    let rec = format!("nt{}", ulid::Ulid::new().to_string().to_lowercase());
    let tz = chrono::Local::now().offset().local_minus_utc() / 60;
    let opened = sessions::open_route(State(state.clone()), Json(json!({"id": rec, "started_at": started, "mime": "audio/webm", "chunk_kind": "bytes",
        "tracks": [TRACK], "device": "amux notetaker", "tz_offset_min": tz}))).await;
    if !opened.status().is_success() {
        return Err(format!("the recording could not be opened (HTTP {})", opened.status()));
    }
    set(id, |v| { v["state"] = json!("recording"); v["say"] = json!("Recording"); v["recording"] = json!(rec); v["joined_at"] = json!(started); });
    tracing::info!(id, recording = %rec, waited_s = t0.elapsed().as_secs(), measured = true, n_considered = 1, verdict = "notetaker_joined",
        "[notetaker] it is in the meeting and recording");
    for _ in 0..5 {
        if tab.ask("__amuxNote.openChat()").await == Ok(json!(true)) {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let told_them = tab.ask(&format!("__amuxNote.say({})", json!(NOTICE))).await == Ok(json!(true));
    set(id, |v| v["announced"] = json!(told_them));
    audit(state, id, "chat_notice", json!({"text": NOTICE, "ok": told_them, "recording": rec})).await;

    let why = follow(state, id, &rec, started, tab).await;
    // Whatever ended it, what was recorded is filed.
    let filed = sessions::finish_route(State(state.clone()), AxPath(rec.clone()), Json(json!({"ended_at": now_ms()}))).await;
    if !filed.status().is_success() {
        tracing::warn!(id, recording = %rec, status = filed.status().as_u16(), measured = true, n_considered = 1, verdict = "notetaker_failed",
            "[notetaker] the recording was not filed at once; the recordings job files it");
    }
    why
}

/// The call, two seconds at a time, until it is over.
async fn follow(state: &AppState, id: &str, rec: &str, started: i64, tab: &mut Tab) -> Result<&'static str, String> {
    let dir = recordings::folder(state).await.map_err(|_| "the recordings folder is not there".to_string())?;
    let t0 = Instant::now();
    let (mut ack, mut seq, mut deaf) = (-1i64, 0u64, 0u32);
    let mut last_company: Option<Instant> = None;
    let mut turns_sent = Value::Null;
    let mut ending: Option<&'static str> = None;
    // What it was told and has not done yet: a word stays here until the page did it.
    let (mut words, mut heard) = (std::collections::VecDeque::<String>::new(), -1i64);
    loop {
        if ending.is_none() {
            tokio::time::sleep(POLL).await;
        }
        words.extend(told(id));
        let got = tab.ask(&format!("__amuxNote.take({ack},{heard})")).await;
        let v = match got {
            Ok(v) => { deaf = 0; v }
            Err(e) => {
                deaf += 1;
                if deaf >= DEAF_POLLS || ending.is_some() {
                    return ending.ok_or(format!("the meeting's tab stopped answering, and what was recorded is kept: {e}"));
                }
                continue;
            }
        };
        if let Some(b64) = v["sound"]["b64"].as_str() {
            let bytes = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| e.to_string())?;
            let sha = hex::encode(sha2::Sha256::digest(&bytes));
            let (from, to) = (v["sound"]["from"].as_i64().unwrap_or(0), v["sound"]["to"].as_i64().unwrap_or(0));
            let (dir, rec) = (dir.clone(), rec.to_string());
            tokio::task::spawn_blocking(move || sessions::store_chunk(&dir, &rec, TRACK, seq, &bytes, &sha, Some(started + from), Some(to - from)))
                .await.map_err(|e| e.to_string())?.map_err(|(_, e)| format!("the sound could not be saved: {e}"))?;
            seq += 1;
            ack = v["sound"]["last"].as_i64().unwrap_or(ack);
        }
        if v["turns"] != turns_sent {
            turns_sent = v["turns"].clone();
            let (sdir, turns) = (sessions::session_dir(&dir, rec), turns_sent.clone());
            let kept = tokio::task::spawn_blocking(move || {
                let m = sessions::read_manifest_pub(&sdir)?;
                stream::update_live(&sdir, &m, |l| l["tracks"][TRACK]["turns"] = turns)
            }).await;
            if !matches!(kept, Ok(Some(_))) {
                // Sent whole every time, so the next poll makes up for it.
                turns_sent = Value::Null;
                hiccup("saving who spoke", "the recording's live file was not written");
            }
        }
        let mut people: Vec<&str> = v["turns"].as_array().into_iter().flatten().filter_map(|t| t[2].as_str()).collect();
        people.sort_unstable();
        people.dedup();
        set(id, |s| { s["people"] = json!(people); s["paused"] = v["paused"].clone(); s["say"] = json!(if v["paused"] == true { "Paused" } else { "Recording" }); });
        if let Some(why) = ending {
            let left = tab.tell("__amuxNote.leave()").await;
            audit(state, id, "leave", json!({"why": why, "ok": left})).await;
            tokio::time::sleep(Duration::from_millis(800)).await;
            return Ok(why);
        }

        words.extend(v["cmds"].as_array().into_iter().flatten().filter_map(|c| c.as_str().map(str::to_string)));
        heard = v["heard"].as_i64().unwrap_or(heard);
        if words.iter().any(|w| w == "leave") {
            ending = Some("It was asked to leave");
            words.clear();
        }
        while let Some(w) = words.front() {
            if !tab.tell(&format!("__amuxNote.{w}()")).await {
                break; // the next poll tries it again, before anything said after it
            }
            audit(state, id, "command_obeyed", json!({"command": w})).await;
            words.pop_front();
        }
        if v["others"].as_i64().unwrap_or(0) > 0 {
            last_company = Some(Instant::now());
        }
        if ending.is_none() {
            ending = match last_company {
                _ if v["at"] == "ended" || v["at"] == "refused" => Some("The meeting ended"),
                Some(t) if t.elapsed() > ALONE => Some("Everyone else left"),
                None if t0.elapsed() > NOBODY => Some("Nobody else came"),
                _ if t0.elapsed() > MAX_CALL => Some("It leaves after 5 hours"),
                _ => None,
            };
        }
        if ending.is_some() {
            // The last second of sound is still in the recorder.
            tab.tell("__amuxNote.stop()").await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::recording_live::by_turn;
    use super::*;

    #[test]
    fn a_meet_link_is_read_in_the_shapes_people_paste() {
        for u in ["https://meet.google.com/abc-defg-hij", " http://meet.google.com/abc-defg-hij?authuser=1 ", "meet.google.com/ABC-defg-hij/", "abc-defg-hij"] {
            assert_eq!(meet_code(u).as_deref(), Some("abc-defg-hij"), "{u}");
        }
        for u in ["", "https://zoom.us/j/123", "https://evil.test/abc-defg-hij", "https://meet.google.com/new", "https://meet.google.com/abc-defg-hi1"] {
            assert_eq!(meet_code(u), None, "{u}");
        }
    }

    #[test]
    fn sound_is_cut_where_the_speaker_changes() {
        let turns = json!([[0, 5000, "Ann"], [6000, 6200, "Bob"], [7000, 12000, "Bob"], [12100, 15000, "Bob"], [14800, 20000, "Ann"]]);
        let s = |a: i64, b: i64, n: &str| (a, b, n.to_string());
        assert_eq!(by_turn(&[(0, 20_000)], &turns), [s(0, 6000, "Ann"), s(6000, 14_800, "Bob"), s(14_800, 20_000, "Ann")],
            "the cut is in the middle of the silence, and a 200 ms mark is no turn");
        assert_eq!(by_turn(&[(8000, 12_000), (18_000, 30_000)], &turns), [s(8000, 12_000, "Bob"), s(18_000, 30_000, "Ann")]);
        assert_eq!(by_turn(&[(0, 9000)], &Value::Null), [s(0, 9000, "")], "a recording with no turns is left as it was");
    }

    #[tokio::test]
    async fn asked_to_leave_is_not_undone_by_a_later_press() {
        use super::super::human_proof::{test_override, Mode};
        let _owner = test_override::set(Mode::Off, false);
        let id = "test-leave-stays";
        all().insert(id.into(), json!({"state": "recording", "told": null}));
        let press = |a: &'static str| act(HeaderMap::new(), AxPath((id.to_string(), a.to_string())));
        for a in ["pause", "leave", "resume"] {
            assert_eq!(press(a).await.status(), StatusCode::OK, "{a}");
        }
        assert_eq!((told(id).as_deref(), told(id)), (Some("leave"), None), "and it is handed over once");
        all().remove(id);
    }

    #[tokio::test]
    async fn each_page_action_is_written_to_the_audit_record_with_who_sent_it() {
        let dir = tempfile::tempdir().unwrap();
        let state = super::super::conversations::tests::test_state(dir.path());
        let id = "test-audit";
        all().insert(id.into(), json!({"state": "recording", "created_by": {"by": "owner-test", "human": "owner-test"}}));
        audit(&state, id, "chat_notice", json!({"text": NOTICE, "ok": true})).await;
        let row: (String, String, String) = state.store.read().unwrap().query_row(
            "SELECT session, type, data FROM session_events WHERE type = 'browser.notetaker'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        let data: Value = serde_json::from_str(&row.2).unwrap();
        assert_eq!(row.0, "owner-test", "attributed to who sent the notetaker");
        assert_eq!((data["action"].as_str(), data["notetaker"].as_str(), data["text"].as_str()), (Some("chat_notice"), Some(id), Some(NOTICE)));
        all().remove(id);
    }

    #[tokio::test]
    async fn a_worker_cannot_send_one() {
        let mut h = HeaderMap::new();
        h.insert("x-amux-session", "some-worker".parse().unwrap());
        assert_eq!(not_the_owner(&h).map(|r| r.status()), Some(StatusCode::FORBIDDEN));
    }
}
