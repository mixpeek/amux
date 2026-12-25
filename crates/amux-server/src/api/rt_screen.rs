//! A worker's screen, pushed to everyone who has it open (docs/design/realtime-rooms.md).
//!
//! rmux says when a terminal changed (`wait-change`), so nothing here polls. One
//! task per watched worker reads the screen once per change and the room sends that
//! one text to every viewer: the cost of a screen does not grow with who looks at it,
//! and a quiet terminal costs nothing.
//!
//! A terminal that cannot be watched (still in the old tmux server, stopped) says
//! `live: false`, and its viewers go on asking for the screen as before.

use super::{rt::hub, session_verbs as sv};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// The least time between two screens of one worker: 20 a second.
const FRAME: Duration = Duration::from_millis(50);
/// How long one question to the terminal waits. A watcher nobody needs ends then.
const WAIT_MS: u64 = 10_000;
/// Between tries to reach a terminal that does not answer.
const RETRY: Duration = Duration::from_secs(1);

pub(super) fn start(room: String, worker: String, id: u64) {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(watch(room, worker, id));
    }
}

async fn watch(room: String, worker: String, id: u64) {
    let session = sv::tmux_name(&worker);
    let (mut line, mut seen, mut shown, mut told_off) = (None, 0, String::new(), false);
    let (began, mut screens) = (Instant::now(), 0u64);
    while hub().screen_wanted(&room, id) {
        let version = match changed(&mut line, &session, seen).await {
            Ok(v) => v,
            Err(error) => {
                if !told_off {
                    tracing::info!(worker, %error, verdict = "screen_not_watched", "this terminal cannot be watched now; its viewers ask for the screen themselves");
                    hub().show_screen(&room, id, format!("{{\"type\":\"screen\",\"room\":{},\"live\":false}}", serde_json::json!(room)));
                }
                (line, seen, told_off) = (None, 0, true);
                shown.clear();
                tokio::time::sleep(RETRY).await;
                continue;
            }
        };
        if version == seen {
            continue;
        }
        // Taken before the screen is read: what changes meanwhile is a newer version.
        seen = version;
        let next = tokio::time::Instant::now() + FRAME;
        let Some((body, etag)) = sv::live_frame(&worker).await else {
            // No answer in time. Ask for the same change again.
            seen = 0;
            tokio::time::sleep(RETRY).await;
            continue;
        };
        // It ended while its screen was being read: that is a blank page, and nobody
        // should see it as the worker's screen. The next question says it is gone.
        if UnixStream::connect(crate::rmux::socket(&session)).await.is_err() {
            (line, seen) = (None, 0);
            continue;
        }
        if etag != shown || told_off {
            told_off = false;
            screens += 1;
            hub().show_screen(&room, id, format!("{{\"type\":\"screen\",\"room\":{},\"live\":true,\"etag\":{},\"frame\":{body}}}",
                serde_json::json!(room), serde_json::json!(etag)));
            shown = etag;
        }
        tokio::time::sleep_until(next).await;
    }
    tracing::debug!(worker, screens, secs = began.elapsed().as_secs(), verdict = "screen_watch_ended", "nobody is watching this screen now");
}

/// The terminal's version once it is past `seen`, on a connection kept open.
async fn changed(line: &mut Option<UnixStream>, session: &str, seen: u64) -> std::io::Result<u64> {
    let mut s = match line.take() {
        Some(s) => s,
        None => UnixStream::connect(crate::rmux::socket(session)).await?,
    };
    let (ask, wait) = (seen.to_string(), WAIT_MS.to_string());
    let mut frame = Vec::new();
    ::rmux::wire::send(&mut frame, 0, &::rmux::wire::join(&["wait-change", &ask, &wait]))?;
    let answer = async {
        s.write_all(&frame).await?;
        let mut head = [0u8; 5];
        s.read_exact(&mut head).await?;
        let mut body = vec![0u8; u32::from_le_bytes([head[1], head[2], head[3], head[4]]).min(4096) as usize];
        s.read_exact(&mut body).await?;
        String::from_utf8_lossy(&body).trim().parse::<u64>().ok().filter(|_| head[0] == 0)
            // A terminal started by an older amux does not know the question.
            .ok_or_else(|| std::io::Error::other(String::from_utf8_lossy(&body).into_owned()))
    };
    let v = tokio::time::timeout(Duration::from_millis(WAIT_MS + 5_000), answer).await.map_err(|_| std::io::ErrorKind::TimedOut)??;
    *line = Some(s);
    Ok(v)
}
