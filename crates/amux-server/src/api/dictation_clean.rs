//! Dictation cleanup: what happens to a take's words between the recognizer
//! and the field they land in, for every surface (browser, Mac app, iPhone).
//!
//! Settings live in `DictSettings` (api/dictation.rs, `GET/PUT
//! /api/dictation/settings`); this module holds the parts that act on them:
//! the formatting switches, the target-context privacy switches, voice
//! snippets, the never-learn list and the everyday-words filter, and the
//! dictionary's export and import.
//!
//! ## `POST /api/dictation/clean` (for the Mac app's 🌐 bar and any client
//! that pastes before the server has seen the take)
//!
//! Request (JSON, at most 64 KB):
//!
//! ```json
//! { "text": "um so the pricing page is live",
//!   "budget_ms": 1500,
//!   "context": { "app": "Slack", "bundle_id": "com.tinyspeck.slackmacgap",
//!                "window_title": "#launch", "url": "https://app.slack.com/client/T1/C2",
//!                "document": "", "before": "Status update:", "after": "", "selection": "" } }
//! ```
//!
//! Every `context` field is optional. Each kind is used only when its switch
//! in `DictSettings.context_kinds` is on (`app` covers `app` and `bundle_id`;
//! `window_title`, `document`, `url`, `surrounding` covers `before` and
//! `after`, `selection`); a field whose switch is off is dropped on arrival
//! and never reaches a model. A URL loses its query and fragment. Fields are
//! cut to fit 16 KB in all (`before` keeps its end, `after` its start). The
//! server logs lengths and a hash, never the text.
//!
//! Response (always 200 for a readable request):
//!
//! ```json
//! { "text": "So the pricing page is live.", "raw": "um so the pricing page is live",
//!   "changed": true, "model": true, "verdict": "dictation_clean_model",
//!   "ms": 840, "snippets": 0, "context_used": ["app", "window_title"], "measured": true }
//! ```
//!
//! `text` is what to paste. It always carries the dictionary, the formatting
//! switches and snippets; `model` says whether the meta-task model's pass also
//! made it in. When the model is off, slower than `budget_ms` (default 2500,
//! at most 10000), fails, or changes the words, `text` is the words without
//! that pass and `verdict` says which. Nothing is stored: after pasting, send
//! the take to `POST /api/dictate` as JSON with `text` = what was pasted,
//! `raw` = what the recognizer heard and `"cleaned": true`, so history keeps
//! both and the server does not clean it a second time.
//!
//! `POST /api/dictate` also accepts `context` (JSON body) or the header
//! `X-Amux-Dictation-Context` (base64 of the same JSON, for raw audio
//! uploads), and `final_pass` (`true`/`false`, body or query) to ask for, or
//! skip, re-transcribing a device-heard take with the server's engine.

use super::dictation::{correct_words, dict_rows, dn_targets, read_settings, DictSettings, SETTINGS_KEY};
use super::{internal, AppState};
use crate::db::{PendingEvent, WriteOutcome};
use amux_core::revision::{EntityType, MutationKind};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

// ---- settings parts ---------------------------------------------------------

/// The formatting switches (Athena's DEFAULT_SHARED_SETTINGS, research §3.8).
/// Filler removal is on, as the Gemini prompt always did; the rest are off, so
/// a word like "period" or "twenty" stays a word unless the owner asks.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub(crate) struct Formatting {
    /// Drop "um", "uh", "erm" (and ask the model to drop "like" / "you know" used as filler).
    pub filler_words: bool,
    /// "comma", "period", "question mark", "new line" become the mark.
    pub spoken_punctuation: bool,
    /// "twenty three" becomes 23 (the model's pass).
    pub numerals: bool,
    /// Swear words are masked ("f***").
    pub profanity: bool,
}

impl Default for Formatting {
    fn default() -> Self {
        Self { filler_words: true, spoken_punctuation: false, numerals: false, profanity: false }
    }
}

/// Which kinds of target context a client may send for cleanup. App name and
/// window title are on: they name where the words go and rarely hold private
/// text. Document name, web address, the text around the cursor and the
/// selection are off: they carry another app's content (a URL can carry a
/// token) to the meta-task model, which may be a cloud model, and nothing at
/// dictation time shows that it went.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub(crate) struct ContextKinds {
    pub app: bool,
    pub window_title: bool,
    pub document: bool,
    pub url: bool,
    pub surrounding: bool,
    pub selection: bool,
}

impl Default for ContextKinds {
    fn default() -> Self {
        Self { app: true, window_title: true, document: false, url: false, surrounding: false, selection: false }
    }
}

/// A spoken trigger phrase and the text it becomes.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub(crate) struct Snippet {
    pub trigger: String,
    pub text: String,
}

pub(crate) const SNIPPETS_MAX: usize = 100;
pub(crate) const SNIPPET_TRIGGER_MAX: usize = 80;
pub(crate) const SNIPPET_TEXT_MAX: usize = 4000;
pub(crate) const NEVER_LEARN_MAX: usize = 1000;
pub(crate) const NEVER_LEARN_ITEM_MAX: usize = 120;

/// Language codes the settings accept: `auto`, or a two- or three-letter code
/// with an optional region (`en`, `pt-BR`). Engines get the base code.
pub(crate) fn valid_language(code: &str) -> bool {
    if code == "auto" {
        return true;
    }
    let mut parts = code.split('-');
    let base = parts.next().unwrap_or("");
    let region = parts.next();
    parts.next().is_none()
        && (2..=3).contains(&base.len())
        && base.chars().all(|c| c.is_ascii_lowercase())
        && region.is_none_or(|r| (2..=4).contains(&r.len()) && r.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// The base code an engine takes, or None for auto-detect.
pub(crate) fn engine_language(code: &str) -> Option<String> {
    let c = code.trim();
    if c.is_empty() || c == "auto" {
        return None;
    }
    Some(c.split('-').next().unwrap_or(c).to_ascii_lowercase())
}

/// Tidy and check what a client sent: trims, drops empty rows, caps sizes.
/// Err names the first thing that cannot be kept.
pub(crate) fn normalize_settings(s: &mut DictSettings) -> Result<(), String> {
    s.language = s.language.trim().to_string();
    if s.language.is_empty() {
        s.language = "en".into();
    }
    if !valid_language(&s.language) {
        return Err(format!("language \"{}\" is not a language code (use auto, en, es, pt-BR ...)", s.language));
    }
    s.final_pass = s.final_pass.trim().to_ascii_lowercase();
    if s.final_pass.is_empty() {
        s.final_pass = "off".into();
    }
    if !["off", "auto", "always"].contains(&s.final_pass.as_str()) {
        return Err("final_pass must be off, auto or always".into());
    }
    let mut seen = std::collections::HashSet::new();
    let mut snippets = Vec::new();
    for sn in std::mem::take(&mut s.snippets) {
        let trigger = sn.trigger.split_whitespace().collect::<Vec<_>>().join(" ");
        let text = sn.text.trim().to_string();
        if trigger.is_empty() && text.is_empty() {
            continue;
        }
        if trigger_words(&trigger).is_empty() {
            return Err(format!("snippet trigger \"{trigger}\" has no words"));
        }
        if text.is_empty() {
            return Err(format!("snippet \"{trigger}\" has no text"));
        }
        if trigger.chars().count() > SNIPPET_TRIGGER_MAX {
            return Err(format!("snippet trigger is over {SNIPPET_TRIGGER_MAX} characters"));
        }
        if text.chars().count() > SNIPPET_TEXT_MAX {
            return Err(format!("snippet \"{trigger}\" is over {SNIPPET_TEXT_MAX} characters"));
        }
        if !seen.insert(trigger_words(&trigger).join(" ")) {
            return Err(format!("two snippets have the trigger \"{trigger}\""));
        }
        snippets.push(Snippet { trigger, text });
    }
    if snippets.len() > SNIPPETS_MAX {
        return Err(format!("at most {SNIPPETS_MAX} snippets"));
    }
    s.snippets = snippets;
    let mut seen = std::collections::HashSet::new();
    let mut never = Vec::new();
    for w in std::mem::take(&mut s.never_learn) {
        let w = w.split_whitespace().collect::<Vec<_>>().join(" ");
        if w.is_empty() {
            continue;
        }
        if w.chars().count() > NEVER_LEARN_ITEM_MAX {
            return Err(format!("a never-learn entry is over {NEVER_LEARN_ITEM_MAX} characters"));
        }
        if seen.insert(w.to_lowercase()) {
            never.push(w);
        }
    }
    if never.len() > NEVER_LEARN_MAX {
        return Err(format!("at most {NEVER_LEARN_MAX} never-learn entries"));
    }
    s.never_learn = never;
    Ok(())
}

/// Overlay a client's partial settings onto the stored ones, two levels deep,
/// so a client that knows only some fields (an older Mac app or phone) does not
/// reset the rest.
pub(crate) fn merge_settings(current: &DictSettings, patch: &Value) -> Result<DictSettings, String> {
    let Some(p) = patch.as_object() else { return Err("settings must be a JSON object".into()) };
    let mut base = serde_json::to_value(current).map_err(|e| e.to_string())?;
    let Some(obj) = base.as_object_mut() else { return Err("stored settings are not an object".into()) };
    for (k, v) in p {
        match (obj.get_mut(k), v) {
            (Some(Value::Object(have)), Value::Object(want)) => {
                for (k2, v2) in want {
                    have.insert(k2.clone(), v2.clone());
                }
            }
            _ => {
                obj.insert(k.clone(), v.clone());
            }
        }
    }
    serde_json::from_value(base).map_err(|e| format!("invalid settings: {e}"))
}

// ---- target context ---------------------------------------------------------

/// What a client knows about where the words go. See the module doc.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub(crate) struct TargetContext {
    pub app: String,
    pub bundle_id: String,
    pub window_title: String,
    pub url: String,
    pub document: String,
    pub before: String,
    pub after: String,
    pub selection: String,
}

pub(crate) const CONTEXT_MAX_BYTES: usize = 16 * 1024;

/// The first `max` bytes of `s` on a character boundary.
fn head(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// The last `max` bytes of `s` on a character boundary.
fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

/// A URL without its query and fragment, where tokens live.
fn bare_url(u: &str) -> String {
    let u = u.trim();
    let cut = u.find(['?', '#']).unwrap_or(u.len());
    u[..cut].to_string()
}

impl TargetContext {
    /// Only the kinds the owner allowed, each cut to its share of 16 KB.
    pub(crate) fn allowed(&self, k: &ContextKinds) -> TargetContext {
        let pick = |on: bool, v: &str, max: usize| if on { head(v, max) } else { String::new() };
        let t = TargetContext {
            app: pick(k.app, &self.app, 512),
            bundle_id: pick(k.app, &self.bundle_id, 256),
            window_title: pick(k.window_title, &self.window_title, 512),
            document: pick(k.document, &self.document, 512),
            url: if k.url { head(&bare_url(&self.url), 2048) } else { String::new() },
            before: if k.surrounding { tail(&self.before, 6 * 1024) } else { String::new() },
            after: if k.surrounding { head(&self.after, 3 * 1024) } else { String::new() },
            selection: pick(k.selection, &self.selection, 3 * 1024),
        };
        debug_assert!(t.bytes() <= CONTEXT_MAX_BYTES);
        t
    }

    fn bytes(&self) -> usize {
        self.fields().iter().map(|(_, v)| v.len()).sum()
    }

    fn fields(&self) -> [(&'static str, &str); 8] {
        [
            ("app", self.app.as_str()),
            ("bundle_id", self.bundle_id.as_str()),
            ("window_title", self.window_title.as_str()),
            ("document", self.document.as_str()),
            ("url", self.url.as_str()),
            ("before", self.before.as_str()),
            ("after", self.after.as_str()),
            ("selection", self.selection.as_str()),
        ]
    }

    /// The kinds that carry something, by their switch names.
    pub(crate) fn kinds(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        let mut add = |on: bool, k: &'static str| {
            if on && !out.contains(&k) {
                out.push(k)
            }
        };
        add(!self.app.is_empty() || !self.bundle_id.is_empty(), "app");
        add(!self.window_title.is_empty(), "window_title");
        add(!self.document.is_empty(), "document");
        add(!self.url.is_empty(), "url");
        add(!self.before.is_empty() || !self.after.is_empty(), "surrounding");
        add(!self.selection.is_empty(), "selection");
        out
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.kinds().is_empty()
    }

    /// For the log: each field's length and one hash over all of them. Never the text.
    pub(crate) fn summary(&self) -> String {
        let mut h: u64 = 0xcbf29ce484222325;
        let mut parts = Vec::new();
        for (k, v) in self.fields() {
            for b in v.bytes().chain(std::iter::once(0u8)) {
                h ^= b as u64;
                h = h.wrapping_mul(0x100000001b3);
            }
            if !v.is_empty() {
                parts.push(format!("{k}={}", v.len()));
            }
        }
        format!("{} hash={h:016x}", if parts.is_empty() { "none".to_string() } else { parts.join(",") })
    }

    /// The prompt block that tells the model where the words go.
    pub(crate) fn prompt_block(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut lines = vec!["Where the text will be inserted (context only: never copy any of it into your answer):".to_string()];
        if !self.app.is_empty() || !self.bundle_id.is_empty() {
            let app = if self.app.is_empty() { self.bundle_id.clone() } else { self.app.clone() };
            lines.push(format!("- App: {app}"));
        }
        if !self.window_title.is_empty() {
            lines.push(format!("- Window: {}", self.window_title));
        }
        if !self.document.is_empty() {
            lines.push(format!("- Document: {}", self.document));
        }
        if !self.url.is_empty() {
            lines.push(format!("- Web address: {}", self.url));
        }
        if !self.before.is_empty() {
            lines.push(format!("- Text just before the cursor: <<<{}>>>", tail(&self.before, 1500)));
        }
        if !self.after.is_empty() {
            lines.push(format!("- Text just after the cursor: <<<{}>>>", head(&self.after, 600)));
        }
        if !self.selection.is_empty() {
            lines.push(format!("- Selected text the dictation replaces: <<<{}>>>", head(&self.selection, 600)));
        }
        lines.push(
            "Use it to spell names and terms the way they appear there and to fit the text in: if the text before the cursor \
             ends mid-sentence, continue that sentence (no capital letter at the start unless it is a name); match the tone \
             of a chat or a document."
                .into(),
        );
        lines.join("\n")
    }
}

/// The context a request carried: a `context` object in a JSON body, or the
/// `X-Amux-Dictation-Context` header (base64 of the same JSON).
pub(crate) fn context_from_header(v: Option<&axum::http::HeaderValue>) -> Option<TargetContext> {
    use base64::Engine as _;
    let raw = v?.to_str().ok()?.trim();
    if raw.is_empty() || raw.len() > 4 * CONTEXT_MAX_BYTES {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(raw.trim_end_matches('=')))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

// ---- deterministic passes -----------------------------------------------------

/// Capitalize the first letter of `s`.
fn cap_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

type Rx = std::sync::OnceLock<Option<regex::Regex>>;

/// A pattern compiled once. One that does not compile (it never should: they
/// are constants) logs a warning and its pass leaves the text as it was.
fn rx<'a>(cell: &'a Rx, name: &str, pat: &str) -> Option<&'a regex::Regex> {
    cell.get_or_init(|| match regex::Regex::new(pat) {
        Ok(r) => Some(r),
        Err(e) => {
            tracing::warn!(pattern = name, error = %e, verdict = "dictation_clean_pattern_invalid", "a dictation cleanup pattern did not compile; that pass is skipped");
            None
        }
    })
    .as_ref()
}

/// Spaces before punctuation and doubled spaces, from words taken out.
fn tidy(s: &str) -> String {
    static SP: Rx = Rx::new();
    static DUP: Rx = Rx::new();
    let mut s = s.to_string();
    if let Some(sp) = rx(&SP, "tidy", r"[ \t]+([,.!?;:])") {
        s = sp.replace_all(&s, "$1").into_owned();
    }
    if let Some(dup) = rx(&DUP, "dup", r"[ \t]{2,}") {
        s = dup.replace_all(&s, " ").into_owned();
    }
    s.trim_matches(|c: char| c == ' ' || c == '\t').trim_start_matches([',', ' ']).to_string()
}

/// Is `at` the start of a sentence in `s`: the start, or after . ! ? or a line break.
fn sentence_start(s: &str, at: usize) -> bool {
    let before = s[..at].trim_end_matches([' ', '\t']);
    before.is_empty() || before.ends_with(['.', '!', '?', '\n'])
}

/// "um", "uh", "erm" and their kin taken out, with a sentence that started
/// with one keeping its capital.
pub(crate) fn strip_fillers(text: &str) -> String {
    static RE: Rx = Rx::new();
    let Some(re) = rx(&RE, "filler", r"(?i)\b(?:u+m+|u+h+m*|e+r+m+|hm+)\b,?[ \t]*") else { return text.to_string() };
    if !re.is_match(text) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut cap_at: Vec<usize> = Vec::new();
    for m in re.find_iter(text) {
        out.push_str(&text[last..m.start()]);
        let starts = sentence_start(text, m.start());
        let was_cap = text[m.start()..].starts_with(|c: char| c.is_uppercase());
        if starts && (was_cap || m.start() == 0) {
            cap_at.push(out.len());
        }
        last = m.end();
    }
    out.push_str(&text[last..]);
    for at in cap_at.into_iter().rev() {
        if at < out.len() && out.is_char_boundary(at) {
            let rest = cap_first(&out[at..]);
            out.truncate(at);
            out.push_str(&rest);
        }
    }
    tidy(&out)
}

/// "scratch that" (or "strike that") said as its own phrase takes back the
/// sentence before it. A mark or the start must come before it and a mark or
/// the end after it, so "scratch that itch" stays words. A take it would empty
/// is left as heard: nothing pasted reads as a take that was lost.
pub(crate) fn scratch_that(text: &str) -> String {
    static RE: Rx = Rx::new();
    let Some(re) = rx(&RE, "scratch", r"(?i)(?:^|[.!?,;\n])[ \t]*(?:scratch|strike) that[ \t]*(?:[.!?,;]+[ \t]*|$)") else { return text.to_string() };
    let mut out = text.to_string();
    while let Some(m) = re.find(&out) {
        let (at, end) = (m.start(), m.end());
        let from = out[..at].rfind(['.', '!', '?', '\n']).map_or(0, |i| i + 1);
        let rest = cap_first(&out[end..]);
        let head = out[..from].trim_end_matches([' ', '\t']);
        let gap = if head.is_empty() || head.ends_with('\n') || rest.is_empty() { "" } else { " " };
        out = format!("{head}{gap}{rest}");
    }
    if out.trim().is_empty() { text.to_string() } else { out }
}

/// Spoken punctuation as the mark it names.
pub(crate) fn spoken_punctuation(text: &str) -> String {
    static RE: Rx = Rx::new();
    let Some(re) = rx(
        &RE,
        "punctuation",
        r"(?i)[,.]?[ \t]*\b(?P<w>new paragraph|new line|newline|question mark|exclamation (?:mark|point)|full stop|period|comma|semicolon|colon)\b[,.!?]?",
    ) else {
        return text.to_string();
    };
    if !re.is_match(text) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut cap_next = false;
    for c in re.captures_iter(text) {
        let (Some(m), Some(w)) = (c.get(0), c.name("w")) else { continue };
        let mut piece = &text[last..m.start()];
        if cap_next {
            let t = piece.trim_start();
            out.push_str(&piece[..piece.len() - t.len()]);
            out.push_str(&cap_first(t));
            piece = "";
        }
        out.push_str(piece);
        let mark = match w.as_str().to_lowercase().as_str() {
            "new paragraph" => "\n\n",
            "new line" | "newline" => "\n",
            "question mark" => "?",
            "full stop" | "period" => ".",
            "comma" => ",",
            "semicolon" => ";",
            "colon" => ":",
            _ => "!",
        };
        while out.ends_with([' ', '\t']) {
            out.pop();
        }
        out.push_str(mark);
        cap_next = matches!(mark, "." | "?" | "!" | "\n" | "\n\n");
        last = m.end();
        // The next word gets one space after a mark (none after a line break).
        let rest = &text[last..];
        let skip = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        last += skip;
        if !mark.starts_with('\n') && text[last..].starts_with(|c: char| c.is_alphanumeric()) {
            out.push(' ');
        }
    }
    let rest = &text[last..];
    out.push_str(&if cap_next { cap_first(rest) } else { rest.to_string() });
    out.trim().to_string()
}

const PROFANITY: &[&str] = &[
    "fuck", "fucks", "fucking", "fucked", "fucker", "fuckers", "motherfucker", "motherfuckers", "shit", "shits", "shitty", "bullshit",
    "bitch", "bitches", "asshole", "assholes", "bastard", "bastards", "dick", "dicks", "cunt", "cunts", "damn", "goddamn", "piss",
    "pissed",
];

/// Swear words masked after their first letter.
pub(crate) fn mask_profanity(text: &str) -> String {
    static RE: Rx = Rx::new();
    let pat = format!(r"(?i)\b(?:{})\b", PROFANITY.join("|"));
    let Some(re) = rx(&RE, "profanity", &pat) else { return text.to_string() };
    re.replace_all(text, |c: &regex::Captures| {
        let w = &c[0];
        let mut cs = w.chars();
        let first = cs.next().map(String::from).unwrap_or_default();
        first + &"*".repeat(cs.count())
    })
    .into_owned()
}

/// Words the model may drop under the switches, beyond the list markers.
pub(crate) fn droppable_words(f: &Formatting) -> Vec<&'static str> {
    let mut out = Vec::new();
    if f.filler_words {
        out.extend(["um", "uh", "erm", "er", "hmm", "like", "you", "know", "basically", "actually", "literally", "i", "mean"]);
    }
    if f.spoken_punctuation {
        out.extend(["comma", "period", "full", "stop", "question", "mark", "exclamation", "point", "colon", "semicolon", "new", "line", "paragraph"]);
    }
    if f.numerals {
        out.extend([
            "zero", "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen", "twenty", "thirty",
            "forty", "fifty", "sixty", "seventy", "eighty", "ninety", "hundred", "thousand", "million", "billion", "point", "percent",
            "dollars", "dollar", "a", "and", "oh",
        ]);
    }
    out
}

/// What the switches ask of the model, as prompt lines.
pub(crate) fn formatting_instructions(f: &Formatting, language: &str) -> Vec<String> {
    let mut out = Vec::new();
    if f.filler_words {
        out.push("Remove filler words (um, uh, er, and \"like\" or \"you know\" when they are filler).".to_string());
    } else {
        out.push("Keep every word, filler words included.".to_string());
    }
    if f.spoken_punctuation {
        out.push(
            "Spoken punctuation becomes the mark: \"comma\" a comma, \"period\" or \"full stop\" a full stop, \"question mark\" a \
             question mark, \"new line\" a line break, \"new paragraph\" a blank line."
                .to_string(),
        );
    }
    if f.numerals {
        out.push("Write numbers as digits (\"twenty three\" is 23, \"five percent\" is 5%).".to_string());
    }
    if let Some(code) = engine_language(language) {
        out.push(format!("The text is in the language with code \"{code}\"; keep it in that language."));
    } else {
        out.push("Keep the text in the language it was spoken in.".to_string());
    }
    out
}

// ---- snippets -----------------------------------------------------------------

/// A phrase's words for matching: lowercase letters and digits, apostrophes dropped.
pub(crate) fn trigger_words(s: &str) -> Vec<String> {
    s.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '\u{2019}'))
        .map(|w| w.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase())
        .filter(|w| !w.is_empty())
        .collect()
}

/// Every snippet trigger said in `text` replaced by its text. A trigger
/// matches whatever punctuation and case the recognizer put around and
/// between its words ("My signature." matches "my signature"); punctuation
/// right after the trigger goes with it. Longer triggers win. Returns the new
/// text and how many were expanded.
pub(crate) fn apply_snippets(text: &str, snippets: &[Snippet]) -> (String, usize) {
    if snippets.is_empty() || text.is_empty() {
        return (text.to_string(), 0);
    }
    // (start byte, end byte, word) for each word of the text.
    let mut words: Vec<(usize, usize, String)> = Vec::new();
    let mut start: Option<usize> = None;
    let is_word = |c: char| c.is_alphanumeric() || c == '\'' || c == '\u{2019}';
    for (i, c) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
        match (start, is_word(c)) {
            (None, true) => start = Some(i),
            (Some(s), false) => {
                let w: String = text[s..i].chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
                if !w.is_empty() {
                    words.push((s, i, w));
                }
                start = None;
            }
            _ => {}
        }
    }
    let mut triggers: Vec<(Vec<String>, &str)> =
        snippets.iter().map(|s| (trigger_words(&s.trigger), s.text.as_str())).filter(|(w, _)| !w.is_empty()).collect();
    triggers.sort_by_key(|(w, _)| std::cmp::Reverse(w.len()));
    let (mut out, mut last, mut i, mut n) = (String::new(), 0usize, 0usize, 0usize);
    while i < words.len() {
        let hit = triggers.iter().find(|(t, _)| i + t.len() <= words.len() && t.iter().zip(&words[i..]).all(|(a, b)| *a == b.2));
        match hit {
            Some((t, body)) => {
                let from = words[i].0;
                let mut to = words[i + t.len() - 1].1;
                let rest = &text[to..];
                let punct = rest.len() - rest.trim_start_matches(['.', ',', '!', '?', ';', ':']).len();
                to += punct;
                out.push_str(&text[last..from]);
                out.push_str(body);
                last = to;
                i += t.len();
                n += 1;
            }
            None => i += 1,
        }
    }
    out.push_str(&text[last..]);
    (out, n)
}

// ---- learning filters -----------------------------------------------------------

/// Common English words a dictionary never needs: a recognizer already knows
/// them, and a "correction" to one is a typo fix or a rewrite (research §3.9,
/// Athena's EVERYDAY_WORDS_PATH).
const EVERYDAY: &[&str] = &[
    "a", "about", "above", "after", "again", "against", "all", "almost", "also", "always", "am", "an", "and", "another", "any",
    "anyone", "anything", "are", "around", "as", "ask", "at", "away", "back", "bad", "be", "because", "been", "before", "being",
    "below", "best", "better", "between", "big", "both", "bring", "build", "but", "buy", "by", "call", "came", "can", "cannot",
    "case", "change", "check", "close", "come", "could", "day", "days", "did", "different", "do", "does", "doing", "done", "down",
    "during", "each", "early", "easy", "either", "else", "end", "enough", "even", "ever", "every", "everyone", "everything",
    "fact", "far", "fast", "feel", "few", "find", "fine", "first", "fix", "for", "found", "free", "from", "full", "get", "give",
    "go", "goes", "going", "good", "got", "great", "group", "had", "hand", "has", "have", "having", "he", "hello", "help", "her",
    "here", "hey", "hi", "high", "him", "his", "home", "hour", "hours", "how", "however", "i", "idea", "if", "important", "in",
    "into", "is", "issue", "it", "its", "it's", "itself", "job", "just", "keep", "kind", "know", "last", "late", "later", "least",
    "left", "less", "let", "life", "like", "line", "list", "little", "long", "look", "lot", "made", "make", "many", "may", "maybe",
    "me", "mean", "meeting", "might", "mind", "minute", "minutes", "more", "morning", "most", "move", "much", "must", "my", "name",
    "need", "never", "new", "next", "nice", "night", "no", "not", "note", "nothing", "now", "number", "of", "off", "often", "oh",
    "ok", "okay", "old", "on", "once", "one", "only", "open", "or", "order", "other", "our", "out", "over", "own", "page", "part",
    "people", "per", "place", "plan", "please", "point", "put", "question", "quick", "quite", "rather", "really", "right", "run",
    "said", "same", "say", "see", "seem", "send", "set", "she", "should", "show", "side", "since", "small", "so", "some",
    "someone", "something", "soon", "start", "still", "stop", "such", "sure", "take", "talk", "team", "tell", "than", "thank",
    "thanks", "that", "the", "their", "them", "then", "there", "these", "they", "thing", "things", "think", "this", "those",
    "though", "thought", "through", "time", "to", "today", "together", "tomorrow", "too", "top", "try", "turn", "two", "under",
    "until", "up", "us", "use", "used", "very", "want", "was", "way", "we", "week", "well", "went", "were", "what", "when",
    "where", "which", "while", "who", "why", "will", "with", "without", "word", "words", "work", "working", "would", "write",
    "yeah", "year", "yes", "yesterday", "yet", "you", "your", "yours",
];

/// A learned term every word of which is an everyday word, written in lower
/// case. A capitalized one ("Will", "Apple") may be a name, so it is left to
/// the model's judgement.
pub(crate) fn is_everyday(term: &str) -> bool {
    let t = term.trim();
    if t.is_empty() || t.chars().any(|c| c.is_uppercase() || c.is_ascii_digit()) {
        return false;
    }
    let words: Vec<String> = t.split_whitespace().map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'').to_string()).collect();
    !words.is_empty() && words.iter().all(|w| EVERYDAY.contains(&w.as_str()))
}

/// Is any of `terms` on the never-learn list (case and spacing ignored)?
pub(crate) fn on_never_learn(list: &[String], terms: &[&str]) -> bool {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    terms.iter().filter(|t| !t.trim().is_empty()).any(|t| list.iter().any(|n| norm(n) == norm(t)))
}

// ---- the cleanup pipeline -------------------------------------------------------

/// What the cleanup did, for the response and the log.
#[derive(Debug, Clone)]
pub(crate) struct Cleaned {
    pub text: String,
    pub model: bool,
    pub verdict: &'static str,
    pub snippets: usize,
}

/// The deterministic passes that run before the model: "scratch that", spoken lists, filler
/// words and spoken punctuation.
pub(crate) fn before_model(text: &str, f: &Formatting) -> String {
    let mut t = super::dictation::format_spoken_list(&scratch_that(text));
    if f.filler_words {
        t = strip_fillers(&t);
    }
    if f.spoken_punctuation {
        t = spoken_punctuation(&t);
    }
    t
}

/// The passes that run after the model: profanity, then snippets (last, so no
/// model can reword the stored text).
pub(crate) fn after_model(text: &str, s: &DictSettings) -> (String, usize) {
    let t = if s.formatting.profanity { mask_profanity(text) } else { text.to_string() };
    apply_snippets(&t, &s.snippets)
}

/// When the model's pass runs. `/api/dictate` lays out every long take with
/// the model, as it always has (`Always`). `/api/dictation/clean` sits between
/// the key release and the paste, so it calls the model only when the model
/// can change the text (`IfUseful`): a context kind arrived, or a switch only
/// the model can carry out (numerals) is on. Everything else is rules and
/// returns at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelWhen {
    Always,
    IfUseful,
    /// The engine that heard the take laid it out already (Gemini).
    Never,
}

/// Can the model's pass change this take beyond what the rules already did?
pub(crate) fn model_can_change(f: &Formatting, ctx: &TargetContext) -> bool {
    f.numerals || !ctx.is_empty()
}

// ---- can the formatting model answer in time? ----------------------------------------

/// What the model gate last found, cached so no take pays to discover it.
#[derive(Debug, Clone)]
struct GateState {
    /// The route as `helper_route` named it, to see a settings change.
    route: String,
    /// A model that answers in about a second: a reachable ollama, or the API.
    fast: bool,
    /// Why there is no fast model, as a verdict.
    why: &'static str,
    checked: std::time::Instant,
    /// After a failure, the pass is skipped until then.
    down_until: Option<std::time::Instant>,
}

static GATE: Mutex<Option<GateState>> = Mutex::new(None);
static GATE_REFRESHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How long a gate finding is trusted before it is checked again in the background.
const GATE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// How long the pass is skipped after the model failed or ran out of a real
/// budget (`AMUX_DICTATION_MODEL_RETRY_S`, default 300).
fn model_retry_after() -> std::time::Duration {
    std::time::Duration::from_secs(std::env::var("AMUX_DICTATION_MODEL_RETRY_S").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(300))
}

/// The smallest budget worth spending on the helper CLI, which boots a process
/// per call (measured 12 to 45 s under load, lookup.rs AMUX-3301)
/// (`AMUX_DICTATION_CLI_MIN_BUDGET_S`, default 8: /api/dictate's own budget,
/// so its takes keep today's behaviour).
fn cli_min_budget() -> std::time::Duration {
    std::time::Duration::from_secs(std::env::var("AMUX_DICTATION_CLI_MIN_BUDGET_S").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(8))
}

/// One look at the route: for ollama, a TCP connect to its port within 200 ms.
async fn probe_gate() -> (String, bool, &'static str) {
    match super::lookup::helper_route() {
        super::lookup::HelperRoute::Api { model } => (format!("api:{model}"), true, ""),
        super::lookup::HelperRoute::Cli { model } => (format!("cli:{model}"), false, "dictation_format_cli_only"),
        super::lookup::HelperRoute::Ollama { model, url } => {
            let addr = url.split("://").nth(1).unwrap_or(&url).split('/').next().unwrap_or("").to_string();
            let up = matches!(
                tokio::time::timeout(std::time::Duration::from_millis(200), tokio::net::TcpStream::connect(addr.as_str())).await,
                Ok(Ok(_))
            );
            // helper_answer falls back to the CLI when ollama does not answer.
            (format!("ollama:{model}"), up, if up { "" } else { "dictation_format_ollama_unreachable" })
        }
    }
}

fn store_gate(route: String, fast: bool, why: &'static str) {
    let mut g = GATE.lock().unwrap_or_else(|p| p.into_inner());
    let changed = g.as_ref().map(|o| o.route != route || o.fast != fast).unwrap_or(true);
    let down_until = g.as_ref().filter(|o| o.route == route).and_then(|o| o.down_until);
    *g = Some(GateState { route: route.clone(), fast, why, checked: std::time::Instant::now(), down_until });
    if changed {
        tracing::info!(route = %route, fast, why, measured = true, n_considered = 1, verdict = "dictation_model_gate_checked",
            "[dictation] the formatting model's route was checked; a take skips the model when it cannot answer in its budget");
    }
}

/// May the model's pass run within `budget`? Err carries the verdict that
/// skipped it. Reads the cached finding; a stale one is used while a
/// background check refreshes it, so only the very first take waits (at most
/// 200 ms, and only for ollama).
pub(crate) async fn model_gate(budget: std::time::Duration) -> Result<(), &'static str> {
    let cached = GATE.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let g = match cached {
        Some(g) => {
            if g.checked.elapsed() > GATE_TTL && !GATE_REFRESHING.swap(true, std::sync::atomic::Ordering::SeqCst) {
                tokio::spawn(async {
                    let (route, fast, why) = probe_gate().await;
                    store_gate(route, fast, why);
                    GATE_REFRESHING.store(false, std::sync::atomic::Ordering::SeqCst);
                });
            }
            g
        }
        None => {
            let (route, fast, why) = probe_gate().await;
            store_gate(route, fast, why);
            match GATE.lock().unwrap_or_else(|p| p.into_inner()).clone() {
                Some(g) => g,
                None => return Err("dictation_format_no_model"),
            }
        }
    };
    if g.down_until.is_some_and(|t| std::time::Instant::now() < t) {
        return Err("dictation_format_model_recently_failed");
    }
    if g.fast || budget >= cli_min_budget() {
        return Ok(());
    }
    Err(g.why)
}

/// Record how a pass that ran went. A failure, or running out of a budget of
/// two seconds or more, skips the model for `model_retry_after`; a success
/// clears that. A short budget running out says nothing about the model.
pub(crate) fn model_outcome(verdict: &str, budget: std::time::Duration) {
    let failed = verdict == "dictation_format_helper_failed"
        || (verdict == "dictation_format_helper_slow" && budget >= std::time::Duration::from_secs(2));
    let ok = verdict == "dictation_formatted_by_helper" || verdict == "dictation_format_rejected";
    if !failed && !ok {
        return;
    }
    let mut g = GATE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(st) = g.as_mut() {
        if failed {
            let wait = model_retry_after();
            st.down_until = Some(std::time::Instant::now() + wait);
            tracing::warn!(route = %st.route, outcome = verdict, retry_s = wait.as_secs(), measured = true, n_considered = 1,
                verdict = "dictation_model_paused", "[dictation] the formatting model failed; takes use the rules until the retry time");
        } else {
            st.down_until = None;
        }
    }
}

#[cfg(test)]
pub(crate) fn set_gate_for_test(fast: bool, why: &'static str) {
    *GATE.lock().unwrap_or_else(|p| p.into_inner()) =
        Some(GateState { route: "test".into(), fast, why, checked: std::time::Instant::now(), down_until: None });
}

/// The whole cleanup of a take's words (already through the dictionary):
/// rules, then the meta-task model within `budget` when `when` and the model
/// gate allow it, then masking and snippets. The model's pass is skipped
/// under `min_words`.
pub(crate) async fn clean(
    text: &str,
    s: &DictSettings,
    ctx: &TargetContext,
    budget: std::time::Duration,
    min_words: usize,
    when: ModelWhen,
) -> Cleaned {
    let ruled = before_model(text, &s.formatting);
    let pass = if when == ModelWhen::Never {
        Err("dictation_format_done_by_engine")
    } else if when == ModelWhen::IfUseful && !model_can_change(&s.formatting, ctx) {
        Err("dictation_format_not_needed")
    } else {
        super::dictation::format_with_helper_ctx(&ruled, s, ctx, budget, min_words).await
    };
    let (model_text, model, verdict) = match pass {
        Ok(t) => (t, true, "dictation_clean_model"),
        Err(v) => (ruled, false, v),
    };
    let (text, snippets) = after_model(&model_text, s);
    if snippets > 0 {
        tracing::info!(snippets, measured = true, n_considered = s.snippets.len(), verdict = "dictation_snippet_expanded",
            "[dictation] a voice snippet was expanded");
    }
    Cleaned { text, model, verdict, snippets }
}

// ---- POST /api/dictation/clean ----------------------------------------------------

fn bad(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

pub(crate) async fn clean_handler(State(state): State<AppState>, body: axum::body::Bytes) -> Response {
    if body.len() > 64 * 1024 {
        return bad(StatusCode::PAYLOAD_TOO_LARGE, "request is over 64 KB");
    }
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
    };
    let raw = req.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if raw.is_empty() {
        return bad(StatusCode::BAD_REQUEST, "text required");
    }
    if raw.chars().count() > 20_000 {
        return bad(StatusCode::PAYLOAD_TOO_LARGE, "text is over 20000 characters");
    }
    let budget_ms = req.get("budget_ms").and_then(Value::as_u64).unwrap_or(2500).clamp(0, 10_000);
    let sent: TargetContext = req.get("context").cloned().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
    let t0 = std::time::Instant::now();
    let store = state.store.clone();
    let raw_c = raw.clone();
    let read = tokio::task::spawn_blocking(move || -> anyhow::Result<(DictSettings, String)> {
        let conn = store.read()?;
        let s = read_settings(&conn);
        let fixed = correct_words(&raw_c, &dict_rows(&conn), &dn_targets(&conn));
        Ok((s, fixed))
    })
    .await;
    let (settings, fixed) = match read {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return internal(e),
        Err(e) => return internal(e),
    };
    let ctx = sent.allowed(&settings.context_kinds);
    let dropped: Vec<&str> = sent.kinds().into_iter().filter(|k| !ctx.kinds().contains(k)).collect();
    let out = clean(&fixed, &settings, &ctx, std::time::Duration::from_millis(budget_ms), 3, ModelWhen::IfUseful).await;
    let ms = t0.elapsed().as_millis() as u64;
    tracing::info!(ms, budget_ms, words = raw.split_whitespace().count(), model = out.model, snippets = out.snippets,
        context = %ctx.summary(), context_dropped = %dropped.join(","), outcome = out.verdict,
        measured = true, n_considered = 1, verdict = "dictation_cleaned",
        "[dictation] a take was cleaned for pasting");
    Json(json!({
        "text": out.text,
        "raw": raw,
        "changed": out.text != raw,
        "model": out.model,
        "verdict": out.verdict,
        "ms": ms,
        "snippets": out.snippets,
        "context_used": ctx.kinds(),
        "context_dropped": dropped,
        "measured": true,
    }))
    .into_response()
}

// ---- dictionary export / import -----------------------------------------------------

/// GET /api/dictation/dict/export — the dictionary, snippets and never-learn
/// list as one JSON file.
pub(crate) async fn export_dict(State(state): State<AppState>) -> Response {
    let store = state.store.clone();
    let read = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let conn = store.read()?;
        let mut st = conn.prepare("SELECT word, correct FROM dictation_dict ORDER BY created, id")?;
        let rows: Vec<Value> = st
            .query_map([], |r| Ok(json!({ "word": r.get::<_, String>(0)?, "correct": r.get::<_, String>(1)? })))?
            .collect::<Result<_, _>>()?;
        let s = read_settings(&conn);
        Ok(json!({
            "kind": "amux-dictation",
            "version": 1,
            "exported_at": chrono::Utc::now().to_rfc3339(),
            "dictionary": rows,
            "snippets": s.snippets,
            "never_learn": s.never_learn,
        }))
    })
    .await;
    match read {
        Ok(Ok(v)) => {
            tracing::info!(words = v["dictionary"].as_array().map(|a| a.len()).unwrap_or(0), measured = true, n_considered = 1,
                verdict = "dictation_dict_exported", "[dictation] dictionary exported");
            (
                [(axum::http::header::CONTENT_DISPOSITION, "attachment; filename=\"amux-dictionary.json\"")],
                Json(v),
            )
                .into_response()
        }
        Ok(Err(e)) => internal(e),
        Err(e) => internal(e),
    }
}

const IMPORT_MAX_ROWS: usize = 5000;

/// What an import wrote (added, already there, the settings stored), or why it stored nothing.
type ImportSlot = Arc<Mutex<Option<Result<(usize, usize, DictSettings), String>>>>;

/// POST /api/dictation/dict/import — an export file (or a bare list of
/// `{word, correct}`), merged in: words already there are skipped, a snippet
/// with the same trigger is replaced, never-learn entries are added.
pub(crate) async fn import_dict(State(state): State<AppState>, body: axum::body::Bytes) -> Response {
    if body.len() > 4 * 1024 * 1024 {
        return bad(StatusCode::PAYLOAD_TOO_LARGE, "file is over 4 MB");
    }
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(StatusCode::BAD_REQUEST, format!("not a dictionary file: {e}")),
    };
    let (rows, snippets, never) = match &v {
        Value::Array(a) => (a.clone(), Vec::new(), Vec::new()),
        Value::Object(o) => (
            o.get("dictionary").and_then(Value::as_array).cloned().unwrap_or_default(),
            o.get("snippets").and_then(Value::as_array).cloned().unwrap_or_default(),
            o.get("never_learn").and_then(Value::as_array).cloned().unwrap_or_default(),
        ),
        _ => return bad(StatusCode::BAD_REQUEST, "not a dictionary file"),
    };
    if rows.len() > IMPORT_MAX_ROWS {
        return bad(StatusCode::PAYLOAD_TOO_LARGE, format!("at most {IMPORT_MAX_ROWS} words per import"));
    }
    let words: Vec<(String, String)> = rows
        .iter()
        .filter_map(|r| {
            let w: String = r.get("word").and_then(Value::as_str)?.trim().chars().take(120).collect();
            let c: String = r.get("correct").and_then(Value::as_str).unwrap_or("").trim().chars().take(120).collect();
            (!w.is_empty()).then_some((w, c))
        })
        .collect();
    let snippets: Vec<Snippet> = snippets.into_iter().filter_map(|s| serde_json::from_value(s).ok()).collect();
    let never: Vec<String> = never.iter().filter_map(|n| n.as_str().map(str::to_string)).collect();
    let result: ImportSlot = Arc::new(Mutex::new(None));
    let slot = result.clone();
    let write = state
        .store
        .write_async(move |conn| {
            // The settings half is checked first, so a bad file changes nothing.
            let mut s = read_settings(conn);
            for sn in snippets {
                let key = trigger_words(&sn.trigger).join(" ");
                s.snippets.retain(|x| trigger_words(&x.trigger).join(" ") != key);
                s.snippets.push(sn);
            }
            s.never_learn.extend(never);
            if let Err(e) = normalize_settings(&mut s) {
                *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(Err(e));
                return Ok(WriteOutcome { applied: false, events: vec![] });
            }
            let mut added = 0usize;
            for (w, c) in &words {
                added += conn.execute(
                    "INSERT OR IGNORE INTO dictation_dict (word, correct, created) VALUES (?1,?2,?3)",
                    rusqlite::params![w, c, chrono::Utc::now().timestamp()],
                )?;
            }
            let stored = serde_json::to_string(&s).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            conn.execute(
                "INSERT INTO prefs (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
                rusqlite::params![SETTINGS_KEY, stored],
            )?;
            let mut events = vec![PendingEvent {
                entity_type: EntityType::Other("pref".into()),
                entity_id: SETTINGS_KEY.into(),
                mutation: MutationKind::Updated,
                payload: None,
            }];
            *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(Ok((added, words.len() - added, s)));
            if added > 0 {
                events.push(PendingEvent {
                    entity_type: EntityType::Other("dictation_dict".into()),
                    entity_id: "import".into(),
                    mutation: MutationKind::Created,
                    payload: None,
                });
            }
            Ok(WriteOutcome { applied: true, events })
        })
        .await;
    let outcome = result.lock().unwrap_or_else(|p| p.into_inner()).take();
    match (write, outcome) {
        (_, Some(Err(e))) => bad(StatusCode::BAD_REQUEST, e),
        (Ok(_), Some(Ok((added, already, s)))) => {
            tracing::info!(added, already, snippets = s.snippets.len(), never_learn = s.never_learn.len(), measured = true,
                n_considered = added + already, verdict = "dictation_dict_imported", "[dictation] dictionary imported");
            Json(json!({ "ok": true, "added": added, "already": already, "snippets": s.snippets.len(), "never_learn": s.never_learn.len() }))
                .into_response()
        }
        (Err(e), _) => internal(e),
        (Ok(_), None) => internal("import wrote nothing"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fillers_go_and_the_sentence_keeps_its_capital() {
        assert_eq!(strip_fillers("Um, so the page is live."), "So the page is live.");
        assert_eq!(strip_fillers("The page, uh, is live. Uhm we ship."), "The page, is live. We ship.");
        assert_eq!(strip_fillers("I said um."), "I said.");
        // Words that only contain the letters stay.
        assert_eq!(strip_fillers("Umbrella and hummus, err no."), "Umbrella and hummus, err no.");
    }

    #[test]
    fn scratch_that_takes_back_one_sentence() {
        assert_eq!(scratch_that("Hi Sam. Send it Tuesday. Scratch that. Send it Wednesday."), "Hi Sam. Send it Wednesday.");
        assert_eq!(scratch_that("Send it Tuesday, scratch that, send it Wednesday."), "Send it Wednesday.");
        assert_eq!(scratch_that("One. Two. Strike that. Three. Scratch that."), "One.");
        // Words, not a command; and a take is never emptied.
        assert_eq!(scratch_that("Please scratch that itch."), "Please scratch that itch.");
        assert_eq!(scratch_that("Never mind. Scratch that."), "Never mind. Scratch that.");
    }

    #[test]
    fn spoken_punctuation_becomes_marks() {
        assert_eq!(spoken_punctuation("hello comma how are you question mark"), "hello, how are you?");
        assert_eq!(spoken_punctuation("Done period. next new line second"), "Done. Next\nSecond");
        assert_eq!(spoken_punctuation("no marks here"), "no marks here");
    }

    #[test]
    fn profanity_is_masked() {
        assert_eq!(mask_profanity("This is Shit, damn it."), "This is S***, d*** it.");
        assert_eq!(mask_profanity("Dickens and shitake"), "Dickens and shitake");
    }

    #[test]
    fn snippets_match_whatever_punctuation_the_recognizer_added() {
        let s = vec![
            Snippet { trigger: "my signature".into(), text: "Ethan\nmixpeek.com".into() },
            Snippet { trigger: "booking link".into(), text: "https://mixpeek.com/demo".into() },
            Snippet { trigger: "booking".into(), text: "SHORTER".into() },
        ];
        assert_eq!(apply_snippets("Thanks. My signature.", &s), ("Thanks. Ethan\nmixpeek.com".into(), 1));
        assert_eq!(apply_snippets("Here is the Booking-link, see you", &s).0, "Here is the https://mixpeek.com/demo see you");
        assert_eq!(apply_snippets("no trigger here", &s), ("no trigger here".into(), 0));
        assert_eq!(apply_snippets("signature only", &s).1, 0);
    }

    #[test]
    fn everyday_words_and_never_learn() {
        assert!(is_everyday("the"));
        assert!(is_everyday("thank you"));
        assert!(!is_everyday("Will"), "a capital may be a name");
        assert!(!is_everyday("mixpeek"));
        assert!(on_never_learn(&["Pie  Torch".into()], &["pie torch"]));
        assert!(!on_never_learn(&["x".into()], &["", "y"]));
    }

    #[test]
    fn context_switches_drop_what_is_off_and_cap_the_rest() {
        let c = TargetContext {
            app: "Slack".into(),
            window_title: "#launch".into(),
            url: "https://x.test/a?token=SECRET#frag".into(),
            before: "b".repeat(20_000),
            after: "a".repeat(20_000),
            selection: "sel".into(),
            ..Default::default()
        };
        let off = c.allowed(&ContextKinds::default());
        assert_eq!(off.kinds(), vec!["app", "window_title"]);
        assert!(off.before.is_empty() && off.url.is_empty() && off.selection.is_empty());
        let all = ContextKinds { document: true, url: true, surrounding: true, selection: true, ..Default::default() };
        let on = c.allowed(&all);
        assert_eq!(on.url, "https://x.test/a");
        assert!(on.bytes() <= CONTEXT_MAX_BYTES);
        let summary = on.summary();
        assert!(!summary.contains("bbbb") && !summary.contains("Slack"), "the log carries lengths and a hash only");
        assert!(on.prompt_block().contains("App: Slack"));
    }

    #[test]
    fn language_codes() {
        for ok in ["auto", "en", "pt-BR", "yue"] {
            assert!(valid_language(ok), "{ok}");
        }
        for bad in ["EN", "english", "en-", "e", "en-US-x"] {
            assert!(!valid_language(bad), "{bad}");
        }
        assert_eq!(engine_language("pt-BR").as_deref(), Some("pt"));
        assert_eq!(engine_language("auto"), None);
    }

    #[test]
    fn a_partial_put_keeps_the_fields_it_did_not_name() {
        let cur = DictSettings {
            snippets: vec![Snippet { trigger: "sig".into(), text: "Ethan".into() }],
            formatting: Formatting { profanity: true, ..Default::default() },
            ..Default::default()
        };
        let merged = merge_settings(&cur, &json!({ "workers": false, "formatting": { "numerals": true } })).unwrap();
        assert!(!merged.workers);
        assert_eq!(merged.snippets.len(), 1);
        assert!(merged.formatting.numerals && merged.formatting.profanity && merged.formatting.filler_words);
    }

    #[test]
    fn settings_are_checked() {
        let mut s = DictSettings {
            snippets: vec![Snippet { trigger: " My  Sig ".into(), text: " x ".into() }, Snippet::default()],
            never_learn: vec!["Foo".into(), "foo".into(), " ".into()],
            ..Default::default()
        };
        normalize_settings(&mut s).unwrap();
        assert_eq!(s.snippets, vec![Snippet { trigger: "My Sig".into(), text: "x".into() }]);
        assert_eq!(s.never_learn, vec!["Foo".to_string()]);
        s.final_pass = "sometimes".into();
        assert!(normalize_settings(&mut s).is_err());
        let mut d = DictSettings {
            snippets: vec![Snippet { trigger: "a b".into(), text: "1".into() }, Snippet { trigger: "A, b".into(), text: "2".into() }],
            ..Default::default()
        };
        assert!(normalize_settings(&mut d).is_err(), "two triggers that match the same words");
    }

    fn p50(mut v: Vec<std::time::Duration>) -> std::time::Duration {
        v.sort();
        v[v.len() / 2]
    }

    /// The model gate and the IfUseful rule, in one test because both read
    /// process-wide state (the gate's cache and the test model's delay).
    #[tokio::test]
    async fn a_rules_only_clean_returns_at_once_and_the_model_runs_only_when_it_can_help() {
        use super::super::dictation::TEST_HELPER_DELAY;
        let _guard = super::super::dictation::tests::ENGINE_LOCK.lock().await;
        let set_delay = |d: Option<std::time::Duration>| *TEST_HELPER_DELAY.lock().unwrap_or_else(|p| p.into_inner()) = d;
        let s = DictSettings {
            snippets: vec![Snippet { trigger: "my sig".into(), text: "Ethan".into() }],
            ..Default::default()
        };
        let take = "um so this take has enough words to reach the model and ends with my sig";
        let budget = std::time::Duration::from_millis(2500);
        // A fast model that would take a second: a rules-only take must not wait for it.
        set_gate_for_test(true, "");
        set_delay(Some(std::time::Duration::from_millis(1000)));
        let mut times = Vec::new();
        for _ in 0..50 {
            let t0 = std::time::Instant::now();
            let out = clean(take, &s, &TargetContext::default(), budget, 3, ModelWhen::IfUseful).await;
            times.push(t0.elapsed());
            assert!(!out.model);
            assert_eq!(out.verdict, "dictation_format_not_needed");
            assert!(out.text.ends_with("Ethan"), "{}", out.text);
        }
        let rules_p50 = p50(times.clone());
        let worst = times.iter().max().copied().unwrap_or_default();
        eprintln!("rules-only clean: p50 {:?}, max {:?} over {} takes", rules_p50, worst, times.len());
        assert!(worst < std::time::Duration::from_millis(100), "a rules-only clean took {worst:?}");

        // Context arrived: the model runs (here answering in 5 ms).
        set_delay(Some(std::time::Duration::from_millis(5)));
        let ctx = TargetContext { app: "Slack".into(), ..Default::default() };
        let mut times = Vec::new();
        for _ in 0..20 {
            let t0 = std::time::Instant::now();
            let out = clean(take, &s, &ctx, budget, 3, ModelWhen::IfUseful).await;
            times.push(t0.elapsed());
            assert!(out.model, "{}", out.verdict);
        }
        eprintln!("model clean with a 5 ms stand-in model: p50 {:?}", p50(times));
        // Numerals need the model too.
        let num = DictSettings { formatting: Formatting { numerals: true, ..Default::default() }, ..Default::default() };
        assert!(clean(take, &num, &TargetContext::default(), budget, 3, ModelWhen::IfUseful).await.model);

        // Only the CLI: it cannot answer in 2.5 s, so the take skips it at once.
        set_gate_for_test(false, "dictation_format_cli_only");
        set_delay(Some(std::time::Duration::from_millis(1000)));
        let t0 = std::time::Instant::now();
        let out = clean(take, &s, &ctx, budget, 3, ModelWhen::IfUseful).await;
        assert_eq!(out.verdict, "dictation_format_cli_only");
        assert!(t0.elapsed() < std::time::Duration::from_millis(100), "{:?}", t0.elapsed());

        // A model that ran out of a real budget is paused, then skipped at once.
        set_gate_for_test(true, "");
        set_delay(Some(std::time::Duration::from_millis(3000)));
        let out = clean(take, &s, &ctx, std::time::Duration::from_millis(2000), 3, ModelWhen::IfUseful).await;
        assert_eq!(out.verdict, "dictation_format_helper_slow");
        let t0 = std::time::Instant::now();
        let out = clean(take, &s, &ctx, budget, 3, ModelWhen::IfUseful).await;
        assert_eq!(out.verdict, "dictation_format_model_recently_failed");
        assert!(t0.elapsed() < std::time::Duration::from_millis(100));

        set_delay(None);
        *GATE.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}
