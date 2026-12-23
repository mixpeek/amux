//! The owner's edit of a worker's draft, told back to the worker that wrote it.
//!
//! Owner, 2026-12-02: "In the outbound, when I edit something the
//! edited/saved/original should be sent to the original worker so that it
//! understands it as feedback to notate." An edit used to land only in the
//! send (an email's approve with a new body, AMUX-5021) or in the CRM voice's
//! examples (a touch's text changed by the owner), so the worker that drafted
//! it never learned what was changed and drafted the same way next time.
//!
//! Where an edit is recorded, the code calls [`note`] (it may be inside a
//! database write, where nothing can be awaited); the request path then calls
//! [`deliver`] with the app state, which sends each one to its worker's queue
//! once (the message id is per draft and per edited text, so a scheduled
//! email released later with the same edit is not told twice).
//! Verdicts: owner_edit_feedback_sent, owner_edit_feedback_undelivered.

use std::sync::Mutex;

use super::AppState;

/// One edit: which worker drafted it, what it was (`email APR-…`, `CRM touch
/// TCH-…`), and the text before and after.
#[derive(Debug, Clone, PartialEq)]
pub struct Edit {
    pub worker: String,
    pub what: String,
    pub id: String,
    pub original: String,
    pub edited: String,
}

fn pending() -> &'static Mutex<Vec<Edit>> {
    static P: std::sync::OnceLock<Mutex<Vec<Edit>>> = std::sync::OnceLock::new();
    P.get_or_init(|| Mutex::new(Vec::new()))
}

/// Record an edit to tell its worker. Nothing is recorded when there is no
/// worker to tell, or when the text did not change.
pub fn note(worker: &str, what: &str, id: &str, original: &str, edited: &str) {
    let worker = worker.trim();
    if worker.is_empty() || original.trim() == edited.trim() {
        return;
    }
    if let Ok(mut p) = pending().lock() {
        p.push(Edit { worker: worker.into(), what: what.into(), id: id.into(), original: original.into(), edited: edited.into() });
    }
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    format!("{}… [cut at {n} characters]", s.chars().take(n).collect::<String>())
}

/// The message the worker reads: its draft, what the owner sent instead, and
/// what to do with the difference.
pub fn text(e: &Edit) -> String {
    format!(
        "[amux outbound] The owner edited your {} {} before it went out. Read the change as feedback on how they want it \
         written, and note it (your memory or notes) so your next drafts start where they ended. Do not resend it.\n\n\
         {}\nYour draft:\n<<<\n{}\n>>>\n\nWhat the owner approved:\n<<<\n{}\n>>>",
        e.what, e.id, changes_text(&e.original, &e.edited), clip(e.original.trim(), 4000), clip(e.edited.trim(), 4000)
    )
}

/// What a worker is asked to do with an edit told inside another message.
pub const LEARN: &str = "Read the change as feedback on how the owner wants it written, and note it (your memory or notes) \
    so your next drafts start where this one ended.";

/// Past this many words a side, the texts speak for themselves.
const DIFF_WORDS: usize = 1500;
const DIFF_SHOWN: usize = 30;

/// Each run of words the edit replaced: (removed, added), either may be empty.
/// None when the texts are too long to compare word by word.
pub fn changes(before: &str, after: &str) -> Option<Vec<(String, String)>> {
    let a: Vec<&str> = before.split_whitespace().collect();
    let b: Vec<&str> = after.split_whitespace().collect();
    if a.len() > DIFF_WORDS || b.len() > DIFF_WORDS {
        return None;
    }
    // Longest common subsequence, from the end.
    let w = b.len() + 1;
    let mut l = vec![0u16; (a.len() + 1) * w];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            l[i * w + j] = if a[i] == b[j] { l[(i + 1) * w + j + 1] + 1 } else { l[(i + 1) * w + j].max(l[i * w + j + 1]) };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    let (mut del, mut add): (Vec<&str>, Vec<&str>) = (vec![], vec![]);
    loop {
        let same = i < a.len() && j < b.len() && a[i] == b[j];
        if (same || (i == a.len() && j == b.len())) && !(del.is_empty() && add.is_empty()) {
            out.push((del.join(" "), add.join(" ")));
            del.clear();
            add.clear();
        }
        if same {
            i += 1;
            j += 1;
        } else if i < a.len() && (j == b.len() || l[(i + 1) * w + j] >= l[i * w + j + 1]) {
            del.push(a[i]);
            i += 1;
        } else if j < b.len() {
            add.push(b[j]);
            j += 1;
        } else {
            return Some(out);
        }
    }
}

/// The changes as lines a worker reads first; empty when there are none to list.
pub fn changes_text(before: &str, after: &str) -> String {
    let Some(ch) = changes(before, after).filter(|c| !c.is_empty()) else { return String::new() };
    let mut out = String::from("What changed:\n");
    for (del, add) in ch.iter().take(DIFF_SHOWN) {
        out.push_str(&match (del.is_empty(), add.is_empty()) {
            (true, _) => format!("- added \"{}\"\n", clip(add, 300)),
            (_, true) => format!("- removed \"{}\"\n", clip(del, 300)),
            _ => format!("- \"{}\" became \"{}\"\n", clip(del, 300), clip(add, 300)),
        });
    }
    if ch.len() > DIFF_SHOWN {
        out.push_str(&format!("- and {} more\n", ch.len() - DIFF_SHOWN));
    }
    out
}

/// A stable id per draft and edited text, so the same edit is told once.
fn message_id(e: &Edit) -> String {
    use sha2::Digest;
    let h = sha2::Sha256::digest(e.edited.trim().as_bytes());
    format!("owner-edit-{}-{}", e.id, h.iter().take(6).map(|b| format!("{b:02x}")).collect::<String>())
}

/// Send every recorded edit to its worker's queue.
pub async fn deliver(state: &AppState) {
    let edits: Vec<Edit> = match pending().lock() {
        Ok(mut p) => std::mem::take(&mut *p),
        Err(_) => return,
    };
    for e in edits {
        let r = super::session_verbs::steer_enqueue_idempotent(state, &e.worker, &text(&e), "", "harness:edit-feedback", &message_id(&e)).await;
        match r {
            Ok(_) => tracing::info!(worker = %e.worker, what = %e.what, id = %e.id, measured = true, n_considered = 1,
                verdict = "owner_edit_feedback_sent", "the owner's edit of a draft was sent to the worker that wrote it"),
            Err(err) => tracing::warn!(worker = %e.worker, what = %e.what, id = %e.id, error = %err, measured = true, n_considered = 1,
                verdict = "owner_edit_feedback_undelivered", "the owner's edit could not be sent to the worker that wrote it"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_is_told_with_both_texts_once_per_edited_text() {
        let e = Edit { worker: "gtm-engine".into(), what: "email".into(), id: "apr_1".into(), original: "Hi Raj, circle back?".into(), edited: "Hi Raj, Thursday at 2?".into() };
        let t = text(&e);
        assert!(t.contains("Your draft:\n<<<\nHi Raj, circle back?\n>>>") && t.contains("What the owner approved:\n<<<\nHi Raj, Thursday at 2?\n>>>"), "{t}");
        assert!(t.contains("feedback") && t.contains("Do not resend"));
        let same = Edit { edited: "Hi Raj, Thursday at 2?  ".into(), ..e.clone() };
        assert_eq!(message_id(&e), message_id(&same), "the same edit is one message");
        let other = Edit { edited: "Hi Raj, Friday?".into(), ..e.clone() };
        assert_ne!(message_id(&e), message_id(&other), "a new edit is a new message");
    }

    #[test]
    fn the_worker_is_told_which_words_changed() {
        let ch = changes("Hi Raj, just circling back on this. Ethan", "Hi Raj, are you free Thursday? Ethan Steininger").unwrap();
        assert_eq!(ch, vec![("just circling back on this.".into(), "are you free Thursday?".into()), (String::new(), "Steininger".into())]);
        let t = changes_text("Hi Raj, thanks a lot", "Hi Raj, thanks");
        assert_eq!(t, "What changed:\n- removed \"a lot\"\n");
        assert_eq!(changes("same words", "same  words").unwrap(), vec![], "spacing alone is not a change of words");
        assert_eq!(changes_text(&"x ".repeat(2000), "y"), "", "too long to compare says nothing rather than something wrong");
    }

    #[test]
    fn nothing_is_noted_without_a_worker_or_a_change() {
        let before = pending().lock().unwrap().len();
        note("", "email", "apr_x", "a", "b");
        note("w", "email", "apr_y", "same", " same ");
        assert_eq!(pending().lock().unwrap().len(), before);
        note("w", "email", "apr_z", "a", "b");
        let mut p = pending().lock().unwrap();
        assert!(p.iter().any(|e| e.id == "apr_z"));
        p.retain(|e| e.id != "apr_z");
    }

    #[test]
    fn a_long_draft_is_cut_and_says_so() {
        let e = Edit { worker: "w".into(), what: "email".into(), id: "apr_2".into(), original: "x".repeat(5000), edited: "y".into() };
        assert!(text(&e).contains("[cut at 4000 characters]"));
    }
}

