//! WhatsApp from the owner's own account with no screen: amux is a linked
//! device (like WhatsApp Web) speaking the multi-device protocol through
//! `whatsapp-rust`, so a send works while the Mac is locked or nobody is at it.
//!
//! Why (owner, 2026-12-05: "Im having trouble sending WhatsApp messages when
//! my Mac is locked"): the app path (`whatsapp_app`) types into the WhatsApp
//! app, which macOS refuses on a locked screen. send.log held rc=6 "this Mac
//! is locked, nothing was sent" for every scheduled send while away.
//!
//! - Link once: `POST /api/whatsapp/link {phone}` returns an 8-character code
//!   for WhatsApp > Linked devices > Link with phone number; the QR is at
//!   `GET /api/whatsapp/link/qr.svg`. The link lives in
//!   `~/.amux/whatsapp-native/whatsapp.db` (AMUX_WHATSAPP_NATIVE_DIR).
//! - Send: [`send_to`]. `whatsapp_app::send_to` tries this first and uses the
//!   app only when this is unavailable (not linked, off, not connected).
//! - Off with AMUX_WHATSAPP_NATIVE=0.
//!
//! Verdicts: whatsapp_native_connected, whatsapp_native_logged_out,
//! whatsapp_native_sent, whatsapp_native_send_failed, whatsapp_native_unavailable,
//! whatsapp_native_pair_code, whatsapp_native_qr.

use super::setting;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use whatsapp_rust::prelude::*;

fn dir() -> PathBuf {
    setting("AMUX_WHATSAPP_NATIVE_DIR").map(PathBuf::from).unwrap_or_else(|| crate::config::amux_home().join("whatsapp-native"))
}

fn db_path() -> PathBuf {
    dir().join("whatsapp.db")
}

pub fn off() -> bool {
    setting("AMUX_WHATSAPP_NATIVE").as_deref() == Some("0")
}

/// A link was made on this Mac at some point (the store exists). Whether it
/// still holds is [`status`]'s `logged_in`, known only once connected.
pub fn linked_on_disk() -> bool {
    std::fs::metadata(db_path()).map(|m| m.len() > 0).unwrap_or(false)
}

#[derive(Default)]
struct Pairing {
    qr: Option<String>,
    code: Option<String>,
    error: Option<String>,
    logged_out: Option<String>,
}

fn pairing() -> &'static Mutex<Pairing> {
    static P: std::sync::OnceLock<Mutex<Pairing>> = std::sync::OnceLock::new();
    P.get_or_init(|| Mutex::new(Pairing::default()))
}

struct Live {
    client: Arc<Client>,
    handle: BotHandle,
}

fn live() -> &'static tokio::sync::Mutex<Option<Live>> {
    static L: std::sync::OnceLock<tokio::sync::Mutex<Option<Live>>> = std::sync::OnceLock::new();
    L.get_or_init(|| tokio::sync::Mutex::new(None))
}

/// The running client, started if needed. `pair_phone` asks for a pairing
/// code for that number (a fresh link); a running client is restarted for it.
async fn ensure(pair_phone: Option<String>) -> Result<Arc<Client>, String> {
    let mut g = live().lock().await;
    if let Some(l) = g.as_ref() {
        if pair_phone.is_none() {
            return Ok(l.client.clone());
        }
        l.handle.abort();
        *g = None;
    }
    std::fs::create_dir_all(dir()).map_err(|e| format!("cannot create {}: {e}", dir().display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(dir(), std::fs::Permissions::from_mode(0o700)) {
            tracing::warn!(error = %e, measured = true, n_considered = 1, verdict = "whatsapp_native_store_open_perms",
                "whatsapp: the link store's folder could not be made owner-only");
        }
    }
    let store = SqliteStore::open(&db_path().to_string_lossy()).await.map_err(|e| format!("cannot open the WhatsApp store: {e}"))?;
    let mut b = Bot::builder()
        .with_backend(store)
        .on_qr_code(|code, _t| async move {
            if let Ok(mut p) = pairing().lock() {
                p.qr = Some(code);
            }
            tracing::info!(measured = true, n_considered = 1, verdict = "whatsapp_native_qr", "whatsapp: a pairing QR code is ready");
        })
        .on_pair_code(|code, t| async move {
            if let Ok(mut p) = pairing().lock() {
                p.code = Some(code);
                p.error = None;
            }
            tracing::info!(valid_s = t.as_secs(), measured = true, n_considered = 1, verdict = "whatsapp_native_pair_code",
                "whatsapp: a pairing code is ready");
        })
        .on_connected(|_c| async move {
            if let Ok(mut p) = pairing().lock() {
                *p = Pairing::default();
            }
            tracing::info!(measured = true, n_considered = 1, verdict = "whatsapp_native_connected", "whatsapp: the linked device is connected");
        })
        .on_logged_out(|info| async move {
            let why = format!("{info:?}");
            if let Ok(mut p) = pairing().lock() {
                p.logged_out = Some(why.clone());
            }
            tracing::warn!(reason = %why, measured = true, n_considered = 1, verdict = "whatsapp_native_logged_out",
                "whatsapp: the phone unlinked amux; sends fall back to the WhatsApp app until it is linked again");
        });
    if let Some(phone) = pair_phone {
        b = b.with_pair_code(whatsapp_rust::pair_code::PairCodeOptions { phone_number: phone, ..Default::default() }).on_pair_code_error(|e, _c| async move {
            if let Ok(mut p) = pairing().lock() {
                p.error = Some(format!("{e:?}"));
            }
        });
    }
    let bot = b.build().await.map_err(|e| format!("cannot start the WhatsApp client: {e}"))?;
    let client = bot.client();
    let handle = bot.spawn();
    *g = Some(Live { client: client.clone(), handle });
    Ok(client)
}

/// Connect at startup when a link exists, so the device stays online (a
/// linked device offline for weeks is dropped by WhatsApp) and the first send
/// does not pay the handshake.
pub fn spawn() {
    if off() || !linked_on_disk() {
        return;
    }
    tokio::spawn(async {
        if let Err(e) = ensure(None).await {
            tracing::warn!(error = %e, measured = true, n_considered = 1, verdict = "whatsapp_native_unavailable",
                "whatsapp: the linked device could not start; sends use the WhatsApp app");
        }
    });
}

pub async fn status() -> Value {
    let running = live().lock().await.as_ref().map(|l| l.client.clone());
    let p = pairing().lock().map(|p| (p.qr.is_some(), p.code.clone(), p.error.clone(), p.logged_out.clone())).unwrap_or_default();
    json!({
        "measured": true, "n_considered": 1,
        "off": off(), "linked_on_disk": linked_on_disk(), "running": running.is_some(),
        "logged_in": running.as_ref().is_some_and(|c| c.is_logged_in()),
        "qr_ready": p.0, "pair_code": p.1, "pair_error": p.2, "logged_out": p.3,
        "store": db_path().display().to_string(),
    })
}

/// Start (or restart) linking. With a phone number, WhatsApp issues a code to
/// type on the phone; the QR is always offered too.
pub async fn start_link(phone: Option<String>) -> Result<Value, String> {
    if let Ok(mut p) = pairing().lock() {
        *p = Pairing::default();
    }
    let phone = phone.map(|p| p.chars().filter(char::is_ascii_digit).collect::<String>()).filter(|p| !p.is_empty());
    ensure(phone.clone()).await?;
    // The code and QR arrive on the event stream; wait briefly for one.
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end {
        let ready = pairing().lock().map(|p| p.code.is_some() || p.error.is_some() || (phone.is_none() && p.qr.is_some())).unwrap_or(false);
        if ready {
            break;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Ok(status().await)
}

pub fn qr_svg() -> Option<String> {
    let code = pairing().lock().ok()?.qr.clone()?;
    let q = qrcode::QrCode::new(code.as_bytes()).ok()?;
    Some(q.render::<qrcode::render::svg::Color>().min_dimensions(320, 320).build())
}

/// Send one text to a phone number. Ok is the server-acknowledged message id.
/// An Err starting with `unavailable:` means nothing was sent and another path
/// may be tried; `final:` means do not retry (not on WhatsApp, or the send may
/// have gone out without an acknowledgement).
pub async fn send_to(phone: &str, text: &str) -> Result<String, String> {
    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
    let tail = digits.chars().rev().take(4).collect::<String>().chars().rev().collect::<String>();
    let unavailable = |why: String| {
        tracing::info!(to = %format!("...{tail}"), why = %why, measured = true, n_considered = 1, verdict = "whatsapp_native_unavailable",
            "whatsapp: the linked device cannot send now; the WhatsApp app is the fallback");
        Err(format!("unavailable: {why}"))
    };
    if off() {
        return unavailable("AMUX_WHATSAPP_NATIVE=0".into());
    }
    if !linked_on_disk() {
        return unavailable("amux is not linked to WhatsApp (POST /api/whatsapp/link)".into());
    }
    if digits.is_empty() {
        return Err("final: no phone number".into());
    }
    let client = match ensure(None).await {
        Ok(c) => c,
        Err(e) => return unavailable(e),
    };
    let end = Instant::now() + Duration::from_secs(20);
    while !client.is_logged_in() && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if !client.is_logged_in() {
        return unavailable("the linked device is not connected (or was unlinked from the phone)".into());
    }
    let jid = Jid::pn(digits.clone());
    match client.contacts().is_on_whatsapp(std::slice::from_ref(&jid)).await {
        Ok(r) if !r.iter().any(|x| x.is_registered) => {
            tracing::warn!(to = %format!("...{tail}"), measured = true, n_considered = 1, verdict = "whatsapp_native_send_failed",
                "whatsapp: the number is not on WhatsApp; nothing was sent");
            return Err("final: this number is not on WhatsApp; nothing was sent".into());
        }
        Ok(_) => {}
        Err(e) => return unavailable(format!("lookup failed: {e:?}")),
    }
    let mut msg = wa::Message::default();
    msg.conversation = Some(text.to_string());
    match client.send(SendRequest::new(&jid, msg)).await {
        Ok(r) => {
            let id = format!("{:?}", r.message_id);
            let id = id.trim_start_matches("MessageId(\"").trim_end_matches("\")").to_string();
            tracing::info!(to = %format!("...{tail}"), id = %id, chars = text.chars().count(), measured = true, n_considered = 1,
                verdict = "whatsapp_native_sent", "whatsapp: sent from the owner's account by the linked device");
            Ok(format!("wa:{id}"))
        }
        Err(e) => {
            tracing::warn!(to = %format!("...{tail}"), error = ?e, measured = true, n_considered = 1, verdict = "whatsapp_native_send_failed",
                "whatsapp: the send was not acknowledged; it may or may not have gone out, so it is not retried");
            Err(format!("final: not acknowledged by WhatsApp ({e:?}); check the chat before sending again"))
        }
    }
}
