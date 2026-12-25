//! iTerm2 panes the owner attached with "Connect iTerm2 pane".
//!
//! The pane belongs to the owner. amux reads its screen and types into it; it
//! never starts, stops or closes it. Everything goes through `osascript`, with
//! the pane id and the text passed as arguments, so neither is ever parsed as
//! AppleScript.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(crate) const ENV_KEY: &str = "CC_ITERM2_SESSION_ID";
/// Classified 409 by `session_verbs::send_failure_status`.
pub(crate) const PANE_GONE: &str = "the iTerm2 pane is closed; connect an open pane to a new worker";
/// Classified 503: iTerm2 did not answer, which says nothing about the pane.
pub(crate) const UNANSWERED: &str = "iTerm2 did not answer; the message was not confirmed as typed";
pub(crate) const NOT_OURS_TO_STOP: &str =
    "this is your own iTerm2 pane, so amux does not stop it; close it in iTerm2, or archive the worker to disconnect";

const TIMEOUT: Duration = Duration::from_secs(8);
const IDS_FRESH: Duration = Duration::from_secs(3);

/// One `id<TAB>folder` line per pane; the folder is empty when iTerm2 has none.
/// `character id 9`, because `tab` here names an iTerm2 window tab.
const LIST: &str = r#"tell application "iTerm2"
    set out to ""
    repeat with w in windows
        repeat with t in tabs of w
            repeat with s in sessions of t
                set dir to ""
                try
                    tell s to set dir to (variable named "path") as text
                end try
                set out to out & (id of s) & (character id 9) & dir & linefeed
            end repeat
        end repeat
    end repeat
    return out
end tell"#;

const CAPTURE: &str = r#"on run argv
    tell application "iTerm2"
        repeat with w in windows
            repeat with t in tabs of w
                repeat with s in sessions of t
                    if (id of s) = (item 1 of argv) then return "ok" & linefeed & (contents of s)
                end repeat
            end repeat
        end repeat
    end tell
    return "not found"
end run"#;

/// Text first, Enter as its own write. iTerm2 passes a newline in the text as
/// `\n` (a line break in an agent's composer) and an empty `write text` as `\r`.
/// Sent in one write, an agent's composer takes the Enter as pasted text.
const SEND: &str = r#"on run argv
    tell application "iTerm2"
        repeat with w in windows
            repeat with t in tabs of w
                repeat with s in sessions of t
                    if (id of s) = (item 1 of argv) then
                        if (item 2 of argv) is not "" then
                            tell s to write text (item 2 of argv) newline NO
                            delay 0.3
                        end if
                        if (item 3 of argv) is "enter" then tell s to write text ""
                        return "ok"
                    end if
                end repeat
            end repeat
        end repeat
    end tell
    return "not found"
end run"#;

/// Pane id -> the folder its shell is in.
type Panes = BTreeMap<String, String>;

static OPEN: Mutex<Option<(Instant, Panes)>> = Mutex::new(None);
static REFRESHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn osascript(script: &str, args: &[&str]) -> Option<String> {
    let mut cmd = tokio::process::Command::new("osascript");
    cmd.arg("-e").arg(script).arg("--").args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let why = match tokio::time::timeout(TIMEOUT, cmd.output()).await {
        Ok(Ok(o)) if o.status.success() => return Some(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(Ok(o)) => String::from_utf8_lossy(&o.stderr).trim().chars().take(200).collect(),
        Ok(Err(e)) => e.to_string(),
        Err(_) => format!("no answer within {}s", TIMEOUT.as_secs()),
    };
    if crate::log_dedupe::first_this_bucket("iterm2_unanswered", crate::log_dedupe::hour_bucket(chrono::Utc::now().timestamp() as f64)) {
        tracing::warn!(%why, measured = false, n_considered = 0, verdict = "iterm2_unanswered",
            "osascript could not reach iTerm2; attached panes cannot be read or typed into");
    }
    None
}

/// The panes open now. `None` = iTerm2 did not answer, never "none are open".
pub(crate) async fn open_panes() -> Option<Panes> {
    let ids: Panes = osascript(LIST, &[]).await?.lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(id, dir)| (id.to_string(), if std::path::Path::new(dir).is_dir() { dir.to_string() } else { String::new() }))
        .collect();
    *OPEN.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), ids.clone()));
    Some(ids)
}

/// The last known open panes, for the fleet list, which must not wait on
/// iTerm2: an old answer is returned as is and refreshed behind the request.
fn last_open_panes() -> Panes {
    use std::sync::atomic::Ordering::SeqCst;
    let last = OPEN.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if last.as_ref().is_none_or(|(at, _)| at.elapsed() > IDS_FRESH) && !REFRESHING.swap(true, SeqCst) {
        std::thread::spawn(|| {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                rt.block_on(open_panes());
            }
            REFRESHING.store(false, SeqCst);
        });
    }
    last.map(|(_, ids)| ids).unwrap_or_default()
}

/// Terminal names (`amux-<worker>`) of attached workers whose pane is open.
/// Asks iTerm2 nothing when no worker is attached to a pane.
pub(crate) fn running_workers(home: &std::path::Path, lane: Option<&str>) -> Vec<String> {
    let dir = home.join("sessions");
    let names: Vec<String> = match lane {
        Some(l) => vec![l.to_string()],
        None => std::fs::read_dir(&dir).into_iter().flatten().flatten()
            .filter_map(|e| e.file_name().to_str()?.strip_suffix(".env").map(str::to_string))
            .collect(),
    };
    let attached: Vec<(String, String)> = names.into_iter().filter_map(|n| {
        let id = crate::config::parse_env_file(&dir.join(format!("{n}.env"))).get(ENV_KEY)?.trim().to_string();
        (!id.is_empty()).then_some((n, id))
    }).collect();
    if attached.is_empty() {
        return vec![];
    }
    let open = last_open_panes();
    attached.into_iter().filter(|(_, id)| open.contains_key(id)).map(|(n, _)| format!("amux-{n}")).collect()
}

/// The pane's visible screen, or why there is none. A blank screen is `Ok("")`.
pub(crate) async fn capture(id: &str) -> Result<String, &'static str> {
    let out = osascript(CAPTURE, &[id]).await.ok_or("iTerm2 did not answer, so this pane could not be read")?;
    out.strip_prefix("ok\n").map(|s| s.trim_end().to_string()).ok_or(PANE_GONE)
}

pub(crate) async fn send(id: &str, text: &str, enter: bool) -> (bool, String) {
    match osascript(SEND, &[id, text, if enter { "enter" } else { "" }]).await.as_deref().map(str::trim) {
        Some("ok") => (true, "sent".into()),
        Some(_) => (false, PANE_GONE.into()),
        None => (false, UNANSWERED.into()),
    }
}

/// The bytes a terminal sends for a key the dashboard offers. `None` = no
/// mapping, so the caller refuses rather than typing the key's name.
pub(crate) fn key_bytes(key: &str) -> Option<String> {
    Some(match key {
        "Enter" => "\r".into(),
        "Escape" => "\x1b".into(),
        "Tab" => "\t".into(),
        "BTab" => "\x1b[Z".into(),
        "Space" => " ".into(),
        "BSpace" => "\x7f".into(),
        "Up" => "\x1b[A".into(),
        "Down" => "\x1b[B".into(),
        "Right" => "\x1b[C".into(),
        "Left" => "\x1b[D".into(),
        k if k.len() == 1 => k.into(),
        k => {
            let c = k.strip_prefix("C-").filter(|c| c.len() == 1)?.bytes().next()?;
            c.is_ascii_lowercase().then(|| ((c & 0x1f) as char).to_string())?
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_become_terminal_bytes_and_unknown_ones_are_refused() {
        assert_eq!(key_bytes("Enter").as_deref(), Some("\r"));
        assert_eq!(key_bytes("C-c").as_deref(), Some("\x03"));
        assert_eq!(key_bytes("2").as_deref(), Some("2"));
        assert_eq!(key_bytes("F5"), None);
    }
}
