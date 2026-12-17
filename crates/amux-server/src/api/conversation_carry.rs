//! A worker keeps its conversation when its provider changes (owner,
//! 2026-12-17: "Switching models, providers, changing directories ... verify
//! everything transitions smoothly and fast").
//!
//! Measured on a real worker that day: told a codeword on Claude, then moved to
//! Codex, it answered "No prior codeword is visible in this conversation": no
//! provider can resume another's transcript. So the old one's readable text is
//! saved beside the worker, and the next message it is sent carries the end of
//! it, with the path of the rest. One note, on the delivered text only: the
//! Messages row keeps the sender's words. (A launch prompt would spend a turn
//! nobody asked for, and Gemini has no rules channel at all.) An isolated
//! worker gets no note: nothing is injected into it.

use super::session_verbs::{home, load_meta, update_meta};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const META_KEY: &str = "conversation_carry";
/// How much of the conversation is kept in the file, and how much rides along.
const FILE_BUDGET: usize = 256 * 1024;
const INLINE_CHARS: usize = 3000;

fn carry_file(name: &str) -> PathBuf {
    home().join("handoff").join(format!("{name}.md"))
}

/// The last `n` characters of `s`, from the start of a line where there is one.
fn tail(s: &str, n: usize) -> &str {
    let Some((at, _)) = s.char_indices().rev().nth(n.saturating_sub(1)) else { return s };
    let cut = &s[at..];
    match cut.find('\n') {
        Some(i) if at > 0 && i + 1 < cut.len() => &cut[i + 1..],
        _ => cut,
    }
}

/// Before a provider change stops the old one: keep what was said. Returns
/// whether there was a conversation to keep.
pub(crate) fn save_before_switch(name: &str, from: &str, to: &str, isolated: bool, screen: &str) -> bool {
    if isolated {
        return false;
    }
    let text = match super::session_verbs::readable_conversation(name, from, FILE_BUDGET) {
        Ok(t) if !t.trim().is_empty() => t,
        _ if !screen.trim().is_empty() => screen.to_string(),
        Ok(_) => return false,
        Err(why) => {
            tracing::warn!(session = name, from, to, why, measured = false, n_considered = 0,
                verdict = "conversation_carry_unread", "the conversation could not be read before a provider change; the new provider starts without it");
            return false;
        }
    };
    let path = carry_file(name);
    // A leg that was never handed over (switched twice with no message between)
    // stays in front of this one.
    let earlier = if load_meta(name).contains_key(META_KEY) { std::fs::read_to_string(&path).unwrap_or_default() } else { String::new() };
    let whole = if earlier.is_empty() { text } else { format!("{earlier}\n\n{text}") };
    let saved = std::fs::create_dir_all(home().join("handoff")).and_then(|()| std::fs::write(&path, tail(&whole, FILE_BUDGET)));
    if let Err(e) = saved {
        tracing::warn!(session = name, from, to, error = %e, verdict = "conversation_carry_unsaved", "the conversation could not be saved for the new provider");
        return false;
    }
    update_meta(name, &[(META_KEY, json!({"from": from, "to": to}))]);
    tracing::info!(session = name, from, to, bytes = whole.len(), measured = true, n_considered = 1,
        verdict = "conversation_carry_saved", "the conversation goes to the new provider with its next message");
    true
}

/// The note the next message carries after a provider change, once.
pub(crate) fn take_note(name: &str) -> Option<String> {
    let mark = load_meta(name).get(META_KEY).cloned()?;
    update_meta(name, &[(META_KEY, Value::Null)]);
    let from = mark["from"].as_str()?;
    let path = carry_file(name);
    let text = std::fs::read_to_string(&path).ok()?;
    tracing::info!(session = name, from, measured = true, n_considered = 1, verdict = "conversation_carry_delivered",
        "the first message after a provider change carries the conversation so far");
    Some(note(super::session_verbs::provider_label(from), &path, &text))
}

fn note(from: &str, path: &Path, text: &str) -> String {
    format!(
        "[amux: you are the same worker, moved here from {from}. This is the end of your conversation so far; \
         continue it. All of it is in {}.]\n\n{}\n\n[amux: end of the earlier conversation. The message now:]\n\n",
        path.display(),
        tail(text.trim(), INLINE_CHARS),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gemini keeps no transcript amux reads (2026-12-17: moving a worker from
    /// Gemini to Claude dropped what was said on Gemini); its scrollback is kept.
    #[test]
    fn a_provider_with_no_readable_transcript_hands_over_its_screen() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("sessions/gw.env"), "CC_PROVIDER=gemini\n").unwrap();
        assert!(!save_before_switch("gw", "gemini", "claude", false, ""), "nothing to keep is not claimed");
        assert!(save_before_switch("gw", "gemini", "claude", false, " > the codeword is LIME\n\u{2726} noted"));
        let n = take_note("gw").unwrap();
        assert!(n.contains("moved here from Gemini") && n.contains("the codeword is LIME"), "{n}");
        assert!(take_note("gw").is_none(), "once");
        assert!(!save_before_switch("gw", "gemini", "claude", true, "secret"), "isolated: nothing injected");
    }

    #[test]
    fn the_note_carries_the_end_of_a_long_conversation_and_where_the_rest_is() {
        let long = format!("START\n{}\nthe codeword is BLUE 😀\n", "filler line\n".repeat(2000));
        let n = note("Claude Code", Path::new("/h/w.md"), &long);
        assert!(n.contains("moved here from Claude Code") && n.contains("/h/w.md"), "{n}");
        assert!(n.contains("the codeword is BLUE 😀") && !n.contains("START"));
        assert!(n.len() < INLINE_CHARS + 600);
        assert_eq!(tail("abc", 10), "abc");
        assert_eq!(tail("a\nbc", 3), "bc");
    }
}
