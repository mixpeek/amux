//! One standing DevTools connection per driven tab, for what a connection per
//! call cannot see: a JavaScript pop-up (alert, confirm, prompt, or "leave
//! this page?").
//!
//! A pop-up stops the page. The click that opened it never returns, and every
//! later read hangs until its deadline, so a worker saw a run of 504s with no
//! word of the cause. Chrome tells only connections that had the Page domain
//! on BEFORE the pop-up opened, and lets only such a connection close it
//! (measured 2026-12-23, research/athena-browser-use-2026-12-23.md). So the
//! connection is opened with the tab's first verb and kept while the tab is in
//! use: until [`KEEP`] after the last verb, longer while a pop-up waits.
//!
//! It must let go. The browser reaper counts an attached connection as a driver
//! (`page_activity`), so one held until the tab closed kept every browser a
//! worker had ever touched open for good.
//!
//! `CdpClient::call_in` asks here before and during every call, which covers
//! every verb at once.

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;

/// A pop-up the page is showing. Its words are the page's, so they are data.
#[derive(Debug, Clone, PartialEq)]
pub struct Dialog {
    /// alert, confirm, prompt or beforeunload.
    pub kind: String,
    pub message: String,
    pub default_text: String,
}

impl Dialog {
    pub fn json(&self) -> Value {
        json!({ "type": self.kind, "message": self.message, "default_text": self.default_text })
    }
}

/// The page is showing a pop-up, so a call cannot finish. A type, as
/// [`super::browser::CdpTimeout`] is, so the status never depends on wording.
#[derive(Debug)]
pub struct DialogOpen {
    pub dialog: Dialog,
    /// It opened while this call ran, so the step that caused it did happen.
    pub during: bool,
}

impl std::fmt::Display for DialogOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} a pop-up ({}: {:?}). Nothing else works on this page until it is answered: \
             {{\"action\":\"dialog\",\"accept\":true}} or false, with \"text\" for a prompt",
            if self.during { "the step ran and the page opened" } else { "the page is showing" },
            self.dialog.kind,
            self.dialog.message
        )
    }
}

impl std::error::Error for DialogOpen {}

/// A command for the standing connection: method, params, and who asked.
type Reply = oneshot::Sender<Result<(), String>>;
type Answer = (&'static str, Value, Reply);
const ANSWER_DIALOG: &str = "Page.handleJavaScriptDialog";
const SET_SIZE: &str = "Emulation.setDeviceMetricsOverride";

/// The size a worker gave each page. Chrome drops a size when the connection that
/// set it closes, and a step's connection closes with the step: `viewport`
/// answered "measured 1280x800" and the next step saw 756 again (2026-12-25).
static SIZES: LazyLock<Mutex<HashMap<String, (u32, u32)>>> = LazyLock::new(Default::default);

fn size_params((w, h): (u32, u32)) -> Value {
    // Phone rules under 500 px wide: phone-width testing is what AF-18 is for.
    json!({ "width": w, "height": h, "deviceScaleFactor": 0, "mobile": w <= 500 })
}

/// Give this page a size it keeps until the tab goes, whichever step reads it.
pub async fn set_size(ws_url: &str, w: u32, h: u32) -> Result<(), String> {
    held(&SIZES).insert(ws_url.to_string(), (w, h));
    keep(ws_url).await;
    let t = tab(ws_url).ok_or("the page did not answer, so its size was not set")?;
    ask(&t, SET_SIZE, size_params((w, h))).await?.map_err(|e| format!("Chrome refused the size: {e}"))
}

/// Outer error: no answer came. Inner: Chrome's own refusal.
async fn ask(t: &Tab, method: &'static str, params: Value) -> Result<Result<(), String>, String> {
    let (tx, rx) = oneshot::channel();
    t.answers.send((method, params, tx)).await.map_err(|_| "the tab closed".to_string())?;
    match tokio::time::timeout(Duration::from_secs(5), rx).await {
        Ok(Ok(how)) => Ok(how),
        Ok(Err(_)) => Err("the tab closed".into()),
        Err(_) => Err(format!("Chrome did not answer {method} in 5 s")),
    }
}

/// How long a tab is kept after its last verb, as `browser::keep_awake` holds a page.
const KEEP: Duration = Duration::from_secs(120);
/// How much longer while a pop-up is open: only this connection can answer it.
const KEEP_FOR_DIALOG: Duration = Duration::from_secs(900);

struct Tab {
    until: Mutex<Instant>,
    dialog: watch::Receiver<Option<Dialog>>,
    answers: mpsc::Sender<Answer>,
}

static TABS: LazyLock<Mutex<HashMap<String, Arc<Tab>>>> = LazyLock::new(Default::default);

/// Both locks guard plain values that are whole after every line, so a panic
/// elsewhere while one was held is no reason to lose the browser too.
fn held<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn tabs() -> std::sync::MutexGuard<'static, HashMap<String, Arc<Tab>>> {
    held(&TABS)
}

/// Tells the verb that asked how it went.
fn tell(url: &str, reply: oneshot::Sender<Result<(), String>>, how: Result<(), String>) {
    if let Err(how) = reply.send(how) {
        tracing::warn!(target: "amux::browser", verdict = "browser_keeper_answer_unheard", url, ?how, measured = true, n_considered = 1,
            "[browser] the verb that asked this had stopped waiting");
    }
}

fn tab(ws_url: &str) -> Option<Arc<Tab>> {
    tabs().get(ws_url).cloned()
}

/// The pop-up this tab is showing, if one is known.
pub fn dialog(ws_url: &str) -> Option<Dialog> {
    tab(ws_url)?.dialog.borrow().clone()
}

/// Resolves when this tab opens a pop-up; never for a tab nobody keeps.
pub async fn opened(ws_url: &str) -> Dialog {
    if let Some(t) = tab(ws_url) {
        let mut rx = t.dialog.clone();
        let found = rx.wait_for(Option::is_some).await.ok().and_then(|d| d.clone());
        if let Some(d) = found {
            return d;
        }
    }
    std::future::pending().await
}

fn clip(s: &str) -> String {
    s.chars().take(500).collect()
}

/// Keep a connection to this tab, once. Quick when it is already kept. A tab
/// that does not answer is left alone: the verb that follows reports it.
pub async fn keep(ws_url: &str) {
    keep_for(ws_url, KEEP).await;
}

/// Extends a kept tab's time. False when nobody keeps it.
fn extend(ws_url: &str, lease: Duration) -> bool {
    let tabs = tabs();
    let Some(t) = tabs.get(ws_url) else { return false };
    *held(&t.until) = Instant::now() + lease;
    true
}

/// Lets the tab go when its time is up. Decided under the lock [`extend`] takes,
/// so a verb never finds a connection that is about to close.
fn let_go_if_idle(ws_url: &str, dialog_open: bool) -> bool {
    let mut tabs = tabs();
    let Some(t) = tabs.get(ws_url) else { return true };
    let extra = if dialog_open { KEEP_FOR_DIALOG } else { Duration::ZERO };
    if Instant::now() < *held(&t.until) + extra {
        return false;
    }
    tabs.remove(ws_url);
    true
}

async fn keep_for(ws_url: &str, lease: Duration) {
    if extend(ws_url, lease) {
        return;
    }
    let size = held(&SIZES).get(ws_url).copied();
    let opening = async {
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_url).await.map_err(|e| e.to_string())?;
        ws.send(Message::Text(json!({ "id": 1, "method": "Page.enable" }).to_string())).await.map_err(|e| e.to_string())?;
        // The size again, and waited for: the verb that follows reads the page at it.
        let last = if let Some(size) = size {
            ws.send(Message::Text(json!({ "id": 2, "method": SET_SIZE, "params": size_params(size) }).to_string())).await.map_err(|e| e.to_string())?;
            2
        } else {
            1
        };
        while let Some(frame) = ws.next().await {
            if let Message::Text(t) = frame.map_err(|e| e.to_string())? {
                if serde_json::from_str::<Value>(&t).is_ok_and(|v| v["id"] == last) {
                    // The windows this page opens (browser_windows). Its answer
                    // is not waited for: a page works without it.
                    let ask = json!({ "id": 0, "method": "Target.setDiscoverTargets", "params": { "discover": true } });
                    ws.send(Message::Text(ask.to_string())).await.map_err(|e| e.to_string())?;
                    return Ok(ws);
                }
            }
        }
        Err("closed before it answered".to_string())
    };
    let ws = match tokio::time::timeout(Duration::from_secs(2), opening).await {
        Ok(Ok(ws)) => ws,
        other => {
            let why = match other {
                Ok(Err(e)) => e,
                _ => "no answer in 2 s; the page may already be stopped by a pop-up".into(),
            };
            tracing::warn!(target: "amux::browser", verdict = "browser_tab_not_kept", measured = true, n_considered = 1, %why,
                "[browser] pop-ups on this tab will not be seen");
            return;
        }
    };
    let (dialog_tx, dialog_rx) = watch::channel(None);
    let (answers_tx, answers_rx) = mpsc::channel(4);
    let mine = Arc::new(Tab { until: Mutex::new(Instant::now() + lease), dialog: dialog_rx, answers: answers_tx });
    {
        let mut tabs = tabs();
        // Two first verbs at once: one connection is enough, and dropping
        // ours closes it.
        if tabs.contains_key(ws_url) {
            return;
        }
        tabs.insert(ws_url.to_string(), mine.clone());
    }
    let url = ws_url.to_string();
    tokio::spawn(async move {
        let idle = run(&url, ws, dialog_tx, answers_rx, (lease / 4).min(Duration::from_secs(5))).await;
        // Only our own entry: a verb may have opened a new one since.
        let mut tabs = tabs();
        if tabs.get(&url).is_some_and(|t| Arc::ptr_eq(t, &mine)) {
            tabs.remove(&url);
            if !idle {
                held(&SIZES).remove(&url);
            }
        }
    });
}

/// True when it let an idle tab go; false when the tab itself went.
async fn run(
    url: &str,
    mut ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    dialog: watch::Sender<Option<Dialog>>,
    mut answers: mpsc::Receiver<Answer>,
    look: Duration,
) -> bool {
    let mut look = tokio::time::interval(look);
    let mut next_id = 10u64;
    let mut waiting: HashMap<u64, (&str, Reply)> = HashMap::new();
    loop {
        tokio::select! {
            _ = look.tick() => {
                let open = dialog.borrow().is_some();
                if let_go_if_idle(url, open) {
                    tracing::info!(target: "amux::browser", verdict = "browser_tab_let_go", dialog_open = open, measured = true, n_considered = 1,
                        "[browser] no verb for a while; the tab's standing connection closed, so an idle browser can");
                    if let Err(e) = ws.close(None).await {
                        tracing::info!(target: "amux::browser", verdict = "browser_tab_already_closed", error = %e, measured = true, n_considered = 1,
                            "[browser] the tab had closed first");
                    }
                    return true;
                }
            }
            asked = answers.recv() => {
                let Some((method, params, reply)) = asked else { return false };
                next_id += 1;
                let msg = json!({ "id": next_id, "method": method, "params": params });
                if let Err(e) = ws.send(Message::Text(msg.to_string())).await {
                    tell(url, reply, Err(e.to_string()));
                    return false;
                }
                waiting.insert(next_id, (method, reply));
            }
            frame = ws.next() => {
                let t = match frame {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return false,
                    Some(Ok(_)) => continue,
                };
                let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
                if let Some((method, reply)) = v["id"].as_u64().and_then(|id| waiting.remove(&id)) {
                    tell(url, reply, match v["error"]["message"].as_str() {
                        Some(e) => Err(e.to_string()),
                        None => {
                            // Not only on javascriptDialogClosed, which can come
                            // after the caller's next verb.
                            if method == ANSWER_DIALOG {
                                dialog.send_replace(None);
                            }
                            Ok(())
                        }
                    });
                    continue;
                }
                match v["method"].as_str() {
                    Some("Page.javascriptDialogOpening") => {
                        let p = &v["params"];
                        let d = Dialog {
                            kind: clip(p["type"].as_str().unwrap_or("alert")),
                            message: clip(p["message"].as_str().unwrap_or("")),
                            default_text: clip(p["defaultPrompt"].as_str().unwrap_or("")),
                        };
                        tracing::info!(target: "amux::browser", verdict = "browser_dialog_opened", kind = %d.kind,
                            chars = d.message.chars().count(), measured = true, n_considered = 1, "[browser] the page opened a pop-up");
                        dialog.send_replace(Some(d));
                    }
                    // Also when a person closes it in the browser window.
                    Some("Page.javascriptDialogClosed") => { dialog.send_replace(None); }
                    Some(m @ ("Target.targetCreated" | "Target.targetInfoChanged" | "Target.targetDestroyed"))
                        if super::browser_windows::with(|w| w.hear(m, &v["params"])) =>
                    {
                        tracing::info!(target: "amux::browser", verdict = "browser_window_opened", measured = true, n_considered = 1,
                            "[browser] a page opened a window");
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Answer the tab's pop-up. Returns the one that was answered.
pub async fn answer(ws_url: &str, accept: bool, text: Option<&str>) -> Result<Dialog, String> {
    let none = || "no pop-up is open on this page".to_string();
    let t = tab(ws_url).ok_or_else(none)?;
    let d = t.dialog.borrow().clone().ok_or_else(none)?;
    let mut params = json!({ "accept": accept });
    if let Some(text) = text {
        params["promptText"] = json!(text);
    }
    ask(&t, ANSWER_DIALOG, params).await??;
    tracing::info!(target: "amux::browser", verdict = "browser_dialog_answered", kind = %d.kind, accept,
        measured = true, n_considered = 1, "[browser] the pop-up was answered");
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::super::browser::CdpClient;
    use super::*;
    use tokio::sync::broadcast;

    /// A page like the one measured: a click opens a pop-up and is never
    /// answered, only a connection with Page on hears of it, and only such a
    /// connection may close it.
    async fn page_with_a_popup() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (events, _) = broadcast::channel::<String>(8);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (events, mut heard) = (events.clone(), events.subscribe());
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    let mut page_on = false;
                    loop {
                        tokio::select! {
                            Ok(e) = heard.recv(), if page_on => { let _ = ws.send(Message::Text(e)).await; }
                            m = ws.next() => {
                                let Some(Ok(Message::Text(t))) = m else { return };
                                let v: Value = serde_json::from_str(&t).unwrap();
                                let reply = match v["method"].as_str().unwrap() {
                                    "Page.enable" => { page_on = true; json!({ "id": v["id"], "result": {} }) }
                                    "Input.dispatchMouseEvent" => {
                                        let _ = events.send(json!({ "method": "Page.javascriptDialogOpening",
                                            "params": { "type": "confirm", "message": "Delete it?" } }).to_string());
                                        continue;
                                    }
                                    "Page.handleJavaScriptDialog" if !page_on =>
                                        json!({ "id": v["id"], "error": { "message": "No dialog is showing" } }),
                                    _ => json!({ "id": v["id"], "result": { "echo": v["params"] } }),
                                };
                                let _ = ws.send(Message::Text(reply.to_string())).await;
                            }
                        }
                    }
                });
            }
        });
        url
    }

    #[tokio::test]
    async fn a_popup_ends_the_click_blocks_the_page_and_can_be_answered() {
        let url = page_with_a_popup().await;
        let wait = Duration::from_secs(20);
        keep(&url).await;
        keep(&url).await;
        let mut c = CdpClient::connect(&url).await.unwrap();
        assert!(answer(&url, true, None).await.is_err(), "nothing to answer yet");
        assert!(c.call("Runtime.evaluate", json!({}), wait).await.is_ok(), "a page without a pop-up is untouched");

        let started = std::time::Instant::now();
        let e = c.call("Input.dispatchMouseEvent", json!({}), wait).await.unwrap_err();
        let d = e.downcast_ref::<DialogOpen>().expect("the click says a pop-up opened");
        assert!(d.during && d.dialog.kind == "confirm" && d.dialog.message == "Delete it?");
        assert!(started.elapsed() < Duration::from_secs(5), "at once, not at the deadline");

        let mut other = CdpClient::connect(&url).await.unwrap();
        let e = other.call("Runtime.evaluate", json!({}), wait).await.unwrap_err();
        assert!(!e.downcast_ref::<DialogOpen>().expect("a later verb is told too").during);

        assert_eq!(answer(&url, false, None).await.unwrap().message, "Delete it?");
        assert!(other.call("Runtime.evaluate", json!({}), wait).await.is_ok(), "the page works again");
    }

    /// Chrome forgets a size with the connection that set it, so the next
    /// connection must ask for it again before any verb reads the page.
    #[tokio::test]
    async fn a_page_keeps_its_size_across_connections() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (tx, mut sizes) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    while let Some(Ok(Message::Text(t))) = ws.next().await {
                        let v: Value = serde_json::from_str(&t).unwrap();
                        if v["method"] == SET_SIZE {
                            tx.send(v["params"].clone()).unwrap();
                        }
                        ws.send(Message::Text(json!({ "id": v["id"], "result": {} }).to_string())).await.unwrap();
                    }
                });
            }
        });
        let lease = Duration::from_millis(400);
        keep_for(&url, lease).await;
        assert!(sizes.try_recv().is_err(), "no size was asked for");
        set_size(&url, 375, 812).await.unwrap();
        while sizes.try_recv().is_ok() {}
        *held(&tab(&url).unwrap().until) = Instant::now();
        tokio::time::sleep(lease * 2).await;
        assert!(tab(&url).is_none(), "idle: let go");
        keep_for(&url, lease).await;
        let again = sizes.try_recv().expect("the next connection sets it before the verb runs");
        assert_eq!((again["width"].as_u64(), again["mobile"].as_bool()), (Some(375), Some(true)));
    }

    /// The reaper reads an attached connection as a driver, so a tab nobody
    /// drives must be let go, and one in use or showing a pop-up must not.
    #[tokio::test]
    async fn an_idle_tab_is_let_go_and_one_with_a_popup_is_not() {
        let (url, lease, wait) = (page_with_a_popup().await, Duration::from_millis(800), Duration::from_secs(20));
        for _ in 0..4 {
            keep_for(&url, lease).await;
            tokio::time::sleep(lease / 2).await;
            assert!(tab(&url).is_some(), "each verb extends it");
        }
        tokio::time::sleep(lease * 3).await;
        assert!(tab(&url).is_none(), "idle: let go");

        keep_for(&url, lease).await;
        let mut c = CdpClient::connect(&url).await.unwrap();
        assert!(c.call("Input.dispatchMouseEvent", json!({}), wait).await.is_err(), "the pop-up opened");
        tokio::time::sleep(lease * 3).await;
        assert_eq!(answer(&url, true, None).await.unwrap().message, "Delete it?", "still answerable past the lease");
        tokio::time::sleep(lease * 3).await;
        assert!(tab(&url).is_none(), "answered and idle: let go");
    }
}
