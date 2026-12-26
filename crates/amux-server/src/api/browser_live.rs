//! The live page in the Browser tab: `GET /api/browser/live?session=` is a
//! websocket that streams the worker's own tab to the owner and carries the
//! owner's mouse and keys back.
//!
//! Chrome sends a picture only when the page changes (`Page.startScreencast`)
//! and waits for each to be acknowledged. Up to `WINDOW` pictures may be on
//! their way to the viewer at once: waiting for each one to come back made the
//! picture rate one per round trip, which over a phone's link is a slide show.
//! Past that, the acknowledgement waits for the viewer to draw, so a slow link
//! gets fewer pictures instead of late ones. Pictures are asked for at the size
//! the viewer shows them. When this cannot open, the tab goes on fetching
//! screenshots as it did before.
//!
//! OWNER ONLY. Input here skips the per-action checks a worker's verbs pass,
//! so nobody but the owner may open it.
use super::AppState;
use crate::integrations::{browser as chrome, browser_input, browser_keeper};
use axum::{
    extract::{ws::{Message, WebSocket, WebSocketUpgrade}, OriginalUri, Query, State},
    http::HeaderMap,
    response::Response,
};
use base64::Engine;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message as Cdp;

/// How often the control line is refreshed and the tab checked for a change.
const TICK: Duration = Duration::from_secs(2);
/// Pictures on their way to the viewer before Chrome is asked to hold back.
const WINDOW: usize = 3;
/// How often the pointer's shape is read while the mouse moves.
const POINTER: Duration = Duration::from_millis(80);

/// Chrome's screencast for a viewer `w` by `h` device pixels.
fn cast(w: i64, h: i64) -> Value {
    json!({ "format": "jpeg", "quality": 75, "maxWidth": w.clamp(320, 2560), "maxHeight": h.clamp(320, 2560), "everyNthFrame": 1 })
}

/// The owner's own tabs, which nobody else drives.
fn owner_tab(session: &str) -> bool {
    session == "amux" || session.starts_with("owner-tab-")
}

/// A phone viewer asks for the page laid out at its own size (`fit`: CSS width,
/// height and pixel ratio of the panel), so the picture fills the panel instead
/// of a desktop-shaped strip scaled down to the phone's width. Only for the
/// owner's own tabs: a worker's tab keeps the shape the worker sees, or its
/// clicks would land on a layout it never read. The override is this
/// connection's and is cleared when it ends.
fn fit_metrics(session: &str, v: &Value) -> Option<Value> {
    let f = &v["fit"];
    let (w, h) = (f["w"].as_i64()?, f["h"].as_i64()?);
    if !owner_tab(session) || !(200..=2560).contains(&w) || !(200..=4000).contains(&h) {
        return None;
    }
    let dpr = f["dpr"].as_f64().filter(|d| d.is_finite()).unwrap_or(1.0).clamp(1.0, 3.0);
    Some(json!({ "width": w, "height": h, "deviceScaleFactor": dpr, "mobile": w <= 500 }))
}

/// What the pointer looks like at a point (a hand over a link, a bar over text).
fn pointer_js(x: f64, y: f64) -> String {
    format!("(()=>{{let e=document.elementFromPoint({x},{y});while(e&&e.shadowRoot){{const n=e.shadowRoot.elementFromPoint({x},{y});if(!n||n===e)break;e=n}}if(!e)return 'default';\
        const c=getComputedStyle(e).cursor.split(',').pop().trim();if(c!=='auto')return c;\
        return e.closest('a[href]')?'pointer':e.matches('input:not([type=button]):not([type=submit]):not([type=checkbox]):not([type=radio]),textarea,[contenteditable]')?'text':'default'}})()")
}

pub async fn live(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    if super::rt::cross_origin(&headers, &uri) {
        return super::rt::refuse_cross_origin(&headers, "/api/browser/live");
    }
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "browser_live_refused", "watch and use a worker's browser live") {
        return *r;
    }
    let session = q.get("session").map(|s| s.trim()).filter(|s| !s.is_empty()).unwrap_or("amux").to_string();
    ws.max_message_size(256 << 10).on_upgrade(move |socket| async move {
        let started = Instant::now();
        let mut hand = Hand::default();
        let (frames, why) = run(socket, &session, &mut hand).await;
        tracing::info!(session = %session, frames, inputs = hand.inputs, seconds = started.elapsed().as_secs(), why = %why,
            measured = true, n_considered = frames, verdict = "browser_live_ended", "[browser] the owner's live view closed");
        if hand.inputs > 0 {
            super::browser::record_browser_event(&state, Some("owner"), &session, "live_input",
                json!({ "inputs": hand.inputs, "seconds": started.elapsed().as_secs() })).await;
        }
    })
}

/// The owner's mouse as Chrome must be told about it.
#[derive(Default)]
struct Hand {
    /// Buttons held, as Chrome's bit mask.
    held: i64,
    at: (f64, f64),
    /// What is being dragged, once the page has started a drag of its own.
    cargo: Option<Value>,
    entered: bool,
    inputs: u64,
}

type Call = (&'static str, Value);

fn button(n: i64) -> (&'static str, i64) {
    match n {
        1 => ("middle", 4),
        2 => ("right", 2),
        _ => ("left", 1),
    }
}

impl Hand {
    fn drag_event(&self, kind: &str) -> Call {
        ("Input.dispatchDragEvent", json!({ "type": kind, "x": self.at.0, "y": self.at.1, "data": self.cargo }))
    }

    /// One message from the viewer as the calls it makes. `Err` is a sentence
    /// for the viewer.
    fn take(&mut self, m: &Value) -> Result<Vec<Call>, String> {
        let n = |k: &str| m[k].as_f64().filter(|v| v.is_finite()).unwrap_or(0.0);
        let mods = m["m"].as_i64().unwrap_or(0) & 15;
        let kind = m["t"].as_str().unwrap_or("");
        if matches!(kind, "down" | "move" | "up" | "wheel") {
            self.at = (n("x"), n("y"));
        }
        let (x, y) = self.at;
        if matches!(kind, "down" | "wheel" | "key" | "text") {
            self.inputs += 1;
        }
        Ok(match kind {
            "down" => {
                let (name, bit) = button(m["b"].as_i64().unwrap_or(0));
                self.held |= bit;
                let mut out = vec![];
                if bit == 1 {
                    // Else Chrome gives a draggable element to the system's drag.
                    out.push(("Input.setInterceptDrags", json!({ "enabled": true })));
                }
                out.push(("Input.dispatchMouseEvent", json!({ "type": "mousePressed", "x": x, "y": y, "button": name,
                    "buttons": self.held, "clickCount": m["n"].as_i64().unwrap_or(1).clamp(1, 3), "modifiers": mods })));
                out
            }
            "move" if self.cargo.is_some() => {
                let kind = if std::mem::replace(&mut self.entered, true) { "dragOver" } else { "dragEnter" };
                vec![self.drag_event(kind)]
            }
            "move" => vec![("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y, "modifiers": mods,
                "button": if self.held & 1 != 0 { "left" } else { "none" }, "buttons": self.held }))],
            "up" => {
                let b = m["b"].as_i64().unwrap_or(0);
                self.release(b, m["n"].as_i64().unwrap_or(1).clamp(1, 3), mods)
            }
            "wheel" => vec![("Input.dispatchMouseEvent", json!({ "type": "mouseWheel", "x": x, "y": y,
                "deltaX": n("dx"), "deltaY": n("dy"), "modifiers": mods }))],
            "key" => browser_input::key_events(&browser_input::parse_key(m["key"].as_str().unwrap_or(""))?)
                .into_iter().map(|p| ("Input.dispatchKeyEvent", p)).collect(),
            "text" => vec![("Input.insertText", json!({ "text": m["text"].as_str().unwrap_or("") }))],
            _ => vec![],
        })
    }

    fn release(&mut self, b: i64, count: i64, mods: i64) -> Vec<Call> {
        let (name, bit) = button(b);
        if self.held & bit == 0 {
            return vec![];
        }
        self.held &= !bit;
        let mut out = vec![];
        if bit == 1 && self.cargo.is_some() {
            if !self.entered {
                out.push(self.drag_event("dragEnter"));
            }
            out.push(self.drag_event("dragOver"));
            out.push(self.drag_event("drop"));
            self.cargo = None;
            self.entered = false;
        }
        out.push(("Input.dispatchMouseEvent", json!({ "type": "mouseReleased", "x": self.at.0, "y": self.at.1, "button": name,
            "buttons": self.held, "clickCount": count, "modifiers": mods })));
        if bit == 1 {
            out.push(("Input.setInterceptDrags", json!({ "enabled": false })));
        }
        out
    }

    /// The viewer went away: nothing stays held down in the page.
    fn let_go(&mut self) -> Vec<Call> {
        self.cargo = None;
        (0..3).flat_map(|b| self.release(b, 1, 0)).collect()
    }
}

/// A last message on a connection that is ending. The other end is often gone
/// first, which changes nothing here, so it is recorded and not acted on.
fn unsaid<T, E: std::fmt::Display>(session: &str, what: &str, sent: Result<T, E>) {
    if let Err(e) = sent {
        tracing::info!(session, what, error = %e, measured = true, n_considered = 1, verdict = "browser_live_unsaid",
            "[browser] the live view ended before this could be sent");
    }
}

async fn run(socket: WebSocket, session: &str, hand: &mut Hand) -> (u64, String) {
    let started = Instant::now();
    let (mut to_viewer, mut from_viewer) = socket.split();
    let text = |v: Value| Message::Text(v.to_string().into());
    macro_rules! give_up {
        ($why:expr) => {{
            let why: String = $why;
            let told = to_viewer.send(text(json!({ "t": "error", "error": why }))).await;
            unsaid(session, "the reason it could not open", told);
            unsaid(session, "the close", to_viewer.close().await);
            return (0, why);
        }};
    }
    let page = match chrome::resolve_page(session, None).await {
        Ok(p) => p,
        Err(e) => give_up!(format!("{e:?}")),
    };
    browser_keeper::keep(&page.ws_url).await;
    let (mut to_chrome, mut from_chrome) = match tokio_tungstenite::connect_async(&page.ws_url).await {
        Ok((ws, _)) => ws.split(),
        Err(e) => give_up!(format!("the tab did not answer: {e}")),
    };
    let mut next_id = 0u64;
    macro_rules! chrome_call {
        ($method:expr, $params:expr) => {{
            next_id += 1;
            to_chrome.send(Cdp::Text(json!({ "id": next_id, "method": $method, "params": $params }).to_string())).await
        }};
    }
    // A page whose window is minimized or covered is not drawn, so the picture
    // stands still (measured 2026-12-24: no change shown in 3 s; held awake, 21 to
    // 120 ms). `browser::keep_awake` runs only for verbs and for two minutes, and
    // an owner can watch for longer. The emulation ends with this connection.
    if chrome_call!("Emulation.setFocusEmulationEnabled", json!({ "enabled": true })).is_err() || chrome_call!("Page.enable", json!({})).is_err() || chrome_call!("Page.startScreencast", cast(1600, 1600)).is_err() {
        give_up!("the tab closed".into());
    }
    let mut tick = tokio::time::interval(TICK);
    let (mut frames, mut size, mut unacked) = (0u64, (0i64, 0i64), VecDeque::<Value>::new());
    // The page is laid out at the viewer's size (see `fit_metrics`).
    let mut fitted = false;
    // Pictures the viewer has not drawn yet, and the read of the pointer's shape.
    let (mut in_flight, mut shape_id, mut shape_at, mut shape) = (0usize, 0u64, None::<Instant>, String::new());
    let why: String = loop {
        tokio::select! {
            m = from_viewer.next() => {
                let t = match m {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break "viewer closed".into(),
                    Some(Ok(_)) => continue,
                };
                let Ok(v) = serde_json::from_str::<Value>(t.as_str()) else { continue };
                if v["t"] == "ack" {
                    in_flight = in_flight.saturating_sub(1);
                    if let Some(id) = unacked.pop_front() {
                        if chrome_call!("Page.screencastFrameAck", json!({ "sessionId": id })).is_err() { break "tab closed".into(); }
                    }
                    continue;
                }
                if v["t"] == "view" {
                    // Asking again replaces the running screencast.
                    let ask = cast(v["w"].as_i64().unwrap_or(1600), v["h"].as_i64().unwrap_or(1600));
                    unacked.clear();
                    if let Some(m) = fit_metrics(session, &v) {
                        tracing::info!(session, width = %m["width"], height = %m["height"], measured = true, n_considered = 1,
                            verdict = "browser_live_fit", "[browser] the owner's tab is laid out at the viewer's size");
                        if chrome_call!("Emulation.setDeviceMetricsOverride", m).is_err() { break "tab closed".into(); }
                        fitted = true;
                    } else if fitted {
                        if chrome_call!("Emulation.clearDeviceMetricsOverride", json!({})).is_err() { break "tab closed".into(); }
                        fitted = false;
                    }
                    if chrome_call!("Page.startScreencast", ask).is_err() { break "tab closed".into(); }
                    continue;
                }
                if v["t"] == "move" && hand.held == 0 && shape_at.is_none_or(|t| t.elapsed() >= POINTER) {
                    if let (Some(x), Some(y)) = (v["x"].as_f64(), v["y"].as_f64()) {
                        shape_at = Some(Instant::now());
                        if chrome_call!("Runtime.evaluate", json!({ "expression": pointer_js(x, y), "returnByValue": true })).is_err() { break "tab closed".into(); }
                        shape_id = next_id;
                    }
                }
                match hand.take(&v) {
                    Ok(calls) => {
                        let mut gone = false;
                        for (method, params) in calls { gone |= chrome_call!(method, params).is_err(); }
                        if gone { break "tab closed".into(); }
                    }
                    Err(note) => {
                        if to_viewer.send(text(json!({ "t": "note", "note": note }))).await.is_err() { break "viewer closed".into(); }
                    }
                }
            }
            m = from_chrome.next() => {
                let t = match m {
                    Some(Ok(Cdp::Text(t))) => t,
                    Some(Ok(Cdp::Close(_))) | Some(Err(_)) | None => break "tab closed".into(),
                    Some(Ok(_)) => continue,
                };
                let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
                if shape_id != 0 && v["id"] == shape_id {
                    let now = v["result"]["result"]["value"].as_str().unwrap_or("default");
                    if now != shape {
                        shape = now.to_string();
                        if to_viewer.send(text(json!({ "t": "pointer", "pointer": shape }))).await.is_err() { break "viewer closed".into(); }
                    }
                    continue;
                }
                let p = &v["params"];
                let say = match v["method"].as_str() {
                    Some("Page.screencastFrame") => {
                        let meta = &p["metadata"];
                        let now = (meta["deviceWidth"].as_f64().unwrap_or(0.0) as i64, meta["deviceHeight"].as_f64().unwrap_or(0.0) as i64);
                        if now != size {
                            size = now;
                            if to_viewer.send(text(json!({ "t": "size", "w": size.0, "h": size.1 }))).await.is_err() { break "viewer closed".into(); }
                        }
                        let Ok(jpeg) = base64::engine::general_purpose::STANDARD.decode(p["data"].as_str().unwrap_or("")) else { continue };
                        in_flight += 1;
                        if in_flight < WINDOW {
                            if chrome_call!("Page.screencastFrameAck", json!({ "sessionId": p["sessionId"] })).is_err() { break "tab closed".into(); }
                        } else {
                            unacked.push_back(p["sessionId"].clone());
                        }
                        if frames == 0 {
                            tracing::info!(session, first_frame_ms = started.elapsed().as_millis() as u64, width = size.0, height = size.1,
                                measured = true, n_considered = 1, verdict = "browser_live_started", "[browser] the owner is watching this tab live");
                        }
                        frames += 1;
                        if to_viewer.send(Message::Binary(jpeg.into())).await.is_err() { break "viewer closed".into(); }
                        continue;
                    }
                    Some("Input.dragIntercepted") => {
                        // Late notice, after the button came up: nothing to drop.
                        if hand.held & 1 != 0 { hand.cargo = Some(p["data"].clone()); }
                        continue;
                    }
                    Some("Page.javascriptDialogOpening") => json!({ "t": "dialog", "dialog": {
                        "type": p["type"], "message": p["message"], "default_text": p["defaultPrompt"] } }),
                    Some("Page.javascriptDialogClosed") => json!({ "t": "dialog", "dialog": null }),
                    Some("Page.frameNavigated") if p["frame"]["parentId"].is_null() => json!({ "t": "url", "url": p["frame"]["url"] }),
                    _ => continue,
                };
                if to_viewer.send(text(say)).await.is_err() { break "viewer closed".into(); }
            }
            _ = tick.tick() => {
                super::browser_takeover::owner_is_here(session);
                chrome::touch_verb_for_session(session);
                browser_keeper::keep(&page.ws_url).await;
                // A worker that opened another tab, or a tab Chrome replaced.
                match chrome::resolve_page(session, None).await {
                    Ok(p) if p.target_id == page.target_id => {}
                    Ok(_) => {
                        unsaid(session, "that the worker moved", to_viewer.send(text(json!({ "t": "moved" }))).await);
                        break "the worker is on another tab".into();
                    }
                    Err(_) => break "browser closed".into(),
                }
                if to_viewer.send(text(json!({ "t": "control", "control": super::browser_takeover::view(session) }))).await.is_err() {
                    break "viewer closed".into();
                }
            }
        }
    };
    for (method, params) in hand.let_go() {
        unsaid(session, "the release of a held button", chrome_call!(method, params));
    }
    if fitted {
        unsaid(session, "the end of the viewer's layout size", chrome_call!("Emulation.clearDeviceMetricsOverride", json!({})));
    }
    unsaid(session, "the close to Chrome", to_chrome.close().await);
    unsaid(session, "the close", to_viewer.close().await);
    (frames, why)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_are_asked_for_at_the_viewers_size_within_bounds() {
        assert_eq!(cast(390, 700)["maxWidth"], 390);
        assert_eq!((cast(9999, 1)["maxWidth"].clone(), cast(9999, 1)["maxHeight"].clone()), (json!(2560), json!(320)));
    }

    #[test]
    fn only_the_owners_own_tab_is_laid_out_at_the_viewers_size() {
        let v = json!({ "t": "view", "w": 1170, "h": 2000, "fit": { "w": 390, "h": 667, "dpr": 3 } });
        let m = fit_metrics("amux", &v).expect("the owner's tab fits");
        assert_eq!((m["width"].clone(), m["height"].clone(), m["mobile"].clone()), (json!(390), json!(667), json!(true)));
        assert_eq!(m["deviceScaleFactor"], 3.0);
        assert!(fit_metrics("owner-tab-2", &v).is_some());
        assert!(fit_metrics("seller", &v).is_none(), "a worker's tab keeps the shape the worker sees");
        assert!(fit_metrics("amux", &json!({ "t": "view", "w": 800, "h": 600 })).is_none(), "no fit asked");
        assert!(fit_metrics("amux", &json!({ "fit": { "w": 50, "h": 667 } })).is_none(), "out of bounds");
        assert_eq!(fit_metrics("amux", &json!({ "fit": { "w": 1200, "h": 800 } })).unwrap()["mobile"], false);
    }

    fn kinds(calls: &[Call]) -> Vec<String> {
        calls.iter().map(|(m, p)| p["type"].as_str().map(str::to_string).unwrap_or_else(|| format!("{m}:{}", p["enabled"]))).collect()
    }

    #[test]
    fn a_press_a_move_and_a_release_reach_chrome_with_the_button_held() {
        let mut h = Hand::default();
        assert_eq!(kinds(&h.take(&json!({"t":"down","x":5,"y":6,"b":0,"n":2,"m":8})).unwrap()), ["Input.setInterceptDrags:true", "mousePressed"]);
        let mv = h.take(&json!({"t":"move","x":9,"y":6})).unwrap();
        assert_eq!((mv[0].1["buttons"].clone(), mv[0].1["button"].clone()), (json!(1), json!("left")));
        let up = h.take(&json!({"t":"up","x":9,"y":6,"b":0,"n":2})).unwrap();
        assert_eq!(kinds(&up), ["mouseReleased", "Input.setInterceptDrags:false"]);
        assert_eq!(up[0].1["clickCount"], 2);
        assert!(h.take(&json!({"t":"up","x":9,"y":6,"b":0})).unwrap().is_empty(), "a release with nothing held is dropped");
    }

    #[test]
    fn a_page_drag_ends_in_a_drop() {
        let mut h = Hand::default();
        h.take(&json!({"t":"down","x":1,"y":1,"b":0})).unwrap();
        h.cargo = Some(json!({"items": []}));
        assert_eq!(kinds(&h.take(&json!({"t":"move","x":2,"y":2})).unwrap()), ["dragEnter"]);
        assert_eq!(kinds(&h.take(&json!({"t":"move","x":3,"y":3})).unwrap()), ["dragOver"]);
        assert_eq!(kinds(&h.take(&json!({"t":"up","x":3,"y":3,"b":0})).unwrap()), ["dragOver", "drop", "mouseReleased", "Input.setInterceptDrags:false"]);
        assert!(h.cargo.is_none());
    }

    #[test]
    fn closing_the_view_lets_go_without_dropping() {
        let mut h = Hand::default();
        h.take(&json!({"t":"down","x":1,"y":1,"b":0})).unwrap();
        h.cargo = Some(json!({}));
        assert_eq!(kinds(&h.let_go()), ["mouseReleased", "Input.setInterceptDrags:false"]);
        assert!(h.let_go().is_empty());
    }

    #[test]
    fn keys_go_through_the_shared_reader() {
        let mut h = Hand::default();
        assert_eq!(kinds(&h.take(&json!({"t":"key","key":"a"})).unwrap()), ["rawKeyDown", "char", "keyUp"]);
        assert!(h.take(&json!({"t":"key","key":"mod+v"})).unwrap_err().contains("clipboard"));
        assert_eq!(h.take(&json!({"t":"text","text":"hi"})).unwrap()[0].0, "Input.insertText");
        assert_eq!(h.inputs, 3);
    }
}
