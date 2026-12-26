//! Gmail REST integration (RR-0088), ported from the Python server's
//! `_gmail_*` helpers — same token files, same request shapes, same response
//! fields, so the two servers are interchangeable against one
//! `~/.amux/gmail-tokens/` directory.
//!
//! Ported flows:
//! - token refresh: `POST https://oauth2.googleapis.com/token` with the
//!   stored refresh token; the refreshed access token is written back to the
//!   token file in Python's exact JSON shape.
//! - send: `users/messages/send` with a base64url-encoded RFC822
//!   multipart/alternative message (text + HTML + the account's real Gmail
//!   send-as signature, fetched from `users/settings/sendAs`).
//! - reply: the EXACT `_gmail_reply_send` header logic — In-Reply-To /
//!   References chaining, account-local threadId only when the message
//!   lives in the sending account, external-recipient resolution that can
//!   never email ourselves without `allow_self`. The Python docstrings warn
//!   that a naive reply sends BLANK emails; this port never touches
//!   AppleScript, so that failure class is structurally absent — but the
//!   recipient/threading derivation is kept byte-comparable.
//! - inbox/search: `users/messages/list` + per-message metadata gets, with
//!   the authoritative `after:`/`newer_than:` date filters (AMUX-1886) and
//!   the `truncated` marker so a caller can tell a real 0 from a capped
//!   scan.
//!
//! NO credential values live in this file or its tests. Tokens come from
//! `<home>/gmail-tokens/<email>.json` at runtime; tests use temp dirs with
//! synthetic placeholder strings.
//!
//! All HTTP goes through the [`HttpTransport`] trait so tests mock the wire
//! and never touch the network.

use super::{google_grant, oauth_store};
use async_trait::async_trait;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

pub const GMAIL_BASE: &str = "https://gmail.googleapis.com/gmail/v1/users/me";
pub const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";

/// Python's own-domain exemption list (`_gmail_reply_send` / the new-thread
/// guard), ported verbatim.
pub const OUR_DOMAINS: [&str; 4] = [
    "mixpeek.com",
    "trymixpeek.com",
    "joinmixpeek.com",
    "getmixpeek.com",
];

// ---------------------------------------------------------------------------
// base64 (std + urlsafe) — implemented here because the workspace forbids new
// deps; ~40 lines beats pulling a crate for two alphabets.
// ---------------------------------------------------------------------------

const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn b64_encode(data: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(alphabet[(n >> 18) as usize & 63] as char);
        out.push(alphabet[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(alphabet[(n >> 6) as usize & 63] as char);
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(alphabet[n as usize & 63] as char);
        } else if pad {
            out.push('=');
        }
    }
    out
}

/// Python `base64.urlsafe_b64encode` (keeps padding) — the shape Gmail's
/// `raw` field expects.
pub fn base64url(data: &[u8]) -> String {
    b64_encode(data, B64_URL, true)
}

/// `secrets.token_urlsafe`-style: urlsafe, padding stripped.
pub fn base64url_nopad(data: &[u8]) -> String {
    b64_encode(data, B64_URL, false)
}

/// Standard base64 with padding (MIME body encoding).
pub fn base64_std(data: &[u8]) -> String {
    b64_encode(data, B64_STD, true)
}

/// Decode urlsafe base64 (padding optional). Used by tests to open the
/// `raw` payload and by future message-body reads.
pub fn base64url_decode(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' | b'\r' | b'\n' => continue,
            _ => return Err(format!("invalid base64 byte {c}")),
        };
        buf = (buf << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Ok(out)
}

/// Wrap a base64 body at 76 chars (RFC 2045) with CRLF line ends.
fn wrap76(s: &str) -> String {
    s.as_bytes()
        .chunks(76)
        .map(|c| std::str::from_utf8(c).expect("base64 is ascii"))
        .collect::<Vec<_>>()
        .join("\r\n")
}

// ---------------------------------------------------------------------------
// Small ports of Python stdlib behavior the flows depend on
// ---------------------------------------------------------------------------

/// Python `html.escape(s)` with quote=True (the default used by
/// `_gmail_compose_send`).
pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// Python `_sig_html_to_text`: best-effort plain-text rendering of an HTML
/// signature — keeps line breaks, drops tags/images.
pub fn sig_html_to_text(sig_html: &str) -> String {
    if sig_html.is_empty() {
        return String::new();
    }
    // `<br` PLUS ANY ATTRIBUTES (owner, 2026-08-24: "formatting wasn't
    // retained"). This was `<\s*br\s*/?>`, which matches `<br>` and `<br/>` and
    // NOT `<br style="...">` — and Gmail's signature editor puts an inline style
    // on every single break. Unmatched, they fell through to the generic
    // `<[^>]+>` stripper below and were DELETED, so every line break in a real
    // signature silently vanished.
    //
    // What the recipient saw, from the wingtip reply of that evening, read back
    // off the SENT message rather than reasoned about:
    //
    //   Alex Owner
    //   Founder & CEO @ Mixpeek LinkedInSchedule time with me
    //   915 Broadway, Suite 1200
    //
    // Two link labels concatenated into `LinkedInSchedule` because the break
    // between them was dropped. `\b` after `br` so `<brother>` is still not a
    // break.
    //
    // Only the text/plain alternative was affected. The HTML alternative
    // carries the signature HTML verbatim and was correct throughout, which is
    // exactly why this survived: whoever checked in Gmail saw the HTML part and
    // it looked fine.
    let br = regex::Regex::new(r"(?i)<\s*br\b[^>]*>").expect("static regex");
    let blocks = regex::Regex::new(r"(?i)</\s*(p|div|tr|table|h[1-6])\s*>").expect("static regex");
    let tags = regex::Regex::new(r"<[^>]+>").expect("static regex");
    let trail_ws = regex::Regex::new(r"[ \t]+\n").expect("static regex");
    let many_nl = regex::Regex::new(r"\n{3,}").expect("static regex");
    let mut t = br.replace_all(sig_html, "\n").into_owned();
    t = blocks.replace_all(&t, "\n").into_owned();
    t = tags.replace_all(&t, "").into_owned();
    t = html_unescape(&t);
    t = trail_ws.replace_all(&t, "\n").into_owned();
    t = many_nl.replace_all(&t, "\n\n").into_owned();
    let out = t.trim().to_string();
    // MAKE THE NEXT ONE SELF-ANNOUNCING. This bug shipped in the text/plain
    // alternative of every email for as long as the signature had styled breaks,
    // and nothing anywhere could have reported it: the HTML alternative was
    // correct, so the send looked right to anyone who checked in Gmail.
    //
    // The condition cannot false-positive. A signature with no `<br` at all is
    // legitimately one line and does not fire; one that HAS breaks and produced
    // zero newlines has lost every one of them, which is never correct.
    if !out.is_empty() && !out.contains('\n') && sig_html.to_ascii_lowercase().contains("<br") {
        tracing::warn!(
            html_len = sig_html.len(),
            text_len = out.len(),
            "email signature: HTML has <br> breaks but the plain-text rendering has NO line \
             breaks — the text/plain alternative is collapsing the signature onto one line \
             (this is how `LinkedInSchedule time with me` reached a customer on 2026-08-24)"
        );
    }
    out
}

/// The handful of entities `html.unescape` sees in real signatures.
fn html_unescape(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// Python `email.utils.getaddresses` — enough of it for real From/To/Cc
/// headers: quoted display names may contain commas; the address is the
/// `<...>` payload when present, else the bare token.
pub fn parse_addresses(hdr: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut in_angle = false;
    for ch in hdr.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(ch);
            }
            '<' if !in_quotes => {
                in_angle = true;
                cur.push(ch);
            }
            '>' if !in_quotes => {
                in_angle = false;
                cur.push(ch);
            }
            ',' if !in_quotes && !in_angle => {
                push_addr(&mut out, &cur);
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    push_addr(&mut out, &cur);
    out
}

fn push_addr(out: &mut Vec<String>, token: &str) {
    let t = token.trim();
    if t.is_empty() {
        return;
    }
    let addr = match (t.rfind('<'), t.rfind('>')) {
        (Some(a), Some(b)) if b > a => &t[a + 1..b],
        _ => t,
    };
    let addr = addr.trim();
    if !addr.is_empty() {
        out.push(addr.to_string());
    }
}

/// Percent-encode a query-string value (RFC 3986 unreserved set kept).
/// A Gmail API error worth one more try: a 5xx, a 429, or a dropped
/// connection. A 4xx other than 429 is an answer, not an outage.
fn gmail_error_is_transient(e: &str) -> bool {
    let l = e.to_ascii_lowercase();
    ["gmail api 5", "gmail api 429", "timed out", "timeout", "error sending request", "connection", "reset by peer", "broken pipe"]
        .iter()
        .any(|m| l.contains(m))
}

pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// A header value on one line: every control character (CR and LF above all)
/// becomes a space. A value with a line break in it would end the header and
/// start a new one, so a caller who sets a subject or a recipient could add
/// Bcc: or any other header to the message.
pub fn one_line(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// RFC 2047 encoded-word for non-ASCII header values (what Python's email
/// lib does implicitly for Subject etc.). ASCII passes through verbatim.
pub fn encode_header_value(s: &str) -> String {
    let s = &one_line(s);
    if s.is_ascii() {
        s.to_string()
    } else {
        format!("=?utf-8?b?{}?=", base64_std(s.as_bytes()))
    }
}

/// The From header value: `"Display Name" <addr>`, or the bare address when
/// there is no name. A non-ASCII name becomes an RFC 2047 encoded-word.
pub fn format_from(display: &str, addr: &str) -> String {
    let name: String = display
        .chars()
        .filter(|c| *c != '\r' && *c != '\n')
        .collect();
    let name = name.trim();
    if name.is_empty() {
        return addr.to_string();
    }
    if name.is_ascii() {
        let quoted = name.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{quoted}\" <{addr}>")
    } else {
        format!("{} <{addr}>", encode_header_value(name))
    }
}

/// The display name in a From header value, when its address is `account`:
/// `"Alex Owner" <owner@mixpeek.com>` gives `Alex Owner`. None for
/// a bare address, another address, or an RFC 2047 encoded name.
pub fn display_name_of(from: &str, account: &str) -> Option<String> {
    let (name, rest) = from.rsplit_once('<')?;
    let addr = rest.split('>').next()?.trim();
    if !addr.eq_ignore_ascii_case(account) {
        return None;
    }
    let name = name.trim();
    let name = name
        .strip_prefix('"')
        .and_then(|n| n.strip_suffix('"'))
        .map(|n| n.replace("\\\"", "\"").replace("\\\\", "\\"))
        .unwrap_or_else(|| name.to_string());
    let name = name.trim();
    if name.is_empty() || name.contains("=?") {
        return None;
    }
    Some(name.to_string())
}

// ---------------------------------------------------------------------------
// RFC822 assembly (Python `_gmail_compose_send`'s MIME construction)
// ---------------------------------------------------------------------------

/// Everything needed to assemble one outgoing message. `boundary` is
/// injected so tests pin the full RFC822 output.
/// One file attachment (AMUX-3357). `data` is the raw bytes; `build_rfc822`
/// base64-encodes it into a multipart/mixed part.
#[derive(Clone, Debug)]
pub struct Attachment {
    pub filename: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

pub struct MimeSpec<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub cc: &'a str,
    pub subject: &'a str,
    pub in_reply_to: &'a str,
    pub references: &'a str,
    pub plain: &'a str,
    pub html: &'a str,
    pub boundary: &'a str,
    /// File attachments (AMUX-3357). Empty = the classic multipart/alternative
    /// message, byte-for-byte as before; non-empty wraps that body in a
    /// multipart/mixed with one base64 part per file.
    pub attachments: &'a [Attachment],
    /// Extra top-level headers (name, value), such as List-Unsubscribe on a
    /// cold email from the CRM's sending pool. A name or value with CR or LF
    /// is dropped, so no caller can inject a header.
    pub extra_headers: &'a [(String, String)],
}

/// A header-safe filename: no quotes or CR/LF that could break the
/// Content-Disposition line.
fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| *c != '"' && *c != '\r' && *c != '\n')
        .collect();
    let base = cleaned
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&cleaned)
        .trim();
    if base.is_empty() {
        "attachment".to_string()
    } else {
        base.to_string()
    }
}

/// Build the RFC822 message (CRLF line ends, base64 parts). With no attachments
/// this is a multipart/alternative (text+html), unchanged. With attachments the
/// alternative body becomes the first sub-part of a multipart/mixed container,
/// followed by one base64 attachment part each (AMUX-3357). Threading headers
/// appear iff `in_reply_to` is non-empty; References defaults to In-Reply-To.
pub fn build_rfc822(spec: &MimeSpec) -> String {
    let has_att = !spec.attachments.is_empty();
    let inner = spec.boundary;
    let outer = format!("{}_mix", spec.boundary);
    let mut lines: Vec<String> = vec!["MIME-Version: 1.0".into()];
    if has_att {
        lines.push(format!(
            "Content-Type: multipart/mixed; boundary=\"{outer}\""
        ));
    } else {
        lines.push(format!(
            "Content-Type: multipart/alternative; boundary=\"{inner}\""
        ));
    }
    lines.push(format!("To: {}", one_line(spec.to)));
    lines.push(format!("From: {}", one_line(spec.from)));
    lines.push(format!("Subject: {}", encode_header_value(spec.subject)));
    if !spec.cc.is_empty() {
        lines.push(format!("Cc: {}", one_line(spec.cc)));
    }
    if !spec.in_reply_to.is_empty() {
        lines.push(format!("In-Reply-To: {}", one_line(spec.in_reply_to)));
        let refs = if spec.references.is_empty() {
            spec.in_reply_to
        } else {
            spec.references
        };
        lines.push(format!("References: {}", one_line(refs)));
    }
    for (k, v) in spec.extra_headers {
        if !k.is_empty() && !k.contains(['\r', '\n', ':']) && !v.contains(['\r', '\n']) {
            lines.push(format!("{k}: {v}"));
        }
    }
    lines.push(String::new());
    // The multipart/alternative body — a sub-part of the mixed container when
    // there are attachments, otherwise the top-level body.
    if has_att {
        lines.push(format!("--{outer}"));
        lines.push(format!(
            "Content-Type: multipart/alternative; boundary=\"{inner}\""
        ));
        lines.push(String::new());
    }
    for (ctype, body) in [("text/plain", spec.plain), ("text/html", spec.html)] {
        lines.push(format!("--{inner}"));
        lines.push(format!("Content-Type: {ctype}; charset=\"utf-8\""));
        lines.push("MIME-Version: 1.0".into());
        lines.push("Content-Transfer-Encoding: base64".into());
        lines.push(String::new());
        lines.push(wrap76(&base64_std(body.as_bytes())));
    }
    lines.push(format!("--{inner}--"));
    if has_att {
        lines.push(String::new());
        for att in spec.attachments {
            let fname = sanitize_filename(&att.filename);
            let ct = if att.content_type.trim().is_empty() {
                "application/octet-stream"
            } else {
                att.content_type.trim()
            };
            lines.push(format!("--{outer}"));
            lines.push(format!("Content-Type: {ct}; name=\"{fname}\""));
            lines.push("Content-Transfer-Encoding: base64".into());
            lines.push(format!(
                "Content-Disposition: attachment; filename=\"{fname}\""
            ));
            lines.push(String::new());
            lines.push(wrap76(&base64_std(&att.data)));
        }
        lines.push(format!("--{outer}--"));
    }
    lines.push(String::new());
    lines.join("\r\n")
}

/// Python `_gmail_compose_send`'s body derivation: escaped-HTML rendering of
/// the plain body, signature appended to both alternatives. Returns
/// `(plain_full, html_full, signature_included)`.
pub fn compose_bodies(body: &str, sig_html: &str) -> (String, String, bool) {
    // BOTH `<br>` AND `white-space:pre-wrap`, and the combination is the fix
    // (owner, 2026-08-25, with a rendered screenshot).
    //
    // `pre-wrap` ALONE was not enough, and the proof is inside one delivered
    // message. The welcome email to v.reddy@example.com went out with a correct
    // MIME — 11 blank-line breaks in text/plain, `pre-wrap` plus raw newlines in
    // the HTML, both verified by reading the SENT message back. It rendered as a
    // wall of text, breaks lost mid-sentence ("adtech-platform-docs You work in
    // adtech"). In the SAME message the signature rendered correctly, and the
    // signature is built from real `<br>` elements.
    //
    // Same client, same message, two mechanisms: `<br>` survived and
    // `white-space` did not. Mail clients sanitise CSS; they do not strip `<br>`.
    // Structure that depends on a style property is structure the recipient may
    // never see, and nothing in the send path can detect that — the bytes we
    // sent were right, which is exactly why this survived a verification that
    // read them back.
    //
    // NO RAW NEWLINE IS LEFT BEHIND, which is the trap the previous comment was
    // written to avoid. Under `pre-wrap` a `<br>` followed by a literal newline
    // renders as TWO breaks, so converting while also keeping the newline would
    // double every paragraph gap. Converting REPLACES it, so:
    //   - `pre-wrap` honoured  -> `<br>` breaks, nothing doubles
    //   - `pre-wrap` stripped  -> `<br>` breaks anyway
    // The div stays for the one thing `<br>` cannot carry, leading indentation,
    // which degrades to collapsed rather than to lost lines.
    let body_html = html_escape(body).replace('\n', "<br>");
    let mut html_full = format!("<div style=\"white-space:pre-wrap;\">{body_html}</div>");
    if !sig_html.is_empty() {
        html_full.push_str(&format!("<br><br>{sig_html}"));
    }
    let sig_text = sig_html_to_text(sig_html);
    let plain_full = if sig_text.is_empty() {
        body.to_string()
    } else {
        format!("{body}\n\n{sig_text}")
    };
    (plain_full, html_full, !sig_html.is_empty())
}

// ---------------------------------------------------------------------------
// Reply derivation (Python `_gmail_reply_send`, the pure part)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct ReplyPlan {
    pub to: String,
    pub cc: String,
    pub subject: String,
    pub in_reply_to: String,
    pub references: String,
}

/// The caller's own `cc` merged into a reply's computed one (gtm-engine,
/// 2026-10-11: `{"cc":"owner@mixpeek.com"}` on a reply was silently dropped,
/// because the plan always set cc from the thread alone). Order kept, no
/// duplicates (case-insensitive), and nobody already in To is copied again.
pub fn merge_reply_cc(computed: &str, extra: &str, to: &str) -> String {
    let to_lc: Vec<String> = parse_addresses(to)
        .iter()
        .map(|a| a.to_lowercase())
        .collect();
    let mut out: Vec<String> = Vec::new();
    for a in parse_addresses(computed)
        .into_iter()
        .chain(parse_addresses(extra))
    {
        let al = a.to_lowercase();
        if to_lc.contains(&al) || out.iter().any(|o| o.to_lowercase() == al) {
            continue;
        }
        out.push(a);
    }
    out.join(", ")
}

/// Derive recipients + threading headers for a reply, given the original
/// message's headers (LOWERCASE keys). Ported exactly, including:
/// - the reply goes to the EXTERNAL party, never one of our own accounts
///   (the reply-to-self bug fix);
/// - `allow_self` is the sanctioned threading self-test between owned
///   accounts (AMUX-1739 follow-up);
/// - the error string when no recipient survives is Python's, verbatim.
pub fn derive_reply_plan(
    headers: &HashMap<String, String>,
    fallback_msgid: &str,
    account: &str,
    connected: &[String],
    reply_all: bool,
    allow_self: bool,
) -> Result<ReplyPlan, String> {
    let hdr = |k: &str| headers.get(k).map(String::as_str).unwrap_or("");
    let mut orig_msgid = if hdr("message-id").is_empty() {
        fallback_msgid.to_string()
    } else {
        hdr("message-id").to_string()
    };
    if !orig_msgid.starts_with('<') {
        // Python: prepends '<' only (no trailing '>' fixup) — kept identical
        // so both servers send byte-identical headers for the same input.
        orig_msgid = format!("<{orig_msgid}>");
    }
    let subject_raw = hdr("subject");
    let subject = if subject_raw.to_lowercase().starts_with("re:") {
        subject_raw.to_string()
    } else {
        format!("Re: {subject_raw}")
    };

    let connected_lc: Vec<String> = connected
        .iter()
        .map(|a| a.to_lowercase())
        .chain(std::iter::once(account.to_lowercase()))
        .collect();
    let external = |h: &str| -> Vec<String> {
        parse_addresses(h)
            .into_iter()
            .filter(|a| {
                let al = a.to_lowercase();
                !(connected_lc.contains(&al)
                    || OUR_DOMAINS.iter().any(|d| al.ends_with(&format!("@{d}"))))
            })
            .collect()
    };
    let from_ext = external(hdr("from"));
    let to_ext = external(hdr("to"));
    let cc_ext = external(hdr("cc"));

    let (mut to_addr, cc) = if reply_all {
        let mut all_ext: Vec<String> = Vec::new();
        for a in from_ext.iter().chain(&to_ext).chain(&cc_ext) {
            if !all_ext.contains(a) {
                all_ext.push(a.clone());
            }
        }
        (all_ext.join(", "), String::new())
    } else {
        // The party who last spoke (From) if external, else the original
        // recipient(s).
        let pick = if from_ext.is_empty() {
            &to_ext
        } else {
            &from_ext
        };
        (pick.join(", "), String::new())
    };
    if to_addr.is_empty() && allow_self {
        let not_me = |h: &str| -> Vec<String> {
            parse_addresses(h)
                .into_iter()
                .filter(|a| a.to_lowercase() != account.to_lowercase())
                .collect()
        };
        let raw_from = not_me(hdr("from"));
        let raw_to = not_me(hdr("to"));
        to_addr = if raw_from.is_empty() {
            raw_to.join(", ")
        } else {
            raw_from.join(", ")
        };
        // A thread whose only party IS the sending account (owner@ wrote to
        // owner@) left nobody, so the opt-in the refusal recommends could
        // never succeed (amux connector e2e, 2026-10-08). With the explicit
        // opt-in, the self-test replies to the account itself.
        if to_addr.is_empty() {
            to_addr = account.to_string();
        }
    }
    if to_addr.is_empty() {
        // NEVER fall back to emailing ourselves (without explicit allow_self).
        return Err(
            "no external recipient on this thread (would email ourselves) — \
                    pass an explicit 'to' via /api/email/send, or use \
                    {\"allow_self\": true} to run a threading self-test between owned accounts"
                .into(),
        );
    }
    let references = format!("{} {}", hdr("references"), orig_msgid)
        .trim()
        .to_string();
    Ok(ReplyPlan {
        to: to_addr,
        cc,
        subject,
        in_reply_to: orig_msgid,
        references,
    })
}

// ---------------------------------------------------------------------------
// HTTP transport seam
// ---------------------------------------------------------------------------

#[async_trait]
pub trait HttpTransport: Send + Sync {
    async fn get(&self, url: &str, bearer: Option<&str>) -> Result<(u16, Value), String>;
    async fn post_json(
        &self,
        url: &str,
        bearer: Option<&str>,
        body: &Value,
    ) -> Result<(u16, Value), String>;
    async fn post_form(&self, url: &str, form: &[(String, String)])
        -> Result<(u16, Value), String>;
    /// Raw-body POST with a caller-chosen content type, response as TEXT —
    /// the Gmail batch endpoint (AMUX-3520) speaks multipart/mixed in both
    /// directions, which the JSON-shaped verbs above cannot carry. Defaulted
    /// to an ERROR, not a stub success: a transport that never implemented
    /// it (older test mocks) makes the batch path fall back to single
    /// fetches loudly rather than pretend a batch happened.
    async fn post_raw(
        &self,
        _url: &str,
        _bearer: Option<&str>,
        _content_type: &str,
        _body: String,
    ) -> Result<(u16, String), String> {
        Err("post_raw not implemented by this transport".into())
    }
    /// POST JSON, returning ONE named response HEADER alongside status/body —
    /// Mattermost's login endpoint (`api/connectors.rs::mattermost_login`)
    /// returns the session token in a `Token` header, not the body, which
    /// none of the (status, body)-shaped methods above can carry. Defaulted
    /// to an error, not a stub success, matching `post_raw`'s own precedent:
    /// a transport that never implemented it fails the caller loudly rather
    /// than pretending the header was absent from a real response.
    async fn post_json_with_header(
        &self,
        _url: &str,
        _body: &Value,
        _header_name: &str,
    ) -> Result<(u16, Value, Option<String>), String> {
        Err("post_json_with_header not implemented by this transport".into())
    }
    /// Form POST with HTTP Basic client authentication (RFC 6749 2.3.1): X's
    /// confidential-client token endpoint wants the client id and secret in
    /// the Authorization header, which `post_form` cannot carry. Defaulted
    /// to an error like `post_raw`, so a transport that never implemented it
    /// fails the exchange loudly instead of sending an unauthenticated form.
    async fn post_form_basic(
        &self,
        _url: &str,
        _form: &[(String, String)],
        _user: &str,
        _password: &str,
    ) -> Result<(u16, Value), String> {
        Err("post_form_basic not implemented by this transport".into())
    }
    /// POST JSON to a Mixpeek API, which picks the namespace from the
    /// `X-Namespace` header (`integrations/mixpeek.rs`). Defaulted to an error
    /// like `post_raw`, so an older mock fails the caller loudly.
    async fn post_json_ns(
        &self,
        _url: &str,
        _bearer: Option<&str>,
        _namespace: &str,
        _body: &Value,
    ) -> Result<(u16, Value), String> {
        Err("post_json_ns not implemented by this transport".into())
    }
    /// GET bytes, one HTTP range at a time: a photo's or a video's own file.
    async fn get_range(&self, _url: &str, _range: Option<&str>) -> Result<RangeReply, String> {
        Err("get_range not implemented by this transport".into())
    }
}

/// One answer of `get_range`: the headers a player needs, and the bytes as
/// they arrive. Never collected here: a video is gigabytes, and an instance
/// may send all of it whatever range was asked.
#[derive(Debug, Default)]
pub struct RangeReply {
    pub status: u16,
    pub content_type: Option<String>,
    pub content_range: Option<String>,
    pub content_length: Option<String>,
    pub body: axum::body::Body,
}

/// Production transport (reqwest, 30s timeout — the Python side bounds each
/// account at 20s so one wedged token cannot hang the unified inbox).
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new() -> Self {
        Self::with_timeout(std::time::Duration::from_secs(30))
    }
    pub fn with_timeout(timeout: std::time::Duration) -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(timeout)
                .build()
                .expect("reqwest client"),
        }
    }
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        Self::new()
    }
}

async fn to_pair(res: reqwest::Response) -> Result<(u16, Value), String> {
    let status = res.status().as_u16();
    let text = res.text().await.map_err(|e| e.to_string())?;
    let v = serde_json::from_str(&text).unwrap_or(Value::String(text));
    Ok((status, v))
}

#[async_trait]
impl HttpTransport for ReqwestTransport {
    async fn get(&self, url: &str, bearer: Option<&str>) -> Result<(u16, Value), String> {
        let mut req = self.client.get(url);
        if let Some(t) = bearer {
            req = req.bearer_auth(t);
        }
        to_pair(req.send().await.map_err(|e| e.to_string())?).await
    }
    async fn post_json(
        &self,
        url: &str,
        bearer: Option<&str>,
        body: &Value,
    ) -> Result<(u16, Value), String> {
        let mut req = self.client.post(url).json(body);
        if let Some(t) = bearer {
            req = req.bearer_auth(t);
        }
        to_pair(req.send().await.map_err(|e| e.to_string())?).await
    }
    async fn post_form(
        &self,
        url: &str,
        form: &[(String, String)],
    ) -> Result<(u16, Value), String> {
        let req = self.client.post(url).form(form);
        to_pair(req.send().await.map_err(|e| e.to_string())?).await
    }
    async fn post_form_basic(
        &self,
        url: &str,
        form: &[(String, String)],
        user: &str,
        password: &str,
    ) -> Result<(u16, Value), String> {
        let req = self.client.post(url).basic_auth(user, Some(password)).form(form);
        to_pair(req.send().await.map_err(|e| e.to_string())?).await
    }
    async fn post_raw(
        &self,
        url: &str,
        bearer: Option<&str>,
        content_type: &str,
        body: String,
    ) -> Result<(u16, String), String> {
        let mut req = self
            .client
            .post(url)
            .header("content-type", content_type)
            .body(body);
        if let Some(t) = bearer {
            req = req.bearer_auth(t);
        }
        let res = req.send().await.map_err(|e| e.to_string())?;
        let status = res.status().as_u16();
        let text = res.text().await.map_err(|e| e.to_string())?;
        Ok((status, text))
    }
    async fn post_json_ns(
        &self,
        url: &str,
        bearer: Option<&str>,
        namespace: &str,
        body: &Value,
    ) -> Result<(u16, Value), String> {
        // Mixpeek's search can take over a minute to answer after a quiet spell
        // (measured 2026-12-25), and its answer is worth the wait.
        let mut req = self.client.post(url).header("X-Namespace", namespace).json(body).timeout(std::time::Duration::from_secs(120));
        if let Some(t) = bearer {
            req = req.bearer_auth(t);
        }
        to_pair(req.send().await.map_err(|e| e.to_string())?).await
    }
    async fn get_range(&self, url: &str, range: Option<&str>) -> Result<RangeReply, String> {
        let mut req = self.client.get(url);
        if let Some(r) = range {
            req = req.header("range", r);
        }
        let res = req.send().await.map_err(|e| e.to_string())?;
        let head = |n: &str| res.headers().get(n).and_then(|h| h.to_str().ok()).map(str::to_string);
        let (status, content_type) = (res.status().as_u16(), head("content-type"));
        let (content_range, content_length) = (head("content-range"), head("content-length"));
        let chunks = futures::stream::try_unfold(res, |mut res| async move {
            Ok::<_, reqwest::Error>(res.chunk().await?.map(|c| (c, res)))
        });
        Ok(RangeReply { status, content_type, content_range, content_length, body: axum::body::Body::from_stream(chunks) })
    }
    async fn post_json_with_header(
        &self,
        url: &str,
        body: &Value,
        header_name: &str,
    ) -> Result<(u16, Value, Option<String>), String> {
        let res = self
            .client
            .post(url)
            .json(body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = res.status().as_u16();
        let header = res
            .headers()
            .get(header_name)
            .and_then(|h| h.to_str().ok())
            .map(str::to_string);
        let value: Value = res.json().await.unwrap_or(Value::Null);
        Ok((status, value, header))
    }
}

// ---------------------------------------------------------------------------
// Gmail batch (AMUX-3520): N metadata GETs in ceil(N/100) HTTP round-trips
// ---------------------------------------------------------------------------
//
// The inbox's per-message fetches are quota-bound at ~12-15s for count=480
// (8-wide, deliberately under Gmail's 250 units/s). The batch endpoint packs
// up to 100 sub-requests per multipart/mixed POST, so the same fetch is ~5
// round-trips. Builder and parser are PURE so every framing cell is testable
// against canned Google shapes without a transport.

pub(crate) const GMAIL_BATCH_URL: &str = "https://gmail.googleapis.com/batch/gmail/v1";
pub(crate) const GMAIL_BATCH_BOUNDARY: &str = "amux-gmail-batch";

/// The multipart/mixed request body: one application/http part per sub-path,
/// Content-IDs `item{i}` in order (Google echoes them back as
/// `response-item{i}`, which is how out-of-order responses re-align).
pub(crate) fn batch_request_body(boundary: &str, sub_paths: &[String]) -> String {
    let mut out = String::new();
    for (i, p) in sub_paths.iter().enumerate() {
        out.push_str(&format!(
            "--{boundary}\r\nContent-Type: application/http\r\nContent-ID: <item{i}>\r\n\r\nGET {p} HTTP/1.1\r\n\r\n"
        ));
    }
    out.push_str(&format!("--{boundary}--\r\n"));
    out
}

/// Parse a Google batch response into (item index, embedded status, JSON).
/// The boundary is SNIFFED from the body's own first `--` line rather than
/// trusted from a header the caller may not have kept; parts that fail any
/// step are skipped — the caller's fallback path re-fetches the holes, so a
/// malformed part degrades to one extra GET, never to a wrong message.
pub(crate) fn parse_batch_parts(body: &str) -> Vec<(usize, u16, Value)> {
    let norm = body.replace("\r\n", "\n");
    let Some(bline) = norm.lines().find(|l| l.starts_with("--")) else {
        return vec![];
    };
    let boundary = bline.trim_end_matches('-').trim();
    let mut out = Vec::new();
    for part in norm.split(boundary) {
        let part = part.trim_matches(['-', '\n', ' ']);
        if part.is_empty() {
            continue;
        }
        // Content-ID: <response-item{N}> (angle brackets optional).
        let Some(idx) = part
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("content-id:"))
            .and_then(|l| {
                let tail = l.rsplit("item").next()?;
                tail.trim_matches(['<', '>', ' ']).parse::<usize>().ok()
            })
        else {
            continue;
        };
        // Embedded HTTP status line, then the JSON after its header block.
        let Some(http_at) = part.find("HTTP/1.1 ") else {
            continue;
        };
        let embedded = &part[http_at..];
        let Some(status) = embedded
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
        else {
            continue;
        };
        let Some(blank) = embedded.find("\n\n") else {
            continue;
        };
        let json_text = embedded[blank..].trim();
        let Ok(v) = serde_json::from_str::<Value>(json_text) else {
            continue;
        };
        out.push((idx, status, v));
    }
    out
}

// ---------------------------------------------------------------------------
// Token files (~/.amux/gmail-tokens/<email>.json)
// ---------------------------------------------------------------------------

pub fn default_amux_home() -> PathBuf {
    std::env::var("AMUX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::var("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("/"))
                .join(".amux")
        })
}

/// Accounts with stored tokens (Python `_gmail_connected_accounts`): sorted
/// stems of `<home>/gmail-tokens/*.json`.
pub fn connected_accounts_in(home: &Path) -> Vec<String> {
    let dir = home.join("gmail-tokens");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let p = e.path();
            (p.extension().and_then(|x| x.to_str()) == Some("json"))
                .then(|| p.file_stem()?.to_str().map(String::from))
                .flatten()
        })
        // A YouTube brand channel has no mailbox; its grant must never be
        // read, sent from or health-probed as one.
        .filter(|a| !oauth_store::is_youtube_brand(a))
        .collect();
    out.sort();
    out
}

/// Connected accounts ordered NEWEST-TOKEN-FIRST (AMUX-3203 / amux-cloud incident
/// 2026-08-16). The alert email channel used `connected_accounts_in` (alphabetical)
/// and blindly picked the FIRST account, whose refresh_token was dead
/// (`invalid_grant`), while a healthy account existed. A refreshed token rewrites
/// its file, so ordering by token-file mtime puts the account most likely to have a
/// LIVE token first, and the fire alarm tries a working sender before a stale one.
/// Accounts whose mtime is unreadable sort last (treated as oldest).
pub fn connected_accounts_by_freshness_in(home: &Path) -> Vec<String> {
    let dir = home.join("gmail-tokens");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<(std::time::SystemTime, String)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("json") {
                return None;
            }
            let stem = p.file_stem()?.to_str()?.to_string();
            if oauth_store::is_youtube_brand(&stem) {
                return None;
            }
            let mtime = p.metadata().ok().and_then(|m| m.modified().ok());
            Some((mtime.unwrap_or(std::time::UNIX_EPOCH), stem))
        })
        .collect();
    // Newest first; ties broken by name so the order is deterministic in tests.
    out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    out.into_iter().map(|(_, s)| s).collect()
}

/// Age in seconds of the FRESHEST connected-account token file (None if there are
/// no accounts). The alert invariant uses this: a fleet whose newest Gmail token
/// has not refreshed in a long time is one whose alert email is at real risk of
/// `invalid_grant` (the amux-cloud incident), so "a connected account exists" is
/// not enough to call email deliverable. `now` is passed for testability.
pub fn newest_token_age_secs_in(home: &Path, now: std::time::SystemTime) -> Option<u64> {
    let acct = connected_accounts_by_freshness_in(home)
        .into_iter()
        .next()?;
    let p = home.join("gmail-tokens").join(format!("{acct}.json"));
    let mtime = p.metadata().ok()?.modified().ok()?;
    now.duration_since(mtime).ok().map(|d| d.as_secs())
}

#[derive(Debug, Clone, Default)]
struct TokenFile {
    token: Option<String>,
    refresh_token: Option<String>,
    token_uri: String,
    client_id: String,
    client_secret: String,
}

// ---------------------------------------------------------------------------
// The client
// ---------------------------------------------------------------------------

pub struct GmailClient {
    http: Arc<dyn HttpTransport>,
    home: PathBuf,
    /// Sender display names found in each account's own sent mail, so the
    /// fallback in `sender_name` costs its lookups once per account.
    sender_names: std::sync::Mutex<HashMap<String, String>>,
}

impl GmailClient {
    pub fn new(http: Arc<dyn HttpTransport>, home: PathBuf) -> Self {
        Self {
            http,
            home,
            sender_names: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub fn new_default() -> Self {
        Self::new(Arc::new(ReqwestTransport::new()), default_amux_home())
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn connected_accounts(&self) -> Vec<String> {
        connected_accounts_in(&self.home)
    }

    fn token_path(&self, account: &str) -> PathBuf {
        oauth_store::gmail_path(&self.home, account)
    }

    /// Load the token file, merging client id/secret from
    /// `gmail-oauth-client.json` (`installed` or `web`) when the token file
    /// lacks them — Python `_gmail_load_creds`.
    fn load_token_file(&self, account: &str) -> Option<TokenFile> {
        let data: Value =
            serde_json::from_str(&crate::integrations::secure_store::read_string(self.token_path(account)).ok()?).ok()?;
        let s = |k: &str| data.get(k).and_then(Value::as_str).map(String::from);
        let mut tf = TokenFile {
            token: s("token").filter(|t| !t.is_empty()),
            refresh_token: s("refresh_token").filter(|t| !t.is_empty()),
            token_uri: s("token_uri").unwrap_or_else(|| DEFAULT_TOKEN_URI.into()),
            client_id: s("client_id").unwrap_or_default(),
            client_secret: s("client_secret").unwrap_or_default(),
        };
        if tf.client_id.is_empty() || tf.client_secret.is_empty() {
            if let Ok(raw) = std::fs::read_to_string(self.home.join("gmail-oauth-client.json")) {
                if let Ok(cfg) = serde_json::from_str::<Value>(&raw) {
                    let node = cfg.get("installed").or_else(|| cfg.get("web"));
                    if let Some(n) = node {
                        if tf.client_id.is_empty() {
                            tf.client_id = n
                                .get("client_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                        }
                        if tf.client_secret.is_empty() {
                            tf.client_secret = n
                                .get("client_secret")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                        }
                    }
                }
            }
        }
        Some(tf)
    }

    /// Write a token file so a reader never sees a half-written one (AF-117).
    ///
    /// `fs::write` opens O_TRUNC and writes in place, so an interrupted write
    /// leaves the file short — and this file is the only copy of the refresh
    /// token. Same reasoning as `scripts/atomic-replace.sh` for the shared CLI:
    /// write a sibling temp file, then `rename(2)`, which is atomic within a
    /// directory. A reader gets either the old bytes or the new ones.
    ///
    /// The temp file is created IN THE DESTINATION'S DIRECTORY on purpose: a
    /// rename across filesystems fails, and /tmp is routinely a different one.
    #[cfg(test)]
    fn write_token_file_atomically(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
        crate::integrations::secure_store::write(path, contents.as_bytes())
    }

    /// Read the committed grant under the shared account lease. A 401 names
    /// the rejected token, so a peer's freshly committed replacement is reused
    /// instead of rotating the same credential again. No volatile cache can
    /// hide a failed persistence or an explicit account disconnect.
    async fn access_token(&self, account: &str, rejected: Option<&str>) -> Result<String, String> {
        let _lease = oauth_store::lock(&self.home, "google", account)
            .await
            .map_err(|e| e.to_string())?;
        let path = self.token_path(account);
        let mut document: Value =
            crate::integrations::secure_store::read_json(&path).map_err(|e| e.to_string())?;
        let tf = self
            .load_token_file(account)
            .ok_or_else(|| "not_connected".to_string())?;
        let fresh = document
            .get("expires_at")
            .and_then(Value::as_f64)
            .is_none_or(|exp| exp - crate::config::now_f64() > 60.0);
        if let Some(token) = &tf.token {
            if fresh && rejected != Some(token.as_str()) {
                return Ok(token.clone());
            }
        }
        let refresh = tf
            .refresh_token
            .ok_or_else(|| "not_connected (no refresh_token stored)".to_string())?;
        // A grant Google already rejected is tried once an hour, not on every
        // read (AF-1742: the events reader asked every minute for 22 days).
        let now = crate::config::now_f64();
        if let google_grant::Gate::Skip { since, next_probe_in } =
            google_grant::before_refresh(&self.home, account, &refresh, now)
        {
            return Err(google_grant::parked_error(account, since, next_probe_in, now));
        }
        let form = vec![
            ("grant_type".into(), "refresh_token".into()),
            ("refresh_token".into(), refresh.clone()),
            ("client_id".into(), tf.client_id.clone()),
            ("client_secret".into(), tf.client_secret.clone()),
        ];
        let (status, body) = self.http.post_form(&tf.token_uri, &form).await?;
        if status >= 400 {
            google_grant::refresh_failed(&self.home, account, &refresh, status, &body, now);
            return Err(format!("token refresh failed ({status}): {body}"));
        }
        // Legacy client config may supply these fields; preserve all other
        // metadata, including the identity-verification warning.
        document["client_id"] = json!(tf.client_id);
        document["client_secret"] = json!(tf.client_secret);
        document["token_uri"] = json!(tf.token_uri);
        let updated =
            oauth_store::refreshed(&document, &body, document.get("expires_at").is_some())
                .map_err(|e| e.to_string())?;
        let access = updated["token"].as_str().unwrap().to_string();
        oauth_store::persist_refresh(&self.home, "google", account, &path, &document, updated)
            .map_err(|e| e.to_string())?;
        google_grant::refresh_ok(&self.home, account, &refresh, &body, now);
        Ok(access)
    }

    /// One authenticated Gmail call with the 401-refresh-retry that
    /// google-auth's AuthorizedSession does implicitly for Python.
    async fn api(
        &self,
        account: &str,
        method: &str,
        url: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let mut token = self.access_token(account, None).await?;
        let mut refreshed = false;
        let mut last: Option<(u16, Value)> = None;
        for attempt in 0..4u32 {
            let (status, v) = match (method, body) {
                ("GET", _) => self.http.get(url, Some(&token)).await?,
                ("POST", Some(b)) => self.http.post_json(url, Some(&token), b).await?,
                _ => return Err(format!("unsupported method {method}")),
            };
            if status == 401 && !refreshed {
                refreshed = true;
                token = self.access_token(account, Some(&token)).await?;
                continue;
            }
            // AMUX-3495: quota pushback retries instead of failing. The 8-wide
            // inbox fetch (AMUX-3337) sits just under Gmail's 250 units/s
            // budget, and its per-message caller `.ok()`s failures — so before
            // this, a 429 didn't slow the inbox down, it silently DROPPED the
            // message from the response. Three short backoffs (250/500/1000ms)
            // absorb a transient limit; a sustained one still errors, loudly,
            // at the caller's WARN.
            // 403 IS HOW GMAIL SAYS "RATE LIMIT" (AMUX-4833). The retry above
            // was written for quota pushback and only matched 429/503, but the
            // Gmail API answers `rateLimitExceeded` / `userRateLimitExceeded`
            // with HTTP 403 and puts the reason in the body. So the backoff
            // that exists to absorb a transient limit never fired on the form
            // the API actually uses, and the call failed on the first try.
            //
            // Observed 2026-09-19T04:38Z: 403 with
            // details[].reason=RATE_LIMIT_EXCEEDED, quota_metric
            // gmail.googleapis.com/default, quota_limit_value 15000 per minute.
            if Self::should_retry_upstream(status, &v, attempt) {
                tokio::time::sleep(std::time::Duration::from_millis(250 << attempt)).await;
                last = Some((status, v));
                continue;
            }
            if status >= 400 {
                return Err(format!("gmail api {status}: {v}"));
            }
            return Ok(v);
        }
        let (status, v) = last.unwrap_or((0, Value::Null));
        Err(format!("gmail api {status} after retries: {v}"))
    }

    /// The retry decision, as a function so a test can drive it (AMUX-4833).
    ///
    /// Inline this was a condition inside an async HTTP loop that no test could
    /// reach without standing up a Gmail server, which is how the 403 case went
    /// unnoticed: the loop LOOKED like it handled quota pushback, and the one
    /// shape Gmail actually sends fell straight through it.
    fn should_retry_upstream(status: u16, body: &Value, attempt: u32) -> bool {
        // Three short backoffs absorb a transient limit; a sustained one still
        // errors, loudly, at the caller's WARN (AMUX-3495's rule, unchanged).
        if attempt >= 3 {
            return false;
        }
        status == 429 || status == 503 || Self::gmail_rate_limited(status, body)
    }

    /// Is this Gmail response a QUOTA REFUSAL rather than a fault? (AMUX-4833)
    ///
    /// ONE DEFINITION, TWO CALLERS. The retry loop below uses it to back off,
    /// and `api::email` uses it to answer 429 instead of 502. This file already
    /// learned that lesson from the OAuth refusal list: its comment says two
    /// spellings of "which codes are refusals" would drift, so there is exactly
    /// one here.
    ///
    /// STRUCTURE, NOT SUBSTRING. A genuine upstream fault whose body merely
    /// MENTIONS a quota string must stay a fault, which is the same reasoning
    /// `oauth_refusal_code` gives for parsing rather than searching. The
    /// discriminators are the ones Google actually sets:
    /// `error.details[].reason` and `error.errors[].domain`.
    pub(crate) fn gmail_rate_limited(status: u16, body: &Value) -> bool {
        if status != 403 && status != 429 {
            return false;
        }
        let err = match body.get("error") {
            Some(e) => e,
            None => return false,
        };
        let reason_hits = err
            .get("details")
            .and_then(Value::as_array)
            .map(|ds| {
                ds.iter().any(|d| {
                    matches!(
                        d.get("reason").and_then(Value::as_str),
                        Some("RATE_LIMIT_EXCEEDED")
                            | Some("rateLimitExceeded")
                            | Some("userRateLimitExceeded")
                    )
                })
            })
            .unwrap_or(false);
        let domain_hits = err
            .get("errors")
            .and_then(Value::as_array)
            .map(|es| {
                es.iter()
                    .any(|e| e.get("domain").and_then(Value::as_str) == Some("usageLimits"))
            })
            .unwrap_or(false);
        reason_hits || domain_hits
    }

    /// The mailbox's `historyId`: it moves when anything in it does (mail that arrived
    /// or was sent, read, filed, starred, on any device). One quota unit.
    pub async fn history_id(&self, account: &str) -> Result<String, String> {
        let v = self.api(account, "GET", &format!("{GMAIL_BASE}/profile"), None).await?;
        v["historyId"].as_str().map(str::to_string).or_else(|| v["historyId"].as_u64().map(|n| n.to_string()))
            .ok_or_else(|| "gmail profile had no historyId".to_string())
    }

    fn metadata_url(&self, id: &str, headers: &[&str]) -> String {
        let hs: String = headers
            .iter()
            .map(|h| format!("&metadataHeaders={h}"))
            .collect();
        format!("{GMAIL_BASE}/messages/{id}?format=metadata{hs}")
    }

    /// Best-effort batch metadata fetch (AMUX-3520): up to 100 sub-requests
    /// per HTTP call. Returns a Vec ALIGNED with `mids`; a hole means that
    /// part failed (or the whole batch did) and the caller re-fetches it
    /// through the single-message path, which keeps the 429-retry and
    /// loud-drop semantics that path already carries.
    pub async fn batch_metadata(
        &self,
        account: &str,
        mids: &[String],
        headers: &[&str],
    ) -> Vec<Option<Value>> {
        let mut out: Vec<Option<Value>> = vec![None; mids.len()];
        let Ok(mut token) = self.access_token(account, None).await else {
            return out;
        };
        let ct = format!("multipart/mixed; boundary={GMAIL_BATCH_BOUNDARY}");
        for (chunk_i, chunk) in mids.chunks(100).enumerate() {
            let base = chunk_i * 100;
            let subs: Vec<String> = chunk
                .iter()
                .map(|id| {
                    self.metadata_url(id, headers)
                        .trim_start_matches("https://gmail.googleapis.com")
                        .to_string()
                })
                .collect();
            let body = batch_request_body(GMAIL_BATCH_BOUNDARY, &subs);
            let mut resp = self
                .http
                .post_raw(GMAIL_BATCH_URL, Some(&token), &ct, body.clone())
                .await;
            if matches!(&resp, Ok((401, _))) {
                if let Ok(t2) = self.access_token(account, Some(&token)).await {
                    token = t2;
                    resp = self
                        .http
                        .post_raw(GMAIL_BATCH_URL, Some(&token), &ct, body)
                        .await;
                }
            }
            match resp {
                Ok((status, text)) if (200..300).contains(&status) => {
                    for (idx, part_status, v) in parse_batch_parts(&text) {
                        if (200..300).contains(&part_status) && idx < chunk.len() {
                            out[base + idx] = Some(v);
                        }
                    }
                }
                Ok((status, text)) => {
                    tracing::warn!(
                        %status,
                        "gmail batch call failed — falling back to single fetches for {} ids: {}",
                        chunk.len(),
                        text.chars().take(200).collect::<String>()
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "gmail batch transport error — falling back to single fetches for {} ids: {e}",
                        chunk.len()
                    );
                }
            }
        }
        out
    }

    pub(crate) async fn list_ids(
        &self,
        account: &str,
        q: &str,
        max_results: usize,
        page_token: Option<&str>,
    ) -> Result<Value, String> {
        let mut url = format!(
            "{GMAIL_BASE}/messages?q={}&maxResults={max_results}",
            urlencode(q)
        );
        if let Some(pt) = page_token {
            url.push_str(&format!("&pageToken={}", urlencode(pt)));
        }
        self.api(account, "GET", &url, None).await
    }

    /// The account's send-as entry (`users/settings/sendAs`): the one whose
    /// address matches, else the primary, else the first. None on any failure.
    async fn send_as(&self, account: &str) -> Option<Value> {
        let url = format!("{GMAIL_BASE}/settings/sendAs");
        let v = self.api(account, "GET", &url, None).await.ok()?;
        let sendas = v.get("sendAs").and_then(Value::as_array)?;
        let target = account.to_lowercase();
        sendas
            .iter()
            .find(|sa| {
                sa.get("sendAsEmail")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase()
                    == target
            })
            .or_else(|| {
                sendas
                    .iter()
                    .find(|sa| sa.get("isPrimary").and_then(Value::as_bool) == Some(true))
            })
            .or_else(|| sendas.first())
            .cloned()
    }

    /// The name on mail this account sent from Gmail itself. Gmail leaves the
    /// primary address's send-as `displayName` empty and fills in the Google
    /// Account name only in its own UI, which this token cannot read. Measured
    /// 2026-11-09 on owner@mixpeek.com: an empty displayName, and "The owner
    /// Owner <owner@mixpeek.com>" on every message sent from Gmail.
    /// "" when no recent sent message names the sender; only a completed
    /// lookup is cached, so a failed one is retried on the next send.
    async fn sender_name(&self, account: &str) -> String {
        let key = account.to_lowercase();
        if let Some(n) = self
            .sender_names
            .lock()
            .ok()
            .and_then(|m| m.get(&key).cloned())
        {
            return n;
        }
        let Ok(list) = self
            .list_ids(account, &format!("in:sent from:{account}"), 10, None)
            .await
        else {
            return String::new();
        };
        let mut name = String::new();
        let empty = vec![];
        let ids = list
            .get("messages")
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        for id in ids
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str))
        {
            let url = self.metadata_url(id, &["From"]);
            let Ok(msg) = self.api(account, "GET", &url, None).await else {
                continue;
            };
            let from = msg
                .pointer("/payload/headers")
                .and_then(Value::as_array)
                .and_then(|hs| {
                    hs.iter().find(|h| {
                        h.get("name")
                            .and_then(Value::as_str)
                            .is_some_and(|n| n.eq_ignore_ascii_case("From"))
                    })
                })
                .and_then(|h| h.get("value").and_then(Value::as_str))
                .unwrap_or("");
            if let Some(n) = display_name_of(from, account) {
                name = n;
                break;
            }
        }
        if let Ok(mut m) = self.sender_names.lock() {
            m.insert(key, name.clone());
        }
        name
    }

    /// Python `_gmail_get_signature`: the account's configured send-as HTML
    /// signature; "" on any failure.
    pub async fn get_signature(&self, account: &str) -> String {
        self.send_as(account)
            .await
            .and_then(|sa| {
                sa.get("signature")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .unwrap_or_default()
    }

    /// Python `_gmail_compose_send`: multipart/alternative with signature,
    /// optional threading headers + threadId. Returns
    /// `{ok, id, thread_id, signature_included}`.
    #[allow(clippy::too_many_arguments)]
    pub async fn compose_send(
        &self,
        account: &str,
        to: &str,
        subject: &str,
        body: &str,
        cc: &str,
        in_reply_to: &str,
        references: &str,
        thread_id: &str,
        include_signature: bool,
        attachments: &[Attachment],
    ) -> Result<Value, String> {
        self.compose_send_with_headers(account, to, subject, body, cc, in_reply_to, references, thread_id, include_signature, attachments, &[]).await
    }

    /// [`Self::compose_send`] with extra top-level headers (the CRM sender's
    /// List-Unsubscribe).
    #[allow(clippy::too_many_arguments)]
    pub async fn compose_send_with_headers(
        &self,
        account: &str,
        to: &str,
        subject: &str,
        body: &str,
        cc: &str,
        in_reply_to: &str,
        references: &str,
        thread_id: &str,
        include_signature: bool,
        attachments: &[Attachment],
        extra_headers: &[(String, String)],
    ) -> Result<Value, String> {
        // The send-as entry carries both the signature and the display name.
        // Without the name the From header is the bare address, and recipients
        // see "owner@mixpeek.com" with a blank avatar instead of the person.
        let send_as = if include_signature {
            self.send_as(account).await
        } else {
            None
        };
        let field = |k: &str| {
            send_as
                .as_ref()
                .and_then(|sa| sa.get(k))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let sig_html = field("signature");
        let mut name = field("displayName");
        if name.trim().is_empty() && send_as.is_some() {
            name = self.sender_name(account).await;
        }
        let from = format_from(&name, account);
        let (plain, html, sig_included) = compose_bodies(body, &sig_html);
        // Boundary needs no cryptographic strength, only absence from the
        // payload; nanos + a fixed tag matches Python's uniqueness level.
        let boundary = format!(
            "=_amux_{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let rfc822 = build_rfc822(&MimeSpec {
            from: &from,
            to,
            cc,
            subject,
            in_reply_to,
            references,
            plain: &plain,
            html: &html,
            boundary: &boundary,
            attachments,
            extra_headers,
        });
        let mut send_body = Map::new();
        send_body.insert("raw".into(), json!(base64url(rfc822.as_bytes())));
        if !thread_id.is_empty() {
            send_body.insert("threadId".into(), json!(thread_id));
        }
        let url = format!("{GMAIL_BASE}/messages/send");
        let res = self
            .api(account, "POST", &url, Some(&Value::Object(send_body)))
            .await?;
        Ok(json!({
            "ok": true,
            "id": res.get("id").cloned().unwrap_or(Value::Null),
            "thread_id": res.get("threadId").cloned().unwrap_or(Value::Null),
            "signature_included": sig_included,
        }))
    }

    /// Send a message built elsewhere, exactly as it is (Signatures' own mail).
    pub async fn send_raw(&self, account: &str, rfc822: &[u8]) -> Result<(), String> {
        self.api(account, "POST", &format!("{GMAIL_BASE}/messages/send"), Some(&json!({ "raw": base64url(rfc822) }))).await.map(|_| ())
    }

    /// Python `_gmail_find_message_by_rfc822`: indexed `rfc822msgid:` lookup
    /// -> metadata resource (or None).
    /// Where a message carrying `token` sits in `account`'s mailbox: its Gmail
    /// id and labels (searched in:anywhere, so Spam counts), or None when no
    /// message matches. Err when the search itself failed, which is not "missing".
    pub async fn locate_token(&self, account: &str, token: &str) -> Result<Option<(String, Vec<String>)>, String> {
        let list = self.list_ids(account, &format!("\"{token}\" in:anywhere"), 1, None).await?;
        let Some(id) = list.get("messages").and_then(Value::as_array).and_then(|a| a.first()).and_then(|m| m.get("id")).and_then(Value::as_str) else {
            return Ok(None);
        };
        let url = format!("{GMAIL_BASE}/messages/{id}?format=minimal");
        let m = self.api(account, "GET", &url, None).await?;
        let labels = m.get("labelIds").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        Ok(Some((id.to_string(), labels)))
    }

    /// Add and remove labels on one message (warm-up: out of Spam, into the
    /// inbox, marked important).
    pub async fn modify_labels(&self, account: &str, gmail_id: &str, add: &[&str], remove: &[&str]) -> Result<(), String> {
        let url = format!("{GMAIL_BASE}/messages/{gmail_id}/modify");
        self.api(account, "POST", &url, Some(&json!({ "addLabelIds": add, "removeLabelIds": remove }))).await.map(|_| ())
    }

    pub async fn find_message_by_rfc822(&self, account: &str, rfc822_id: &str) -> Option<Value> {
        self.find_message_by_rfc822_r(account, rfc822_id).await.ok().flatten()
    }

    /// `find_message_by_rfc822` that tells a failed lookup from a missing
    /// message: Ok(None) is "Gmail answered and has no such message", Err is
    /// "Gmail did not answer". A transient failure (5xx, 429, a dropped
    /// connection) is retried twice. 2026-12-09 18:10-18:19Z: Gmail answered
    /// 502 25 times, and three releases of an owner-approved reply said
    /// "message not found in any connected account" while the message existed.
    pub async fn find_message_by_rfc822_r(&self, account: &str, rfc822_id: &str) -> Result<Option<Value>, String> {
        let mut last = String::new();
        for attempt in 0..3u64 {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(800 * attempt)).await;
            }
            match self.find_message_by_rfc822_once(account, rfc822_id).await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let transient = gmail_error_is_transient(&e);
                    tracing::warn!(account, attempt, transient, error = %e.chars().take(200).collect::<String>(),
                        verdict = "email_rfc822_lookup_failed", "a message-id lookup failed at Gmail");
                    last = e;
                    if !transient {
                        break;
                    }
                }
            }
        }
        Err(last)
    }

    async fn find_message_by_rfc822_once(&self, account: &str, rfc822_id: &str) -> Result<Option<Value>, String> {
        let rid = rfc822_id
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>');
        let list = self
            // in:anywhere: a Gmail search leaves out Spam and Trash unless asked,
            // so an id that /search returned from spam answered "not found" here
            // (2026-10-16: every Claude sign-in link filed as spam was unreadable,
            // and account rotation stalled the fleet for 80 minutes).
            .list_ids(account, &format!("rfc822msgid:{rid} in:anywhere"), 1, None)
            .await?;
        let Some(mid) = list
            .get("messages")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|m| m.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return Ok(None);
        };
        let url = self.metadata_url(
            &mid,
            &[
                "From",
                "To",
                "Cc",
                "Subject",
                "Message-ID",
                "References",
                "In-Reply-To",
            ],
        );
        self.api(account, "GET", &url, None).await.map(Some)
    }

    /// Fetch ONE message with `format=full` and return its FULL parsed body (not
    /// the snippet) plus the attachment list. The read-one endpoint reused the
    /// LIST path (metadata + `snippet`), so bodies were truncated and attachments
    /// invisible (AMUX-3354, proseware).
    pub async fn get_message_full(&self, account: &str, gmail_id: &str) -> Result<Value, String> {
        let url = format!("{GMAIL_BASE}/messages/{}?format=full", urlencode(gmail_id));
        let full = self.api(account, "GET", &url, None).await?;
        let payload = full.get("payload").cloned().unwrap_or(json!({}));
        let h = header_map_of(&payload);
        let hget = |k: &str| h.get(k).cloned().unwrap_or_default();
        let (html_body, text_body) = decode_body(&payload);
        let body = if !text_body.is_empty() {
            text_body.clone()
        } else {
            html_body.clone()
        };
        Ok(json!({
            "account": account,
            "gmail_id": gmail_id,
            "thread_id": full.get("threadId").cloned().unwrap_or(Value::Null),
            "message_id": hget("message-id"),
            "from": hget("from"),
            "to": hget("to"),
            "cc": hget("cc"),
            "subject": hget("subject"),
            "date": hget("date"),
            "body": body,
            "body_html": html_body,
            "snippet": full.get("snippet").cloned().unwrap_or(json!("")),
            "attachments": self.save_attachments(account, gmail_id, collect_attachments(&payload)).await,
        }))
    }

    /// Put each attachment on disk and say where (`path`), so a worker can open
    /// an image or PDF directly (owner, 2026-09-25: "amux is having trouble
    /// seeing attached images in an email"). The list alone named an
    /// attachmentId behind a second endpoint, and the server log showed no
    /// worker ever fetching one: an agent sees an image only as a file it can
    /// read. Cached by message id; a part over 25 MB is listed, not saved.
    async fn save_attachments(
        &self,
        account: &str,
        gmail_id: &str,
        list: Vec<Value>,
    ) -> Vec<Value> {
        const MAX_BYTES: i64 = 25 * 1024 * 1024;
        let dir = self
            .home
            .join("email-attachments")
            .join(sanitize_filename(gmail_id));
        let mut out = Vec::with_capacity(list.len());
        for (i, mut att) in list.into_iter().enumerate() {
            let inline_data = att
                .get("_data")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Some(o) = att.as_object_mut() {
                o.remove("_data");
            }
            let size = att.get("size").and_then(Value::as_i64).unwrap_or(0);
            if size > MAX_BYTES {
                att["path_error"] = json!("larger than 25 MB; fetch it from /api/email/message/{id}/attachments/{attachment_id}");
                out.push(att);
                continue;
            }
            let name = sanitize_filename(
                att.get("filename")
                    .and_then(Value::as_str)
                    .unwrap_or("attachment"),
            );
            // Index-prefixed: an inline logo repeated nine times shares a filename.
            let path = dir.join(format!("{i:02}-{name}"));
            if !path.exists() {
                let attachment_id = att
                    .get("attachment_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let bytes = if !attachment_id.is_empty() {
                    self.get_attachment(account, gmail_id, &attachment_id).await
                } else if !inline_data.is_empty() {
                    base64url_decode(&inline_data)
                } else {
                    Err("no attachment data in the message".to_string())
                };
                match bytes.and_then(|b| {
                    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                    std::fs::write(&path, b).map_err(|e| e.to_string())
                }) {
                    Ok(()) => {}
                    Err(e) => {
                        tracing::warn!(account, gmail_id, file = %name, error = %e,
                            verdict = "email_attachment_not_saved", "email attachment could not be saved for workers");
                        att["path_error"] = json!(e);
                        out.push(att);
                        continue;
                    }
                }
            }
            att["path"] = json!(path.to_string_lossy());
            out.push(att);
        }
        out
    }

    /// Download one attachment's raw bytes by its Gmail `attachmentId` (from
    /// `get_message_full`'s attachments list) — AMUX-3354/proseware.
    pub async fn get_attachment(
        &self,
        account: &str,
        gmail_id: &str,
        attachment_id: &str,
    ) -> Result<Vec<u8>, String> {
        let url = format!(
            "{GMAIL_BASE}/messages/{}/attachments/{}",
            urlencode(gmail_id),
            urlencode(attachment_id)
        );
        let resp = self.api(account, "GET", &url, None).await?;
        let data = resp
            .get("data")
            .and_then(Value::as_str)
            .ok_or("attachment has no data")?;
        base64url_decode(data)
    }

    /// Python `_gmail_list_messages` (AMUX-2883): header-level summaries for
    /// the Mail view. `q` overrides `label` (python's exact precedence). The
    /// N metadata fetches after the id list are python's own shape — one
    /// round trip per message — kept for contract fidelity; a batch endpoint
    /// exists but changes error semantics per message.
    pub async fn list_messages(
        &self,
        account: &str,
        label: &str,
        page_token: &str,
        q: &str,
        max_results: usize,
    ) -> Value {
        let mut url = format!("{GMAIL_BASE}/messages?maxResults={max_results}");
        if !q.is_empty() {
            url.push_str(&format!("&q={}", urlencode(q)));
        } else {
            url.push_str(&format!("&labelIds={}", urlencode(label)));
        }
        if !page_token.is_empty() {
            url.push_str(&format!("&pageToken={}", urlencode(page_token)));
        }
        let listed = match self.api(account, "GET", &url, None).await {
            Ok(v) => v,
            Err(e) => return self.gmail_error_shape(account, &e),
        };
        let empty = vec![];
        let ids = listed
            .get("messages")
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        let next = listed
            .get("nextPageToken")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut summaries = vec![];
        for m in ids {
            let Some(mid) = m.get("id").and_then(Value::as_str) else {
                continue;
            };
            let murl = self.metadata_url(mid, &["From", "To", "Subject", "Date"]);
            let Ok(hdr) = self.api(account, "GET", &murl, None).await else {
                continue;
            };
            let h = header_map(&hdr);
            let lids: Vec<&str> = hdr
                .get("labelIds")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            summaries.push(json!({
                "id": mid,
                "thread_id": hdr.get("threadId").and_then(Value::as_str).unwrap_or(mid),
                "from": h.get("from").cloned().unwrap_or_default(),
                "to": h.get("to").cloned().unwrap_or_default(),
                "subject": h.get("subject").cloned().unwrap_or_else(|| "(no subject)".into()),
                "date": h.get("date").cloned().unwrap_or_default(),
                "snippet": hdr.get("snippet").and_then(Value::as_str).unwrap_or(""),
                "unread": lids.contains(&"UNREAD"),
                "starred": lids.contains(&"STARRED"),
                "internal_date": internal_date(&hdr),
            }));
        }
        json!({ "messages": summaries, "next_page_token": next })
    }

    /// Python `_gmail_get_thread`: full thread with decoded bodies; every
    /// unread message in it is marked read (python's read-on-open behavior,
    /// best-effort — a failed modify never fails the read).
    /// The RFC 5322 Message-IDs of a thread's messages, oldest first, read
    /// with format=metadata so nothing about the thread changes (get_thread
    /// marks unread mail read). A follow-up sets In-Reply-To and References
    /// from them, which is how the RECIPIENT's mail threads it: a Gmail
    /// threadId threads only the sender's own mailbox.
    pub async fn thread_message_ids(&self, account: &str, thread_id: &str) -> Result<Vec<String>, String> {
        let url = format!("{GMAIL_BASE}/threads/{}?format=metadata&metadataHeaders=Message-ID", urlencode(thread_id));
        Ok(message_ids_of(&self.api(account, "GET", &url, None).await?))
    }

    pub async fn get_thread(&self, account: &str, thread_id: &str) -> Value {
        let url = format!("{GMAIL_BASE}/threads/{}?format=full", urlencode(thread_id));
        let thread = match self.api(account, "GET", &url, None).await {
            Ok(v) => v,
            Err(e) => return self.gmail_error_shape(account, &e),
        };
        let empty = vec![];
        let msgs = thread
            .get("messages")
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        let mut out = vec![];
        let mut unread_ids = vec![];
        for msg in msgs {
            let payload = msg.get("payload").cloned().unwrap_or(json!({}));
            let h = header_map_of(&payload);
            let (html_body, text_body) = decode_body(&payload);
            let lids: Vec<&str> = msg
                .get("labelIds")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let mid = msg.get("id").and_then(Value::as_str).unwrap_or("");
            if lids.contains(&"UNREAD") {
                unread_ids.push(mid.to_string());
            }
            out.push(json!({
                "id": mid,
                "thread_id": msg.get("threadId").and_then(Value::as_str).unwrap_or(""),
                "from": h.get("from").cloned().unwrap_or_default(),
                "to": h.get("to").cloned().unwrap_or_default(),
                "cc": h.get("cc").cloned().unwrap_or_default(),
                "subject": h.get("subject").cloned().unwrap_or_else(|| "(no subject)".into()),
                "date": h.get("date").cloned().unwrap_or_default(),
                "message_id_header": h.get("message-id").cloned().unwrap_or_default(),
                "html_body": html_body,
                "text_body": text_body,
                "unread": lids.contains(&"UNREAD"),
                "labels": lids,
                "internal_date": internal_date(msg),
                // Files on the message, for the Email tab's reader. `_data`
                // (a small part's inline bytes) is dropped: the reader fetches
                // by attachment_id, and the bytes would bloat every thread.
                "attachments": collect_attachments(&payload).into_iter().map(|mut a| {
                    if let Some(o) = a.as_object_mut() { o.remove("_data"); }
                    a
                }).collect::<Vec<_>>(),
            }));
        }
        for uid in unread_ids {
            let murl = format!("{GMAIL_BASE}/messages/{uid}/modify");
            let _ = self
                .api(
                    account,
                    "POST",
                    &murl,
                    Some(&json!({"removeLabelIds": ["UNREAD"]})),
                )
                .await;
        }
        json!({ "thread_id": thread_id, "messages": out })
    }

    /// Python `_gmail_list_labels`: system labels first (INBOX, STARRED,
    /// SENT, DRAFTS, SPAM, TRASH — python's exact order), then user labels
    /// alphabetically. `[]` on any failure (python parity — the Mail view
    /// renders an empty label rail rather than an error).
    pub async fn list_labels(&self, account: &str) -> Vec<Value> {
        let url = format!("{GMAIL_BASE}/labels");
        let Ok(v) = self.api(account, "GET", &url, None).await else {
            return vec![];
        };
        let mut labels: Vec<Value> = v
            .get("labels")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        const PRIO: [&str; 6] = ["INBOX", "STARRED", "SENT", "DRAFTS", "SPAM", "TRASH"];
        labels.sort_by_key(|l| {
            let n = l
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            match PRIO.iter().position(|p| *p == n) {
                Some(i) => (0, i.to_string()),
                None => (1, n.to_lowercase()),
            }
        });
        labels
    }

    /// Python's undifferentiated `{"error": str(e)}` sent readers to check
    /// whether the account was connected when it WAS — this is the improved
    /// shape python later grew for list_messages, applied to every entry
    /// point: name the state, and when it is re-authable, name the fix.
    fn gmail_error_shape(&self, account: &str, err: &str) -> Value {
        if err.contains("invalid_grant") {
            json!({
                "error": "needs_reauth",
                "account": account,
                "fix": format!("GET /api/gmail/auth?account={account} — open the url and approve"),
            })
        } else if err.contains("not_connected") {
            json!({ "error": "not_connected", "account": account })
        } else {
            json!({ "error": err, "account": account })
        }
    }

    /// The RESOLVED recipients of a would-be reply, WITHOUT sending
    /// (AMUX-3510). The approval gate must classify a reply's fan-out
    /// before anything reaches the wire — the incident's own vector was a
    /// reply whose one call reached four people the caller never named.
    /// Runs the same lookup + derive_reply_plan the real send runs, so the
    /// gate and the send can never disagree about who a reply goes to.
    pub async fn resolve_reply_recipients(
        &self,
        account: &str,
        rfc822_message_id: &str,
        reply_all: bool,
        allow_self: bool,
    ) -> Result<(String, String, String), String> {
        self.resolve_reply_recipients_cc(account, rfc822_message_id, reply_all, allow_self, "")
            .await
    }

    /// `resolve_reply_recipients` with the caller's own cc merged in, so the
    /// approval preview shows exactly who the send will reach.
    pub async fn resolve_reply_recipients_cc(
        &self,
        account: &str,
        rfc822_message_id: &str,
        reply_all: bool,
        allow_self: bool,
        extra_cc: &str,
    ) -> Result<(String, String, String), String> {
        let mut orig = self
            .find_message_by_rfc822(account, rfc822_message_id)
            .await;
        if orig.is_none() {
            for acct in self.connected_accounts() {
                if acct == account {
                    continue;
                }
                if let Some(found) = self.find_message_by_rfc822(&acct, rfc822_message_id).await {
                    orig = Some(found);
                    break;
                }
            }
        }
        let Some(orig) = orig else {
            return Err("message not found in any connected account — check message_id".into());
        };
        let headers = header_map(&orig);
        let connected = self.connected_accounts();
        let plan = derive_reply_plan(
            &headers,
            rfc822_message_id,
            account,
            &connected,
            reply_all,
            allow_self,
        )?;
        let cc = merge_reply_cc(&plan.cc, extra_cc, &plan.to);
        Ok((plan.to, cc, plan.subject))
    }

    /// When the message a reply answers was written by someone outside the
    /// connected accounts: its Gmail receive time in epoch seconds. `None`
    /// when it is ours, not found, or carries no time. The sent-mail guard
    /// (api/email_prior.rs) uses it so a reply to a NEW inbound is not read
    /// as a repeat of our own earlier send (gtm-engine, 2026-12-02: three
    /// prospect replies refused as `email_already_sent`).
    pub async fn answered_inbound_epoch(&self, account: &str, rfc822_message_id: &str) -> Option<f64> {
        let mut orig = self.find_message_by_rfc822(account, rfc822_message_id).await;
        if orig.is_none() {
            for acct in self.connected_accounts() {
                if acct == account {
                    continue;
                }
                if let Some(found) = self.find_message_by_rfc822(&acct, rfc822_message_id).await {
                    orig = Some(found);
                    break;
                }
            }
        }
        let orig = orig?;
        let from = crate::api::email_prior::address(header_map(&orig).get("from").map(String::as_str).unwrap_or(""));
        if from.is_empty() || self.connected_accounts().iter().any(|a| a.eq_ignore_ascii_case(&from)) {
            return None;
        }
        let ms = internal_date(&orig);
        (ms > 0).then_some(ms as f64 / 1000.0)
    }

    /// Python `_gmail_reply_send`: reply in-thread (clean body + signature,
    /// correct In-Reply-To/References/threadId) to the message identified by
    /// its RFC822 Message-ID. Cross-account: a thread living on another
    /// connected account threads via headers, not the account-local
    /// threadId.
    #[allow(clippy::too_many_arguments)]
    pub async fn reply_send(
        &self,
        account: &str,
        rfc822_message_id: &str,
        body: &str,
        include_signature: bool,
        reply_all: bool,
        allow_self: bool,
        attachments: &[Attachment],
    ) -> Result<Value, String> {
        self.reply_send_cc(
            account,
            rfc822_message_id,
            body,
            include_signature,
            reply_all,
            allow_self,
            attachments,
            "",
        )
        .await
    }

    /// `reply_send` with the caller's own cc merged into the thread's.
    #[allow(clippy::too_many_arguments)]
    pub async fn reply_send_cc(
        &self,
        account: &str,
        rfc822_message_id: &str,
        body: &str,
        include_signature: bool,
        reply_all: bool,
        allow_self: bool,
        attachments: &[Attachment],
        extra_cc: &str,
    ) -> Result<Value, String> {
        let mut failed: Option<String> = None;
        let mut orig = match self.find_message_by_rfc822_r(account, rfc822_message_id).await {
            Ok(v) => v,
            Err(e) => {
                failed = Some(e);
                None
            }
        };
        let mut thread_account = account.to_string();
        if orig.is_none() {
            for acct in self.connected_accounts() {
                if acct == account {
                    continue;
                }
                match self.find_message_by_rfc822_r(&acct, rfc822_message_id).await {
                    Ok(Some(found)) => {
                        orig = Some(found);
                        thread_account = acct;
                        break;
                    }
                    Ok(None) => {}
                    Err(e) => failed = failed.or(Some(e)),
                }
            }
        }
        let Some(orig) = orig else {
            // A lookup that failed is not a missing message: say which, so a
            // caller retries a Gmail outage instead of doubting the id.
            if let Some(e) = failed {
                return Err(format!("could not look up the message at Gmail (it may exist; retry): {e}"));
            }
            return Err("message not found in any connected account — check message_id".into());
        };
        let headers = header_map(&orig);
        // threadId is account-local; only valid if the message lives in the
        // SENDING account.
        let orig_thread_id = orig
            .get("threadId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let thread_id = if thread_account == account {
            orig_thread_id.clone()
        } else {
            String::new()
        };
        let connected = self.connected_accounts();
        let mut plan = derive_reply_plan(
            &headers,
            rfc822_message_id,
            account,
            &connected,
            reply_all,
            allow_self,
        )?;
        plan.cc = merge_reply_cc(&plan.cc, extra_cc, &plan.to);
        let mut res = self
            .compose_send(
                account,
                &plan.to,
                &plan.subject,
                body,
                &plan.cc,
                &plan.in_reply_to,
                &plan.references,
                &thread_id,
                include_signature,
                attachments,
            )
            .await?;
        // Threading proof for the caller (assertable evidence, ethos rule 4).
        let threaded = !thread_id.is_empty()
            && res.get("thread_id").and_then(Value::as_str) == Some(thread_id.as_str());
        res["orig_thread_id"] = json!(if thread_id.is_empty() {
            orig_thread_id
        } else {
            thread_id
        });
        res["threaded"] = json!(threaded);
        // Resolved envelope back to the caller (GT-58): the send-audit ledger
        // must record WHO a reply went to and under WHAT subject — reply rows
        // logged both as null while send rows carried them, so AMUX-1897
        // forensics could not attribute any reply to a recipient. Both are
        // computed right here for the RFC822 headers; returning them costs
        // nothing and spares every caller a re-resolve of the anchor message.
        res["to"] = json!(plan.to);
        res["subject"] = json!(plan.subject);
        if !plan.cc.is_empty() {
            res["cc"] = json!(plan.cc);
        }
        Ok(res)
    }

    /// Python `_gmail_inbox_messages` minus the 30s cache: unified inbox
    /// shape with the RFC822 Message-ID as `message_id` so it round-trips
    /// into /reply. `days` is AUTHORITATIVE when set (an `after:` filter,
    /// AMUX-1886); `truncated` distinguishes a real 0 from a capped slice.
    ///
    /// AF-704: `resume_from` is Gmail's own opaque `nextPageToken`, not a
    /// date or offset — there is nothing else to hand a caller, since Gmail
    /// never exposes the underlying cursor as a timestamp. Pass `None` for a
    /// fresh window; pass back the `next_page_token` a prior call returned to
    /// continue past a `truncated: true` slice IN THE SAME ACCOUNT. A token
    /// is meaningless against a different account or a different query and
    /// the caller is trusted not to mix them, same as Gmail's own contract.
    pub async fn inbox_messages(
        &self,
        account: &str,
        count: usize,
        q: &str,
        days: f64,
        resume_from: Option<&str>,
    ) -> Result<Value, String> {
        let want = count.max(1);
        let mut query = q.to_string();
        if query.is_empty() {
            query = "in:inbox".into();
            if days > 0.0 {
                let after = chrono::Utc::now().timestamp() - (days * 86400.0) as i64;
                query.push_str(&format!(" after:{after}"));
            }
        }
        let mut ids: Vec<Value> = Vec::new();
        let mut page_token: Option<String> = resume_from.map(str::to_string);
        loop {
            if ids.len() >= want {
                break;
            }
            let resp = self
                .list_ids(
                    account,
                    &query,
                    (want - ids.len()).min(100),
                    page_token.as_deref(),
                )
                .await?;
            if let Some(msgs) = resp.get("messages").and_then(Value::as_array) {
                ids.extend(msgs.iter().cloned());
            }
            page_token = resp
                .get("nextPageToken")
                .and_then(Value::as_str)
                .map(String::from);
            if page_token.is_none() {
                break;
            }
        }
        let truncated = page_token.is_some() && ids.len() >= want;
        ids.truncate(want);
        let out = self.summaries(account, &ids).await;
        // AF-704: `page_token` here is whatever the loop's LAST list_ids call
        // returned — None once Gmail has no more pages, Some(...) exactly
        // when `truncated` is also true. Publishing it beside `truncated`
        // gives a caller the one thing needed to walk a window in slices
        // instead of hitting the same 500-cap on every retry.
        Ok(json!({ "messages": out, "truncated": truncated, "next_page_token": page_token }))
    }

    /// The inbox summary of each listed message (`[{id}]` as `list_ids`
    /// returns them), in list order; a message whose metadata could not be
    /// read is left out and logged. `inbox_messages` and the email.received
    /// watcher (which reads only the ids it has not seen) share it.
    pub(crate) async fn summaries(&self, account: &str, ids: &[Value]) -> Vec<Value> {
        // AMUX-3337: per-message metadata fetches run with BOUNDED CONCURRENCY,
        // not serially. The serial loop was the latency engine behind the
        // 28s/53s/95s inbox reads the SLA tick ate every 4 hours: N messages
        // cost N sequential Gmail round-trips, so a routine 20-message scan on
        // a slow morning was ~30s and the /api/email p95 reached 106s against
        // an already-chronic 32s baseline. Eight in flight keeps order
        // (`buffered`, not unordered — callers see newest-first as listed) and
        // stays far under Gmail's per-user concurrency limits.
        //
        // AMUX-3520 layered on top: ABOVE the threshold, one batch call per
        // 100 ids does the bulk (count=480: ~5 round-trips instead of ~60
        // 8-wide waves), and only the HOLES a batch part failed for go
        // through the single path — which keeps its 429-retry and loud-drop
        // semantics load-bearing for exactly the requests that need them.
        // Below the threshold the single path runs alone, so its test cells
        // stay pinned to real behavior.
        const BATCH_THRESHOLD: usize = 20;
        const META_HEADERS: [&str; 8] = ["From", "To", "Subject", "Date", "Message-ID", "Cc", "List-Unsubscribe", "Precedence"];
        use futures::stream::{self, StreamExt};
        let mids: Vec<String> = ids
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let batched: Vec<Option<Value>> = if mids.len() > BATCH_THRESHOLD {
            self.batch_metadata(account, &mids, &META_HEADERS).await
        } else {
            vec![None; mids.len()]
        };
        let fetched: Vec<Option<(String, Value)>> = stream::iter(
            mids.into_iter().zip(batched),
        )
        .map(|(mid, pre)| async move {
            if let Some(full) = pre {
                return Some((mid, full));
            }
            let url = self.metadata_url(&mid, &META_HEADERS);
            match self.api(account, "GET", &url, None).await {
                Ok(full) => Some((mid, full)),
                Err(e) => {
                    // AMUX-3495 two-fixes half: this `.ok()` used to swallow
                    // the failure, so a rate-limited fetch didn't slow the
                    // inbox — it silently OMITTED the message. The drop is
                    // now greppable where sweeps look.
                    tracing::warn!(
                        "[email] inbox metadata fetch DROPPED message {mid} for {account}: {e} — the response is missing it"
                    );
                    None
                }
            }
        })
        .buffered(8)
        .collect()
        .await;
        let mut out = Vec::with_capacity(ids.len());
        for (mid, full) in fetched.into_iter().flatten() {
            let h = header_map(&full);
            let hv = |k: &str| h.get(k).cloned().unwrap_or_default();
            let unread = full
                .get("labelIds")
                .and_then(Value::as_array)
                .map(|l| l.iter().any(|x| x.as_str() == Some("UNREAD")))
                .unwrap_or(false);
            out.push(json!({
                "account": account,
                "from": hv("from"),
                "to": hv("to"),
                "date": hv("date"),
                "subject": if hv("subject").is_empty() { "(no subject)".to_string() } else { hv("subject") },
                "message_id": hv("message-id"),
                "thread_id": full.get("threadId").cloned().unwrap_or(json!("")),
                "gmail_id": mid,
                "read": !unread,
                "body": full.get("snippet").cloned().unwrap_or(json!("")),
                "cc": hv("cc"),
                "labels": full.get("labelIds").cloned().unwrap_or(json!([])),
                "internal_date": internal_date(&full),
                // A mailing list or a bulk sender says so in its headers; an
                // email.received subscriber filters newsletters on this.
                "bulk": !hv("list-unsubscribe").is_empty()
                    || matches!(hv("precedence").trim().to_ascii_lowercase().as_str(), "bulk" | "list" | "junk"),
            }));
        }
        out
    }

    /// Python `_gmail_latest_matching`: resolve "the latest message
    /// from/with X" to its RFC822 Message-ID + meta. Fail-open (None) on
    /// any API error — callers use this as a guard, not a gate.
    pub async fn latest_matching(
        &self,
        account: &str,
        from_addr: &str,
        with_addr: &str,
        subject_contains: &str,
        newer_days: i64,
    ) -> Option<Value> {
        let mut q = if !from_addr.is_empty() {
            format!("from:{from_addr}")
        } else if !with_addr.is_empty() {
            format!("(from:{with_addr} OR to:{with_addr})")
        } else {
            return None;
        };
        if newer_days > 0 {
            q.push_str(&format!(" newer_than:{newer_days}d"));
        }
        let res = self.list_ids(account, &q, 10, None).await.ok()?;
        for m in res.get("messages")?.as_array()? {
            let mid = m.get("id")?.as_str()?;
            let url = self.metadata_url(mid, &["From", "To", "Subject", "Message-ID", "Date"]);
            let Ok(meta) = self.api(account, "GET", &url, None).await else {
                continue;
            };
            let h = header_map(&meta);
            let hv = |k: &str| h.get(k).cloned().unwrap_or_default();
            if !subject_contains.is_empty()
                && !hv("subject")
                    .to_lowercase()
                    .contains(&subject_contains.to_lowercase())
            {
                continue;
            }
            return Some(json!({
                "message_id": hv("message-id"),
                "subject": hv("subject"),
                "from": hv("from"),
                "to": hv("to"),
                "date": hv("date"),
                "gmail_message_id": mid,
                "thread_id": meta.get("threadId").cloned().unwrap_or(json!("")),
                "account": account,
            }));
        }
        None
    }
}

/// Lowercased header-name -> value map from a Gmail message resource.
fn header_map(msg: &Value) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(hs) = msg.pointer("/payload/headers").and_then(Value::as_array) {
        for h in hs {
            if let (Some(n), Some(v)) = (
                h.get("name").and_then(Value::as_str),
                h.get("value").and_then(Value::as_str),
            ) {
                out.insert(n.to_lowercase(), v.to_string());
            }
        }
    }
    out
}

/// Same map from a bare PAYLOAD object (a thread's per-message payloads have
/// no `/payload` prefix — `header_map` above reads a full message resource).
/// The Message-ID header of each message in a Gmail thread resource, in order.
pub fn message_ids_of(thread: &Value) -> Vec<String> {
    thread
        .get("messages")
        .and_then(Value::as_array)
        .map(|ms| {
            ms.iter()
                .filter_map(|m| header_map_of(m.get("payload").unwrap_or(&Value::Null)).get("message-id").cloned())
                .map(|id| id.trim().to_string())
                .filter(|id| !id.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn header_map_of(payload: &Value) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(hs) = payload.get("headers").and_then(Value::as_array) {
        for h in hs {
            if let (Some(n), Some(v)) = (
                h.get("name").and_then(Value::as_str),
                h.get("value").and_then(Value::as_str),
            ) {
                out.insert(n.to_lowercase(), v.to_string());
            }
        }
    }
    out
}

/// Gmail sends `internalDate` as a STRING of epoch millis; python coerced
/// with int(). Accept both encodings.
fn internal_date(msg: &Value) -> i64 {
    match msg.get("internalDate") {
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        _ => 0,
    }
}

/// Python `_gmail_decode_body`: recursively extract (html, text) from a
/// message payload — first text/html and first text/plain part win.
fn decode_body(payload: &Value) -> (String, String) {
    let mime = payload
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("");
    let data = |p: &Value| -> String {
        let d = p
            .pointer("/body/data")
            .and_then(Value::as_str)
            .unwrap_or("");
        if d.is_empty() {
            return String::new();
        }
        base64url_decode(d)
            .map(|b| String::from_utf8_lossy(&b).to_string())
            .unwrap_or_default()
    };
    if mime == "text/html" {
        return (data(payload), String::new());
    }
    if mime == "text/plain" {
        return (String::new(), data(payload));
    }
    let mut html = String::new();
    let mut text = String::new();
    if let Some(parts) = payload.get("parts").and_then(Value::as_array) {
        for part in parts {
            let (h, t) = decode_body(part);
            if !h.is_empty() && html.is_empty() {
                html = h;
            }
            if !t.is_empty() && text.is_empty() {
                text = t;
            }
        }
    }
    (html, text)
}

/// "content" for anything a reader should look at; "signature" for a small
/// inline image (logos, spacers, social icons), under 20 KB.
pub fn attachment_kind(mime: &str, size: i64, inline: bool) -> &'static str {
    if inline && mime.starts_with("image/") && size < 20_000 {
        "signature"
    } else {
        "content"
    }
}

/// Walk a full-format message payload and list its attachments (parts that carry
/// a non-empty `filename`). Each entry names the filename, mime type, size and
/// the Gmail `attachmentId` (fetchable at
/// `/messages/{id}/attachments/{attachmentId}`). Used by the read-one endpoint
/// (AMUX-3354/proseware): a snippet-only read hid attachments entirely.
pub fn collect_attachments(payload: &Value) -> Vec<Value> {
    fn header(node: &Value, name: &str) -> String {
        node.get("headers")
            .and_then(Value::as_array)
            .and_then(|hs| {
                hs.iter()
                    .find(|h| {
                        h.get("name")
                            .and_then(Value::as_str)
                            .is_some_and(|n| n.eq_ignore_ascii_case(name))
                    })
                    .and_then(|h| h.get("value").and_then(Value::as_str))
            })
            .unwrap_or("")
            .to_string()
    }
    fn walk(node: &Value, out: &mut Vec<Value>) {
        let filename = node.get("filename").and_then(Value::as_str).unwrap_or("");
        if !filename.is_empty() {
            // `filename` is set on INLINE images too (signature logos, cid: images
            // in the HTML), so "has a filename" is not "is a real attachment"
            // (proseware, AMUX-3354: 9 of 13 parts were one repeated inline logo).
            // Inline iff Content-Disposition says so, or it is absent but the part
            // carries a Content-ID the HTML body references.
            let disp = header(node, "Content-Disposition").to_lowercase();
            let inline = disp.contains("inline")
                || (!disp.contains("attachment") && !header(node, "Content-ID").is_empty());
            out.push(json!({
                "filename": filename,
                "mime_type": node.get("mimeType").and_then(Value::as_str).unwrap_or(""),
                "size": node.pointer("/body/size").and_then(Value::as_i64).unwrap_or(0),
                "attachment_id": node.pointer("/body/attachmentId").and_then(Value::as_str).unwrap_or(""),
                "inline": inline,
                // INLINE IS NOT "IGNORE" (owner, 2026-09-25: a customer's
                // iPhone email carried 9 wheel photos, all inline, and a
                // worker said it had no images). Phones send photos inline;
                // what is noise is a small signature graphic. `kind` says which
                // so a reader need not guess from `inline`.
                "kind": attachment_kind(
                    node.get("mimeType").and_then(Value::as_str).unwrap_or(""),
                    node.pointer("/body/size").and_then(Value::as_i64).unwrap_or(0),
                    inline,
                ),
                // Gmail puts a SMALL part's bytes here instead of behind an
                // attachmentId; without this those parts could never be read.
                // Stripped before the response by `save_attachments`.
                "_data": node.pointer("/body/data").and_then(Value::as_str).unwrap_or(""),
            }));
        }
        if let Some(parts) = node.get("parts").and_then(Value::as_array) {
            for p in parts {
                walk(p, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(payload, &mut out);
    out
}

// ---------------------------------------------------------------------------
// Send-audit ledger (Python `_email_log` / GET /api/email/log, AMUX-1897)
// ---------------------------------------------------------------------------

pub fn email_log_path(home: &Path) -> PathBuf {
    home.join("logs").join("email-sent.jsonl")
}

/// Append one JSON audit record per SENT email. Fail-safe: a logging error
/// must never break or block a send (Python parity). Only sends through
/// this API appear here.
pub fn email_log(home: &Path, mut record: Value) {
    // The trace the send ran under (api/trace.rs), so a sent email joins the
    // rest of its unit of work.
    if record.get("trace_id").is_none() {
        if let Some(t) = crate::api::trace::current() {
            record["trace_id"] = json!(t.trace_id);
            record["span_id"] = json!(t.span_id);
        }
    }
    // Who was behind the request, where they were, and whether the owner's
    // credential came through a worker (api/attribution.rs). The address stays
    // in the ledger: workers read this log.
    if let Some(w) = crate::api::attribution::current() {
        if let Some(d) = w.client.as_ref().map(|c| c.device.as_str()).filter(|d| !d.is_empty()) {
            record["client"] = json!({ "device": d });
        }
        record["by_verified"] = json!(w.principal.actor != "anonymous");
        if w.principal.actor == "owner" {
            if let Some(c) = &w.principal.claimed {
                record["decided_through"] = json!(c);
            }
        }
    }
    let mut write = || -> std::io::Result<()> {
        if record.get("ts").is_none() {
            record["ts"] =
                json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true));
        }
        let p = email_log_path(home);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)?;
        writeln!(f, "{record}")?;
        Ok(())
    };
    let _ = write();
}

/// Read the ledger (GET /api/email/log): `days` window, `limit` cap,
/// optional session filter (`unattributed` matches records sent without the
/// header). Response shape identical to Python.
/// Did this row's email actually DEPART? (AF-538)
///
/// The ledger records an attempt and a departure in the same stream, and until
/// now the ONLY thing separating them was the ABSENCE of a `blocked` key. That
/// is the one shape a defensive reader never probes: `row.get("blocked")` on a
/// departed row returns None, correctly, and `row.get("delivered")` returned
/// None on BOTH, so nobody reached for it. Four consumers across three lanes got
/// it wrong independently, and one of them recorded a lead as contacted who had
/// received nothing.
///
/// DERIVED AT READ TIME, deliberately, and this is the whole design. A field
/// stamped at write time would be absent on every historical row, and absent is
/// falsy, so the entire backlog would read as NOT delivered — the exact
/// inversion, silently, on the population nobody checks (gtm-ticker's point, and
/// it is the difference between the fix and the same bug one layer down).
///
/// Measured over the live store, 500 rows / 90 days, the four arms partition it
/// exactly: 382 departed, 18 approved-then-departed, 63 parked, 37 rejected, and
/// ZERO carrying none of the discriminators. The `unknown` arm has never fired;
/// it exists so that if it ever does, the count in the envelope says so rather
/// than the row quietly reading as not-delivered.
pub fn row_delivered(rec: &Value) -> (bool, &'static str) {
    // A refusal writes `via: "refused"` AND `refused: true`, so it has a `via`
    // and must be checked BEFORE the via arm or it reads as a departure.
    if rec.get("refused").and_then(Value::as_bool) == Some(true)
        || rec.get("via").and_then(Value::as_str) == Some("refused")
    {
        return (false, "refused");
    }
    if rec.get("rejected").and_then(Value::as_bool) == Some(true) {
        return (false, "rejected");
    }
    if rec
        .get("blocked")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return (false, "parked");
    }
    match rec.get("via").and_then(Value::as_str) {
        Some(v) if !v.trim().is_empty() => (true, "departed"),
        _ => (false, "unknown"),
    }
}

pub fn read_email_log(home: &Path, days: i64, limit: usize, session_filter: &str) -> Value {
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(days))
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let mut out: Vec<Value> = Vec::new();
    if let Ok(content) = std::fs::read_to_string(email_log_path(home)) {
        for line in content.lines() {
            let Ok(mut rec) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let ts = rec.get("ts").and_then(Value::as_str).unwrap_or("");
            if ts < cutoff.as_str() {
                continue;
            }
            let rsess = match rec.get("session").and_then(Value::as_str) {
                Some(s) if !s.is_empty() => s.to_string(),
                _ => "unattributed".to_string(),
            };
            if !session_filter.is_empty() && rsess != session_filter {
                continue;
            }
            rec["session"] = json!(rsess);
            out.push(rec);
        }
    }
    let total = out.len();
    let mut keep: Vec<Value> = out.iter().rev().take(limit).cloned().collect();
    // Every row carries the verdict, on BOTH shapes, so a naive read is right by
    // default and a wrong one is a missing key rather than a silent None.
    let mut undetermined = 0usize;
    let mut departed = 0usize;
    for rec in &mut keep {
        let (ok, why) = row_delivered(rec);
        if why == "unknown" {
            undetermined += 1;
        }
        if ok {
            departed += 1;
        }
        rec["delivered"] = json!(ok);
        rec["delivered_reason"] = json!(why);
    }
    json!({
        "count": keep.len(),
        "days": days,
        // AF-538 constraint 7: 500 is a HARD CAP, not a default, and `count`
        // agreed with the truncation — so the number confirmed the wrong answer
        // and the only way to find the ceiling was to ask twice and notice it
        // stopped moving. In the BODY, not a header: every consumer of this
        // endpoint pipes the body into python, where a header cannot reach them.
        "total": total,
        "truncated": total > keep.len(),
        "delivered_count": departed,
        // Has never been non-zero. If it is, the derivation has met a row shape
        // it cannot classify, and that must be visible beside the answer rather
        // than collapsing into `delivered: false`.
        "undetermined": undetermined,
        "log": keep,
    })
}

// ---------------------------------------------------------------------------
// Tests — fixtures + mocked transport only, no network, no live files.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    /// mxp-brand-a-day, 12-08: a pool follow-up landed in its own thread at
    /// the recipient. The thread's Message-IDs, oldest first, are what its
    /// In-Reply-To and References are built from.
    #[test]
    fn a_threads_message_ids_are_read_oldest_first_and_blanks_dropped() {
        let t = serde_json::json!({"messages": [
            {"payload": {"headers": [{"name": "Message-ID", "value": " <a1@mail.gmail.com> "}]}},
            {"payload": {"headers": [{"name": "Subject", "value": "Re: x"}]}},
            {"payload": {"headers": [{"name": "message-id", "value": "<b2@mail.gmail.com>"}]}}
        ]});
        assert_eq!(super::message_ids_of(&t), vec!["<a1@mail.gmail.com>".to_string(), "<b2@mail.gmail.com>".to_string()]);
        assert!(super::message_ids_of(&serde_json::json!({"error": "x"})).is_empty());
        let raw = super::build_rfc822(&super::MimeSpec { from: "a@x.io", to: "b@y.io", cc: "", subject: "Re: x",
            in_reply_to: "<b2@mail.gmail.com>", references: "<a1@mail.gmail.com> <b2@mail.gmail.com>",
            plain: "hi", html: "", boundary: "bnd", attachments: &[], extra_headers: &[] });
        assert!(raw.contains("In-Reply-To: <b2@mail.gmail.com>") && raw.contains("References: <a1@mail.gmail.com> <b2@mail.gmail.com>"), "{raw}");
    }

    use super::*;

    /// AF-538. The four arms measured over the live store, 500 rows / 90 days:
    /// 382 departed, 18 approved-then-departed, 63 parked, 37 rejected, ZERO
    /// with no discriminator. Each arm is asserted, because a rule that only
    /// ever sees one shape is not a rule.
    #[test]
    fn every_ledger_row_shape_gets_a_delivery_verdict() {
        // Departure: the 310-row shape.
        let dep = json!({"via":"gmail","thread_id":"t","body_chars":42,"endpoint":"send"});
        assert_eq!(row_delivered(&dep), (true, "departed"));

        // Approved, then departed: carries approval_id AND via. Must NOT be
        // read as a park just because an approval was involved.
        let app = json!({"via":"gmail","approved":true,"approval_id":"apr_1","thread_id":"t"});
        assert_eq!(row_delivered(&app), (true, "departed"));

        // Park: the shape that four consumers read as a send.
        let park = json!({"blocked":"approval_required","approval_id":"apr_1","endpoint":"send"});
        assert_eq!(row_delivered(&park), (false, "parked"));

        // Rejected by a human: no via, no blocked.
        let rej = json!({"rejected":true,"rejected_by":"dashboard","approval_id":"apr_1"});
        assert_eq!(row_delivered(&rej), (false, "rejected"));
    }

    /// A refusal carries `via: "refused"` AND `refused: true`, so it HAS a via
    /// and reads as a departure if the via arm runs first. Ordering, asserted.
    #[test]
    fn a_refusal_is_not_a_departure_even_though_it_carries_a_via() {
        let by_flag = json!({"via":"refused","refused":true,"endpoint":"send"});
        assert_eq!(row_delivered(&by_flag), (false, "refused"));
        // Either marker alone is enough; neither is load-bearing on the other.
        assert_eq!(row_delivered(&json!({"via":"refused"})), (false, "refused"));
        assert_eq!(
            row_delivered(&json!({"refused":true,"via":"gmail"})),
            (false, "refused"),
            "the explicit flag must win over a via that says otherwise"
        );
    }

    /// The arm that has never fired. It must NOT collapse into a plain
    /// `delivered: false`, because that is indistinguishable from a real park
    /// and is the direction that loses information silently (ethos rule 4).
    #[test]
    fn a_row_with_no_discriminator_is_unknown_and_not_quietly_undelivered() {
        let (ok, why) = row_delivered(&json!({"endpoint":"send","ts":"2026-01-01"}));
        assert!(!ok);
        assert_eq!(
            why, "unknown",
            "an unclassifiable row must say so, not read as parked"
        );
        // An empty via is not a departure either.
        assert_eq!(row_delivered(&json!({"via":"  "})), (false, "unknown"));
        // ...and a blank `blocked` is not a park.
        assert_eq!(
            row_delivered(&json!({"blocked":"","via":"gmail"})),
            (true, "departed")
        );
    }

    /// The envelope must disclose its own truncation. 500 is a HARD CAP and
    /// `count` agreed with it, so the number confirmed the wrong answer.
    #[test]
    fn the_envelope_says_when_it_truncated_and_how_many_it_had() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("logs")).unwrap();
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let mut lines = String::new();
        // A MIX, deliberately. A fixture of departures only lets `delivered = true`
        // and `reason = "departed"` be hardcoded and still pass — measured: both
        // mutations survived until this fixture stopped being uniform.
        for i in 0..7 {
            lines.push_str(&format!(
                "{}
",
                json!({"ts": now, "via":"gmail", "session":"s", "id": i})
            ));
        }
        for i in 7..10 {
            lines.push_str(&format!(
                "{}
",
                json!({"ts": now, "blocked":"approval_required", "session":"s", "id": i})
            ));
        }
        std::fs::write(email_log_path(dir.path()), lines).unwrap();

        let all = read_email_log(dir.path(), 7, 100, "");
        assert_eq!(all["total"], json!(10));
        assert_eq!(
            all["truncated"],
            json!(false),
            "not truncated when the limit is not reached"
        );
        assert_eq!(
            all["delivered_count"],
            json!(7),
            "3 of the 10 are parks, not sends"
        );
        let parked = all["log"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["delivered"] == json!(false))
            .count();
        assert_eq!(
            parked, 3,
            "each park carries its OWN delivered:false, not just a count"
        );
        assert_eq!(all["undetermined"], json!(0));

        let cut = read_email_log(dir.path(), 7, 3, "");
        assert_eq!(cut["count"], json!(3));
        assert_eq!(
            cut["total"],
            json!(10),
            "total must survive the limit, or truncation is invisible"
        );
        assert_eq!(cut["truncated"], json!(true));
        // And every returned row carries the verdict, not just the envelope.
        for r in cut["log"].as_array().unwrap() {
            assert_eq!(
                r["delivered"],
                json!(false),
                "newest-first, so a limit of 3 returns the parks"
            );
            assert_eq!(r["delivered_reason"], json!("parked"));
        }
    }

    /// AMUX-3203 / amux-cloud 2026-08-16: the alert email picked the FIRST-
    /// ALPHABETICAL account, whose refresh_token was dead, while a fresh account
    /// existed, so a live cloud outage paged nobody. Freshness ordering must put
    /// the newest-token account first and, crucially, must NOT pick the first-
    /// alphabetical account when that is the stale one.
    #[test]
    fn accounts_by_freshness_prefers_the_newest_token_over_first_alphabetical() {
        let dir = tempfile::tempdir().unwrap();
        let tok = dir.path().join("gmail-tokens");
        std::fs::create_dir_all(&tok).unwrap();
        for a in [
            "home@example.com",
            "owner@mixpeek.com",
            "info@mixpeek.com",
        ] {
            std::fs::write(tok.join(format!("{a}.json")), "{}").unwrap();
        }
        // touch -t [[CC]YY]MMDDhhmm: home stale (Jul), owner newest (Aug 16).
        let set = |name: &str, stamp: &str| {
            std::process::Command::new("touch")
                .args([
                    "-t",
                    stamp,
                    tok.join(format!("{name}.json")).to_str().unwrap(),
                ])
                .status()
                .unwrap();
        };
        set("home@example.com", "202607160000");
        set("info@mixpeek.com", "202608150000");
        set("owner@mixpeek.com", "202608161200");

        let order = connected_accounts_by_freshness_in(dir.path());
        assert_eq!(
            order.first().map(String::as_str),
            Some("owner@mixpeek.com"),
            "newest first: {order:?}"
        );
        assert_eq!(
            order.last().map(String::as_str),
            Some("home@example.com"),
            "stale last: {order:?}"
        );
        // The incident, made explicit: first-alphabetical IS the dead account, and
        // freshness ordering must not pick it.
        let mut alpha = order.clone();
        alpha.sort();
        assert_eq!(
            alpha.first().map(String::as_str),
            Some("home@example.com")
        );
        assert_ne!(
            order.first(),
            alpha.first(),
            "freshness must not pick the dead first-alphabetical account"
        );

        // Age helper: None with no accounts, small for a just-written token.
        assert_eq!(
            newest_token_age_secs_in(&dir.path().join("nope"), std::time::SystemTime::now()),
            None
        );
    }

    #[test]
    fn base64_vectors() {
        // RFC 4648 vectors.
        assert_eq!(base64_std(b""), "");
        assert_eq!(base64_std(b"f"), "Zg==");
        assert_eq!(base64_std(b"fo"), "Zm8=");
        assert_eq!(base64_std(b"foo"), "Zm9v");
        assert_eq!(base64_std(b"foobar"), "Zm9vYmFy");
        // urlsafe alphabet: 0xfb 0xff -> "-_8=" (would be "+/8=" in std).
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8=");
        assert_eq!(base64url_nopad(&[0xfb, 0xff]), "-_8");
        // round trip
        let data = b"amux \xf0\x9f\x93\xa7 bytes";
        assert_eq!(base64url_decode(&base64url(data)).unwrap(), data.to_vec());
    }

    #[test]
    fn html_escape_matches_python_quote_true() {
        assert_eq!(
            html_escape(r#"<a href="x">&'b'</a>"#),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#x27;b&#x27;&lt;/a&gt;"
        );
    }

    #[test]
    fn sig_html_to_text_keeps_breaks_drops_tags() {
        let sig = "<div><b>Ethan</b><br>Founder, Mixpeek</div><p>ethan&amp;co</p>";
        assert_eq!(sig_html_to_text(sig), "Ethan\nFounder, Mixpeek\nethan&co");
        assert_eq!(sig_html_to_text(""), "");

        // THE REAL SIGNATURE, not a convenient one (owner, 2026-08-24:
        // "formatting wasn't retained"). Lifted from the sent MIME of the
        // wingtip reply — Gmail's editor puts an inline style on EVERY break,
        // and the old `<\s*br\s*/?>` matched none of them, so they fell through
        // to the tag stripper and were deleted.
        //
        // The bare-`<br>` fixture above passed the whole time. It is convenient
        // precisely because it lacks the property that made the incident.
        let real = concat!(
            r#"Alex Owner<br>Founder &amp; CEO @ "#,
            r#"<a href="https://mixpeek.com/" style="font-size:13px">Mixpeek</a> "#,
            r#"<br style="color:rgb(213,218,222);font-size:13px">"#,
            r#"<br style="color:rgb(213,218,222);font-size:13px">"#,
            r#"<a href="https://www.linkedin.com/in/ethansteininger/" style="font-size:13px">LinkedIn</a>"#,
            r#"<br style="color:rgb(213,218,222);font-size:13px">"#,
            r#"<a href="https://calendly.com/mixpeek" style="font-size:13px">Schedule time with me</a>"#,
        );
        let txt = sig_html_to_text(real);
        assert!(
            !txt.contains("LinkedInSchedule"),
            "the exact string a customer received: two link labels concatenated because the \
             styled <br> between them was dropped: {txt:?}"
        );
        assert!(
            txt.contains("Mixpeek") && txt.contains("LinkedIn") && txt.contains("Schedule time"),
            "every label must survive — the fix must not trade a lost break for lost text: {txt:?}"
        );
        // Pinned as the exact rendering rather than a line count, because my
        // first draft asserted 4 and the truth is 5: the doubled `<br><br>`
        // between the title and the links becomes a real BLANK line, which is
        // correct and which `lines()` counts. The code was right and the
        // expectation was wrong, so the expectation moved.
        assert_eq!(
            txt, "Alex Owner\nFounder & CEO @ Mixpeek\n\nLinkedIn\nSchedule time with me",
            "the whole point is the shape, so assert the shape: {txt:?}"
        );

        // The boundary that keeps the widened pattern honest: `<br` must not
        // swallow a tag that merely starts with those letters.
        assert_eq!(
            sig_html_to_text("a<brother>b"),
            "ab",
            "<brother> is stripped as an unknown tag, NOT treated as a line break"
        );
        // Self-closing and upper-case with attributes, both real in the wild.
        assert_eq!(sig_html_to_text("a<BR CLASS='x'/>b"), "a\nb");
    }

    #[test]
    fn address_parsing_handles_quoted_names_and_lists() {
        assert_eq!(
            parse_addresses(r#""Howard, Mark" <mhoward@example.com>, jane@x.co, Bob <bob@y.z>"#),
            vec!["mhoward@example.com", "jane@x.co", "bob@y.z"]
        );
        assert_eq!(parse_addresses(""), Vec::<String>::new());
    }

    /// Structure must survive a client that strips CSS (owner, 2026-08-25).
    ///
    /// THE SPECIMEN: the welcome email to v.reddy@example.com rendered as a
    /// wall of text — "adtech-platform-docs You work in adtech", breaks lost
    /// mid-sentence — while its MIME was correct: 11 blank-line breaks in
    /// text/plain and `pre-wrap` with raw newlines in the HTML, both read back
    /// off the SENT message.
    ///
    /// The signature in that same message rendered correctly, and it is built
    /// from real `<br>`. One client, one message, two mechanisms, one survivor.
    ///
    /// This cell asserts on the MECHANISM rather than on the bytes, because
    /// reading the bytes back is exactly the verification that passed while the
    /// defect was live.
    #[test]
    fn html_breaks_survive_a_client_that_strips_white_space_css() {
        let (_plain, html, _) = compose_bodies("para one\n\npara two\nnext line", "");

        // A blank line is TWO breaks; a single newline is one.
        assert!(
            html.contains("para one<br><br>para two<br>next line"),
            "{html}"
        );

        // NO RAW NEWLINE SURVIVES IN THE BODY. Under `pre-wrap` a `<br>`
        // followed by a literal newline renders as TWO breaks, so keeping both
        // would double every paragraph gap on any client that DOES honour the
        // style — trading a wall of text for a sparse one.
        let body_part = html.split("</div>").next().unwrap();
        assert!(
            !body_part.contains('\n'),
            "a raw newline beside a <br> doubles the gap under pre-wrap: {body_part:?}"
        );

        // The div stays: it is the only thing carrying leading indentation,
        // which <br> cannot express.
        assert!(html.contains("white-space:pre-wrap"), "{html}");

        // AND THE PLAIN PART IS UNTOUCHED. It is the alternative a text-only
        // client renders, and it was never the broken half — changing it to
        // chase an HTML bug would break the one part that worked.
        let (plain, _, _) = compose_bodies("para one\n\npara two", "");
        assert_eq!(plain, "para one\n\npara two");
    }

    #[test]
    fn compose_bodies_escapes_and_appends_signature() {
        let (plain, html, inc) = compose_bodies("hi <b>\nline2", "<b>Sig</b>");
        assert_eq!(plain, "hi <b>\nline2\n\nSig");
        // pre-wrap AND `<br>`, with the newline REPLACED rather than kept
        // (owner, 2026-08-25). This cell used to demand the opposite — "newline
        // preserved, not <br>-ified" — and that was a reasonable reading of the
        // 2026-08-13 evidence, which was about `white-space:normal` collapsing
        // indentation. It was overturned by a rendered screenshot: a message
        // whose MIME was verifiably correct still arrived as a wall of text,
        // because the client sanitised the style. The signature in the same
        // message, built from real `<br>`, rendered fine.
        //
        // The doubling worry the old comment names is real and is why the
        // newline is REPLACED, not accompanied: `<br>` plus a literal newline
        // renders as two breaks wherever pre-wrap IS honoured.
        assert_eq!(
            html,
            "<div style=\"white-space:pre-wrap;\">hi &lt;b&gt;<br>line2</div><br><br><b>Sig</b>"
        );
        assert!(
            html.contains("pre-wrap"),
            "the div still carries indentation: {html}"
        );
        assert!(inc);
        let (plain2, html2, inc2) = compose_bodies("hi", "");
        assert_eq!(plain2, "hi");
        assert_eq!(html2, "<div style=\"white-space:pre-wrap;\">hi</div>");
        assert!(!inc2);
    }

    #[test]
    fn rfc822_with_attachment_is_multipart_mixed() {
        // AMUX-3357: attachments wrap the alternative body in a multipart/mixed.
        let att = Attachment {
            filename: "report.pdf".into(),
            content_type: "application/pdf".into(),
            data: b"PDF-BYTES".to_vec(),
        };
        let spec = MimeSpec {
            from: "a@x.com",
            to: "b@y.com",
            cc: "",
            subject: "hi",
            in_reply_to: "",
            references: "",
            plain: "hello",
            html: "<p>hello</p>",
            boundary: "=_bnd",
            attachments: std::slice::from_ref(&att),
            extra_headers: &[],
        };
        let msg = build_rfc822(&spec);
        assert!(
            msg.contains("Content-Type: multipart/mixed; boundary=\"=_bnd_mix\""),
            "{msg}"
        );
        assert!(msg.contains("Content-Type: multipart/alternative; boundary=\"=_bnd\""));
        assert!(msg.contains("Content-Disposition: attachment; filename=\"report.pdf\""));
        assert!(msg.contains("Content-Type: application/pdf; name=\"report.pdf\""));
        assert!(
            msg.contains(&base64_std(b"PDF-BYTES")),
            "attachment bytes not base64-embedded"
        );
        assert!(
            msg.trim_end().ends_with("--=_bnd_mix--"),
            "mixed container must close last: {msg}"
        );
        // A path-traversing filename is reduced to its basename in the headers.
        let att2 = Attachment {
            filename: "../../etc/passwd".into(),
            content_type: String::new(),
            data: vec![1],
        };
        let spec2 = MimeSpec {
            attachments: std::slice::from_ref(&att2),
            extra_headers: &[],
            ..spec
        };
        let msg2 = build_rfc822(&spec2);
        assert!(
            msg2.contains("filename=\"passwd\""),
            "filename must be a basename: {msg2}"
        );
        assert!(
            msg2.contains("Content-Type: application/octet-stream"),
            "empty ct -> octet-stream"
        );
    }

    #[test]
    fn collect_attachments_walks_nested_parts() {
        // AMUX-3354: a full payload's attachments are enumerated from any depth.
        let payload = json!({
            "mimeType": "multipart/mixed",
            "parts": [
                { "mimeType": "multipart/alternative", "parts": [
                    { "mimeType": "text/plain", "body": {"data": "aGk"} },
                    { "mimeType": "text/html", "body": {"data": "PHA+"} }
                ]},
                { "mimeType": "application/pdf", "filename": "report.pdf",
                  "headers": [{"name":"Content-Disposition","value":"attachment; filename=report.pdf"}],
                  "body": {"size": 1234, "attachmentId": "att-1"} },
                // A cid: signature logo — has a filename but is INLINE, not a file.
                { "mimeType": "image/png", "filename": "logo.png",
                  "headers": [{"name":"Content-ID","value":"<logo@sig>"},{"name":"Content-Disposition","value":"inline"}],
                  "body": {"size": 50, "attachmentId": "att-2"} }
            ]
        });
        let atts = collect_attachments(&payload);
        assert_eq!(atts.len(), 2);
        let pdf = atts
            .iter()
            .find(|a| a["filename"] == json!("report.pdf"))
            .unwrap();
        assert_eq!(pdf["attachment_id"], json!("att-1"));
        assert_eq!(pdf["size"], json!(1234));
        assert_eq!(pdf["inline"], json!(false), "a real file is not inline");
        let logo = atts
            .iter()
            .find(|a| a["filename"] == json!("logo.png"))
            .unwrap();
        assert_eq!(
            logo["inline"],
            json!(true),
            "a cid: signature logo is inline"
        );
        // A plain body-only message has no attachments.
        assert!(
            collect_attachments(&json!({"mimeType":"text/plain","body":{"data":"aGk"}})).is_empty()
        );
    }

    /// The owner, 2026-09-25: workers could not see images in emails. Reading a
    /// message now puts each attachment on disk with a `path` a worker can open,
    /// including small parts Gmail embeds with no attachmentId.
    #[tokio::test]
    async fn linked_gmail_reader_uses_the_committed_family_grant() {
        use crate::integrations::oauth_store;
        let home = temp_home_with_token("acct@example.com", true);
        let old: Value = serde_json::from_slice(
            &crate::integrations::secure_store::read_bytes(home.path().join("gmail-tokens/acct@example.com.json")).unwrap(),
        )
        .unwrap();
        let mut grant = old.clone();
        grant["scopes"] = json!("https://www.googleapis.com/auth/gmail.modify");
        grant["identity_unverified"] = json!(true);
        grant["expires_at"] = json!(crate::config::now_f64() + 3600.0);
        let path = oauth_store::family_path(home.path(), "google", "acct@example.com").unwrap();
        let new = oauth_store::refreshed(&grant, &json!({"access_token":"committed-family-access","refresh_token":"rotated-family-refresh"}), true).unwrap();
        oauth_store::persist_refresh(
            home.path(),
            "google",
            "acct@example.com",
            &path,
            &grant,
            new,
        )
        .unwrap();
        let http = MockHttp::new(vec![]);
        let client = GmailClient::new(http.clone(), home.path().into());
        assert_eq!(
            client.access_token("acct@example.com", None).await.unwrap(),
            "committed-family-access"
        );
        let mirror: Value = serde_json::from_slice(
            &crate::integrations::secure_store::read_bytes(home.path().join("gmail-tokens/acct@example.com.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            mirror["identity_unverified"], true,
            "identity warning must remain visible in the compatibility view"
        );
        assert!(http.calls.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_gmail_rotation_is_not_cached_or_reported_as_success() {
        use std::os::unix::fs::PermissionsExt;
        let home = temp_home_with_token("acct@example.com", false);
        let path = home.path().join("gmail-tokens/acct@example.com.json");
        let mut original: Value = serde_json::from_slice(&crate::integrations::secure_store::read_bytes(&path).unwrap()).unwrap();
        original["identity_unverified"] = json!(true);
        original["identity_unverified_why"] = json!("fixture identity probe failure");
        std::fs::write(&path, original.to_string()).unwrap();
        // Precreate the account lock, making publication the failing step.
        drop(
            crate::integrations::oauth_store::lock(home.path(), "google", "acct@example.com")
                .await
                .unwrap(),
        );
        let http = MockHttp::new(vec![
            (
                "FORM",
                "oauth2.googleapis.com/token",
                200,
                json!({"access_token":"fresh-one","refresh_token":"rotated-one"}),
            ),
            (
                "FORM",
                "oauth2.googleapis.com/token",
                200,
                json!({"access_token":"fresh-two","refresh_token":"rotated-two"}),
            ),
        ]);
        let client = GmailClient::new(http.clone(), home.path().into());
        std::fs::set_permissions(
            path.parent().unwrap(),
            std::fs::Permissions::from_mode(0o500),
        )
        .unwrap();
        let failed = client.access_token("acct@example.com", None).await;
        std::fs::set_permissions(
            path.parent().unwrap(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        assert!(
            failed.is_err(),
            "successful HTTP refresh is not a committed grant"
        );
        let retained: Value = serde_json::from_slice(&crate::integrations::secure_store::read_bytes(&path).unwrap()).unwrap();
        assert_eq!(retained, original);
        assert_eq!(
            client.access_token("acct@example.com", None).await.unwrap(),
            "fresh-two",
            "failed refresh must not enter a volatile cache"
        );
        assert_eq!(http.calls.lock().unwrap().len(), 2);
        let stored: Value = serde_json::from_slice(&crate::integrations::secure_store::read_bytes(path).unwrap()).unwrap();
        assert_eq!(stored["refresh_token"], "rotated-two");
        assert_eq!(stored["identity_unverified"], true);
        assert_eq!(
            stored["identity_unverified_why"],
            "fixture identity probe failure"
        );
    }
    #[tokio::test]
    async fn reading_a_message_saves_its_attachments_where_a_worker_can_open_them() {
        let home = tempfile::tempdir().unwrap();
        let client = GmailClient::new(MockHttp::new(vec![]), home.path().to_path_buf());
        let embedded = json!({"filename": "chart.png", "mime_type": "image/png", "size": 5,
            "attachment_id": "", "inline": false, "_data": "aGVsbG8"});
        let huge = json!({"filename": "video.mov", "mime_type": "video/quicktime",
            "size": 30 * 1024 * 1024, "attachment_id": "att-9", "inline": false, "_data": ""});
        let out = client
            .save_attachments("me@x.example", "18c0ffee", vec![embedded, huge])
            .await;
        let png = &out[0];
        let path = std::path::PathBuf::from(png["path"].as_str().expect("image saved with a path"));
        assert_eq!(crate::integrations::secure_store::read_bytes(&path).unwrap(), b"hello");
        assert!(path.starts_with(home.path().join("email-attachments")));
        assert!(
            png.get("_data").is_none(),
            "raw data must not reach the response"
        );
        assert!(out[1].get("path").is_none());
        assert!(out[1]["path_error"].as_str().unwrap().contains("25 MB"));
    }

    #[test]
    fn inline_phone_photos_are_content_and_small_logos_are_signature() {
        // John Goodman's iPhone email: 9 inline JPEG photos, ~150 KB each.
        assert_eq!(attachment_kind("image/jpeg", 157_757, true), "content");
        // The Fourthcoffee Outlook spacer: an 823-byte inline JPEG.
        assert_eq!(attachment_kind("image/jpeg", 823, true), "signature");
        assert_eq!(attachment_kind("application/pdf", 900, true), "content");
        assert_eq!(
            attachment_kind("image/png", 900, false),
            "content",
            "a real file is content"
        );
    }

    #[test]
    fn rfc822_fixture_with_threading_headers() {
        let spec = MimeSpec {
            from: "sender@example.com",
            to: "rcpt@example.org",
            cc: "cc@example.org",
            subject: "Hello",
            in_reply_to: "<orig@id>",
            references: "<root@id> <orig@id>",
            plain: "plain body",
            html: "<div>plain body</div>",
            boundary: "=_amux_test",
            attachments: &[],
            extra_headers: &[],
        };
        let msg = build_rfc822(&spec);
        let want = concat!(
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/alternative; boundary=\"=_amux_test\"\r\n",
            "To: rcpt@example.org\r\n",
            "From: sender@example.com\r\n",
            "Subject: Hello\r\n",
            "Cc: cc@example.org\r\n",
            "In-Reply-To: <orig@id>\r\n",
            "References: <root@id> <orig@id>\r\n",
            "\r\n",
            "--=_amux_test\r\n",
            "Content-Type: text/plain; charset=\"utf-8\"\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "cGxhaW4gYm9keQ==\r\n",
            "--=_amux_test\r\n",
            "Content-Type: text/html; charset=\"utf-8\"\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "PGRpdj5wbGFpbiBib2R5PC9kaXY+\r\n",
            "--=_amux_test--\r\n",
        );
        assert_eq!(msg, want);
    }

    #[test]
    fn rfc822_new_message_has_no_threading_headers() {
        let spec = MimeSpec {
            from: "a@b.c",
            to: "d@e.f",
            cc: "",
            subject: "S",
            in_reply_to: "",
            references: "",
            plain: "p",
            html: "h",
            boundary: "=_b",
            attachments: &[],
            extra_headers: &[],
        };
        let msg = build_rfc822(&spec);
        assert!(!msg.contains("In-Reply-To"));
        assert!(!msg.contains("References"));
        assert!(!msg.contains("Cc:"));
    }

    #[test]
    fn rfc822_references_defaults_to_in_reply_to() {
        let spec = MimeSpec {
            from: "a@b.c",
            to: "d@e.f",
            cc: "",
            subject: "S",
            in_reply_to: "<only@id>",
            references: "",
            plain: "p",
            html: "h",
            boundary: "=_b",
            attachments: &[],
            extra_headers: &[],
        };
        let msg = build_rfc822(&spec);
        assert!(msg.contains("References: <only@id>\r\n"), "{msg}");
    }

    #[test]
    fn non_ascii_subject_is_rfc2047_encoded() {
        assert_eq!(encode_header_value("plain"), "plain");
        assert_eq!(encode_header_value("a\r\nBcc: x@y.z"), "a  Bcc: x@y.z");
        assert_eq!(one_line("x@y.z\nBcc: q@r.s"), "x@y.z Bcc: q@r.s");
        let enc = encode_header_value("héllo");
        assert!(
            enc.starts_with("=?utf-8?b?") && enc.ends_with("?="),
            "{enc}"
        );
        assert_eq!(
            base64url_decode(&enc[10..enc.len() - 2]).unwrap(),
            "héllo".as_bytes()
        );
    }

    // ---- reply derivation -------------------------------------------------

    fn hdrs(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    const ME: &str = "owner@mixpeek.com";
    fn connected() -> Vec<String> {
        vec!["owner@mixpeek.com".into(), "info@mixpeek.com".into()]
    }

    #[test]
    fn reply_targets_external_sender_and_chains_references() {
        let h = hdrs(&[
            ("message-id", "<orig@ext>"),
            ("subject", "Deal"),
            ("from", "Prospect <p@customer.com>"),
            ("to", "owner@mixpeek.com"),
            ("references", "<root@ext>"),
        ]);
        let plan = derive_reply_plan(&h, "<orig@ext>", ME, &connected(), false, false).unwrap();
        assert_eq!(plan.to, "p@customer.com");
        assert_eq!(plan.subject, "Re: Deal");
        assert_eq!(plan.in_reply_to, "<orig@ext>");
        assert_eq!(plan.references, "<root@ext> <orig@ext>");
        assert_eq!(plan.cc, "");
    }

    #[test]
    fn reply_to_own_sent_message_goes_to_original_recipients() {
        // The reply-to-self bug: replying to our OWN sent message must
        // target the external To, not us.
        let h = hdrs(&[
            ("message-id", "<sent@us>"),
            ("subject", "Re: Deal"),
            ("from", "Us <owner@mixpeek.com>"),
            ("to", "p@customer.com, other@customer.com"),
        ]);
        let plan = derive_reply_plan(&h, "<sent@us>", ME, &connected(), false, false).unwrap();
        assert_eq!(plan.to, "p@customer.com, other@customer.com");
        // subject already Re: — not doubled.
        assert_eq!(plan.subject, "Re: Deal");
    }

    #[test]
    fn reply_all_dedupes_and_excludes_all_owned() {
        let h = hdrs(&[
            ("message-id", "<m@x>"),
            ("subject", "s"),
            ("from", "a@ext.com"),
            ("to", "owner@mixpeek.com, b@ext.com, a@ext.com"),
            ("cc", "info@mixpeek.com, c@ext.com, teammate@trymixpeek.com"),
        ]);
        let plan = derive_reply_plan(&h, "<m@x>", ME, &connected(), true, false).unwrap();
        assert_eq!(plan.to, "a@ext.com, b@ext.com, c@ext.com");
    }

    #[test]
    fn no_external_recipient_is_a_hard_error_with_pythons_message() {
        let h = hdrs(&[
            ("message-id", "<m@x>"),
            ("subject", "s"),
            ("from", "owner@mixpeek.com"),
            ("to", "info@mixpeek.com"),
        ]);
        let err = derive_reply_plan(&h, "<m@x>", ME, &connected(), false, false).unwrap_err();
        assert!(
            err.starts_with("no external recipient on this thread (would email ourselves)"),
            "{err}"
        );
        assert!(err.contains("allow_self"), "{err}");
    }

    #[test]
    fn allow_self_enables_owned_account_threading_test() {
        let h = hdrs(&[
            ("message-id", "<m@x>"),
            ("subject", "s"),
            ("from", "info@mixpeek.com"),
            ("to", "owner@mixpeek.com"),
        ]);
        let plan = derive_reply_plan(&h, "<m@x>", ME, &connected(), false, true).unwrap();
        assert_eq!(plan.to, "info@mixpeek.com"); // the other owned account, never the sender
    }

    #[test]
    fn allow_self_works_when_the_only_party_is_the_sending_account() {
        let h = hdrs(&[
            ("message-id", "<m@x>"),
            ("subject", "s"),
            ("from", ME),
            ("to", ME),
        ]);
        assert!(
            derive_reply_plan(&h, "<m@x>", ME, &connected(), false, false).is_err(),
            "without the opt-in it stays refused"
        );
        let plan = derive_reply_plan(&h, "<m@x>", ME, &connected(), false, true).unwrap();
        assert_eq!(
            plan.to, ME,
            "the opt-in the refusal names must be able to succeed"
        );
        assert_eq!(plan.subject, "Re: s");
    }

    #[test]
    fn missing_angle_bracket_gets_pythons_exact_fixup() {
        let h = hdrs(&[
            ("subject", "s"),
            ("from", "x@ext.com"),
            ("message-id", "bare@id>"),
        ]);
        let plan = derive_reply_plan(&h, "bare@id>", ME, &connected(), false, false).unwrap();
        // Python wraps unconditionally when no leading '<' (amux-server.py:26957
        // f"<{id}>"), so a trailing '>' doubles. Parity beats prettiness: the
        // doubled form is what the Python server puts on the wire today.
        assert_eq!(plan.in_reply_to, "<bare@id>>");
    }

    // ---- mocked transport: token refresh + API flows ----------------------

    /// Scripted transport: matches on URL substrings, records every call.
    struct MockHttp {
        calls: Mutex<Vec<(String, String, Option<Value>)>>,
        /// (method, url_substring, status, response) — first match wins,
        /// single-use entries pop so a retry can get a different answer.
        script: Mutex<Vec<(String, String, u16, Value)>>,
    }

    impl MockHttp {
        fn new(script: Vec<(&str, &str, u16, Value)>) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                script: Mutex::new(
                    script
                        .into_iter()
                        .map(|(m, u, s, v)| (m.to_string(), u.to_string(), s, v))
                        .collect(),
                ),
            })
        }
        fn answer(
            &self,
            method: &str,
            url: &str,
            body: Option<&Value>,
        ) -> Result<(u16, Value), String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.into(), url.into(), body.cloned()));
            let mut script = self.script.lock().unwrap();
            if let Some(pos) = script
                .iter()
                .position(|(m, sub, _, _)| m == method && url.contains(sub.as_str()))
            {
                let (_, _, status, v) = script.remove(pos);
                return Ok((status, v));
            }
            Err(format!("mock has no answer for {method} {url}"))
        }
    }

    #[async_trait]
    impl HttpTransport for MockHttp {
        async fn get(&self, url: &str, _bearer: Option<&str>) -> Result<(u16, Value), String> {
            self.answer("GET", url, None)
        }
        async fn post_json(
            &self,
            url: &str,
            _bearer: Option<&str>,
            body: &Value,
        ) -> Result<(u16, Value), String> {
            self.answer("POST", url, Some(body))
        }
        async fn post_form(
            &self,
            url: &str,
            form: &[(String, String)],
        ) -> Result<(u16, Value), String> {
            let v = Value::Object(
                form.iter()
                    .map(|(k, val)| (k.clone(), json!(val)))
                    .collect(),
            );
            self.answer("FORM", url, Some(&v))
        }
        async fn post_raw(
            &self,
            url: &str,
            _bearer: Option<&str>,
            _content_type: &str,
            body: String,
        ) -> Result<(u16, String), String> {
            // Scripted like every other verb; the multipart RESPONSE rides in
            // the script's Value as a plain string.
            let (st, v) = self.answer("RAW", url, Some(&Value::String(body)))?;
            Ok((
                st,
                v.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string()),
            ))
        }
    }

    /// Temp home with a synthetic token file. PLACEHOLDER strings only — no
    /// credential values anywhere in tests.
    fn temp_home_with_token(account: &str, with_access_token: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join("gmail-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        let mut tf = json!({
            "refresh_token": "PLACEHOLDER_REFRESH",
            "token_uri": "https://oauth2.googleapis.com/token",
            "client_id": "PLACEHOLDER_CLIENT_ID",
            "client_secret": "PLACEHOLDER_CLIENT_SECRET",
        });
        if with_access_token {
            tf["token"] = json!("PLACEHOLDER_STALE_ACCESS");
        }
        std::fs::write(tokens.join(format!("{account}.json")), tf.to_string()).unwrap();
        dir
    }

    /// AF-117. Google MAY return a new `refresh_token` on a refresh, and doing
    /// so invalidates the one you presented. Persisting the old one means the
    /// NEXT refresh presents a dead credential, fails `invalid_grant`, and the
    /// account needs a human in a browser. That is the recorded failure on
    /// hello@amux.io: every /api/email/* call for it 502ing on exactly that
    /// error.
    #[tokio::test]
    async fn a_rotated_refresh_token_is_persisted_instead_of_the_one_we_sent() {
        let home = temp_home_with_token("acct@example.com", false);
        let http = MockHttp::new(vec![
            (
                "FORM",
                "oauth2.googleapis.com/token",
                200,
                json!({ "access_token": "FRESH", "refresh_token": "ROTATED_RT", "expires_in": 3599 }),
            ),
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        let _ = client.get_signature("acct@example.com").await;

        // We must have PRESENTED the stored one...
        let calls = http.calls.lock().unwrap();
        let form = calls[0].2.as_ref().unwrap();
        assert_eq!(form["refresh_token"], json!("PLACEHOLDER_REFRESH"));
        drop(calls);

        // ...and PERSISTED the rotated one. Writing back what we sent is the bug.
        let persisted: Value = serde_json::from_str(
            &crate::integrations::secure_store::read_string(
                home.path()
                    .join("gmail-tokens")
                    .join("acct@example.com.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            persisted["refresh_token"],
            json!("ROTATED_RT"),
            "the rotated token must survive, or the next refresh presents a dead one: {persisted}"
        );
        assert_eq!(persisted["token"], json!("FRESH"));
    }

    /// The other direction, and it is the one a careless fix breaks: Google
    /// OMITS `refresh_token` from most refresh responses. Treating absent as
    /// empty would delete a working credential on every single refresh — a
    /// worse bug than the one being fixed, and it would look like the account
    /// spontaneously disconnecting.
    #[tokio::test]
    async fn an_absent_refresh_token_keeps_the_stored_one_rather_than_clearing_it() {
        for resp in [
            json!({ "access_token": "FRESH", "expires_in": 3599 }),
            json!({ "access_token": "FRESH", "refresh_token": "", "expires_in": 3599 }),
            json!({ "access_token": "FRESH", "refresh_token": "   ", "expires_in": 3599 }),
        ] {
            let home = temp_home_with_token("acct@example.com", false);
            let http = MockHttp::new(vec![
                ("FORM", "oauth2.googleapis.com/token", 200, resp.clone()),
                ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            ]);
            let client = GmailClient::new(http.clone(), home.path().to_path_buf());
            let _ = client.get_signature("acct@example.com").await;
            let persisted: Value = serde_json::from_str(
                &crate::integrations::secure_store::read_string(
                    home.path()
                        .join("gmail-tokens")
                        .join("acct@example.com.json"),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(
                persisted["refresh_token"],
                json!("PLACEHOLDER_REFRESH"),
                "absent/blank must KEEP the stored credential, not clear it. response={resp}"
            );
        }
    }

    /// The token file is the only copy of the refresh token and both servers
    /// read it. `fs::write` opens O_TRUNC, so an interrupted write leaves it
    /// short — and this box's auto-builder restarts the server on every landed
    /// commit. `rename(2)` means a reader sees the old bytes or the new ones.
    #[test]
    fn the_token_file_is_replaced_atomically_and_leaves_no_temp_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("acct@example.com.json");

        // Creates the directory it needs.
        GmailClient::write_token_file_atomically(&path, r#"{"token":"one"}"#).unwrap();
        assert_eq!(
            crate::integrations::secure_store::read_string(&path).unwrap(),
            r#"{"token":"one"}"#
        );

        // Replaces without leaving the sibling temp file behind — a stray
        // `.acct@example.com.json.tmp` holding a refresh token would be a
        // credential copy nobody knows about.
        GmailClient::write_token_file_atomically(&path, r#"{"token":"two"}"#).unwrap();
        assert_eq!(
            crate::integrations::secure_store::read_string(&path).unwrap(),
            r#"{"token":"two"}"#
        );
        let leftovers: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn token_refresh_posts_correct_form_and_persists() {
        let home = temp_home_with_token("acct@example.com", false);
        let http = MockHttp::new(vec![
            (
                "FORM",
                "oauth2.googleapis.com/token",
                200,
                json!({ "access_token": "FRESH", "expires_in": 3599 }),
            ),
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        // get_signature forces one authenticated call -> refresh first.
        let sig = client.get_signature("acct@example.com").await;
        assert_eq!(sig, "");
        let calls = http.calls.lock().unwrap();
        let (_, _, form) = &calls[0];
        let form = form.as_ref().unwrap();
        assert_eq!(form["grant_type"], json!("refresh_token"));
        assert_eq!(form["refresh_token"], json!("PLACEHOLDER_REFRESH"));
        assert_eq!(form["client_id"], json!("PLACEHOLDER_CLIENT_ID"));
        assert_eq!(form["client_secret"], json!("PLACEHOLDER_CLIENT_SECRET"));
        // Refreshed token persisted back in Python's file shape.
        let persisted: Value = serde_json::from_str(
            &crate::integrations::secure_store::read_string(
                home.path()
                    .join("gmail-tokens")
                    .join("acct@example.com.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(persisted["token"], json!("FRESH"));
        assert_eq!(persisted["refresh_token"], json!("PLACEHOLDER_REFRESH"));
    }

    #[tokio::test]
    async fn stale_access_token_is_refreshed_on_401_and_retried() {
        let home = temp_home_with_token("acct@example.com", true);
        let http = MockHttp::new(vec![
            // First API call uses the stale stored token -> 401.
            (
                "POST",
                "/messages/send",
                401,
                json!({ "error": { "code": 401 } }),
            ),
            (
                "FORM",
                "oauth2.googleapis.com/token",
                200,
                json!({ "access_token": "FRESH2" }),
            ),
            // Retry succeeds.
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "m1", "threadId": "t1" }),
            ),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        let res = client
            .compose_send(
                "acct@example.com",
                "x@ext.com",
                "S",
                "B",
                "",
                "",
                "",
                "",
                false,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["id"], json!("m1"));
        assert_eq!(res["thread_id"], json!("t1"));
        assert_eq!(res["signature_included"], json!(false));
        // Exactly one refresh happened, after the 401.
        let calls = http.calls.lock().unwrap();
        let kinds: Vec<&str> = calls.iter().map(|(m, _, _)| m.as_str()).collect();
        assert_eq!(kinds, vec!["POST", "FORM", "POST"]);
    }

    #[tokio::test]
    async fn invalid_grant_surfaces_in_the_error_text() {
        let home = temp_home_with_token("acct@example.com", false);
        let http = MockHttp::new(vec![(
            "FORM",
            "oauth2.googleapis.com/token",
            400,
            json!({ "error": "invalid_grant", "error_description": "Token has been revoked." }),
        )]);
        let client = GmailClient::new(http, home.path().to_path_buf());
        let err = client
            .compose_send(
                "acct@example.com",
                "x@ext.com",
                "S",
                "B",
                "",
                "",
                "",
                "",
                false,
                &[],
            )
            .await
            .unwrap_err();
        assert!(err.contains("invalid_grant"), "{err}");
    }

    /// AF-1742: the events reader asked Google every minute for a grant it had
    /// already rejected. The second read inside the hour must not call Google.
    #[tokio::test]
    async fn a_rejected_grant_is_not_refreshed_again_within_the_hour() {
        let home = temp_home_with_token("acct@example.com", false);
        let http = MockHttp::new(vec![
            ("FORM", "oauth2.googleapis.com/token", 400,
                json!({ "error": "invalid_grant", "error_description": "Bad Request" })),
            ("FORM", "oauth2.googleapis.com/token", 400,
                json!({ "error": "invalid_grant", "error_description": "Bad Request" })),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        let first = client.access_token("acct@example.com", None).await.unwrap_err();
        assert!(first.starts_with("token refresh failed (400)"), "{first}");
        let second = client.access_token("acct@example.com", None).await.unwrap_err();
        assert!(second.starts_with(google_grant::PARKED_PREFIX) && second.contains("invalid_grant"), "{second}");
        let forms = http.calls.lock().unwrap().iter().filter(|(m, _, _)| m == "FORM").count();
        assert_eq!(forms, 1, "the parked grant was presented to Google again");
        let rec = google_grant::public_record(home.path(), "acct@example.com", crate::config::now_f64());
        assert_eq!(rec["last_refresh_error"]["error_description"], json!("Bad Request"));
        assert!(rec["parked_since"].is_number(), "{rec}");
    }

    #[test]
    fn from_header_names_the_sender_and_falls_back_to_the_address() {
        assert_eq!(
            format_from("Alex Owner", "owner@mixpeek.com"),
            "\"Alex Owner\" <owner@mixpeek.com>"
        );
        assert_eq!(format_from("", "a@b.c"), "a@b.c");
        assert_eq!(format_from("  \r\n ", "a@b.c"), "a@b.c");
        assert_eq!(
            format_from("A \"Q\" B", "a@b.c"),
            "\"A \\\"Q\\\" B\" <a@b.c>"
        );
        assert_eq!(
            format_from("Evil\r\nBcc: x@y.z", "a@b.c"),
            "\"EvilBcc: x@y.z\" <a@b.c>"
        );
        assert_eq!(
            format_from("Zoë", "a@b.c"),
            format!("{} <a@b.c>", encode_header_value("Zoë"))
        );
    }

    #[test]
    fn display_name_comes_from_a_named_from_for_this_account_only() {
        let a = "owner@mixpeek.com";
        assert_eq!(
            display_name_of("Alex Owner <owner@mixpeek.com>", a).as_deref(),
            Some("Alex Owner")
        );
        assert_eq!(
            display_name_of("\"The owner \\\"E\\\" S\" <Owner@Mixpeek.com>", a).as_deref(),
            Some("The owner \"E\" S")
        );
        assert_eq!(display_name_of("owner@mixpeek.com", a), None);
        assert_eq!(display_name_of("Someone <other@x.com>", a), None);
        assert_eq!(display_name_of("\"\" <owner@mixpeek.com>", a), None);
        assert_eq!(
            display_name_of("=?utf-8?b?WiI=?= <owner@mixpeek.com>", a),
            None
        );
    }

    /// The live specimen (2026-11-09): owner@mixpeek.com's send-as entry has
    /// an empty displayName, so the first fix still sent a bare From. The
    /// name comes from the account's own Gmail-sent mail, looked up once.
    #[tokio::test]
    async fn an_empty_send_as_name_falls_back_to_the_name_on_sent_mail_once() {
        let home = temp_home_with_token("acct@example.com", true);
        let send_as = json!({ "sendAs": [
            { "sendAsEmail": "acct@example.com", "displayName": "", "signature": "" },
        ]});
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, send_as.clone()),
            (
                "GET",
                "/messages?q=",
                200,
                json!({ "messages": [{ "id": "s1" }, { "id": "s2" }] }),
            ),
            (
                "GET",
                "/messages/s1",
                200,
                json!({ "payload": { "headers": [
                { "name": "From", "value": "acct@example.com" } ]}}),
            ),
            (
                "GET",
                "/messages/s2",
                200,
                json!({ "payload": { "headers": [
                { "name": "From", "value": "Acct Person <acct@example.com>" } ]}}),
            ),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "m1", "threadId": "t1" }),
            ),
            ("GET", "/settings/sendAs", 200, send_as),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "m2", "threadId": "t2" }),
            ),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        for _ in 0..2 {
            client
                .compose_send(
                    "acct@example.com",
                    "x@ext.com",
                    "S",
                    "B",
                    "",
                    "",
                    "",
                    "",
                    true,
                    &[],
                )
                .await
                .unwrap();
        }
        let calls = http.calls.lock().unwrap();
        let sends: Vec<String> = calls
            .iter()
            .filter(|(m, u, _)| m == "POST" && u.contains("/messages/send"))
            .map(|(_, _, b)| {
                let raw = b.as_ref().unwrap()["raw"].as_str().unwrap();
                String::from_utf8(base64url_decode(raw).unwrap()).unwrap()
            })
            .collect();
        assert_eq!(sends.len(), 2);
        for d in &sends {
            assert!(
                d.contains("From: \"Acct Person\" <acct@example.com>\r\n"),
                "{d}"
            );
        }
        let lists = calls
            .iter()
            .filter(|(_, u, _)| u.contains("/messages?q="))
            .count();
        assert_eq!(lists, 1, "the second send reuses the cached name");
    }

    #[tokio::test]
    async fn compose_send_raw_decodes_to_rfc822_with_signature_and_thread() {
        let home = temp_home_with_token("acct@example.com", true);
        let http = MockHttp::new(vec![
            (
                "GET",
                "/settings/sendAs",
                200,
                json!({ "sendAs": [
                    { "sendAsEmail": "acct@example.com", "displayName": "Acct Person", "signature": "<b>Sig</b>" },
                ]}),
            ),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "m2", "threadId": "T9" }),
            ),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        let res = client
            .compose_send(
                "acct@example.com",
                "x@ext.com",
                "Subj",
                "hello",
                "c@ext.com",
                "<orig@id>",
                "<root@id> <orig@id>",
                "T9",
                true,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(res["signature_included"], json!(true));
        let calls = http.calls.lock().unwrap();
        let (_, _, body) = calls
            .iter()
            .find(|(m, u, _)| m == "POST" && u.contains("/messages/send"))
            .unwrap();
        let body = body.as_ref().unwrap();
        assert_eq!(body["threadId"], json!("T9"));
        let raw = body["raw"].as_str().unwrap();
        let decoded = String::from_utf8(base64url_decode(raw).unwrap()).unwrap();
        assert!(decoded.contains("To: x@ext.com\r\n"), "{decoded}");
        assert!(decoded.contains("Cc: c@ext.com\r\n"));
        // The send-as display name reaches From, so the recipient sees the
        // person and their avatar rather than the bare address.
        assert!(
            decoded.contains("From: \"Acct Person\" <acct@example.com>\r\n"),
            "{decoded}"
        );
        assert!(decoded.contains("In-Reply-To: <orig@id>\r\n"));
        assert!(decoded.contains("References: <root@id> <orig@id>\r\n"));
        // Signature reached both alternatives (encoded in base64 parts).
        assert!(decoded.contains(&wrap76(&base64_std("hello\n\nSig".as_bytes()))));
        assert!(decoded.contains(&wrap76(&base64_std(
            "<div style=\"white-space:pre-wrap;\">hello</div><br><br><b>Sig</b>".as_bytes()
        ))));
    }

    #[tokio::test]
    async fn reply_send_threads_in_account_and_reports_proof() {
        let home = temp_home_with_token("acct@example.com", true);
        let orig = json!({
            "id": "g1", "threadId": "T1",
            "payload": { "headers": [
                { "name": "Message-ID", "value": "<orig@ext>" },
                { "name": "Subject", "value": "Deal" },
                { "name": "From", "value": "P <p@customer.com>" },
                { "name": "To", "value": "acct@example.com" },
                { "name": "References", "value": "<root@ext>" },
            ]},
        });
        let http = MockHttp::new(vec![
            (
                "GET",
                "q=rfc822msgid",
                200,
                json!({ "messages": [{ "id": "g1" }] }),
            ),
            ("GET", "/messages/g1", 200, orig),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "m3", "threadId": "T1" }),
            ),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        let res = client
            .reply_send(
                "acct@example.com",
                "<orig@ext>",
                "thanks!",
                false,
                false,
                false,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(res["threaded"], json!(true));
        assert_eq!(res["orig_thread_id"], json!("T1"));
        // GT-58: the resolved envelope comes back so the audit ledger can
        // record recipient + subject for a reply, not just for a send.
        assert_eq!(res["to"], json!("p@customer.com"));
        assert_eq!(res["subject"], json!("Re: Deal"));
        let calls = http.calls.lock().unwrap();
        let (_, _, body) = calls
            .iter()
            .find(|(m, u, _)| m == "POST" && u.contains("/messages/send"))
            .unwrap();
        let body = body.as_ref().unwrap();
        assert_eq!(body["threadId"], json!("T1"));
        let decoded =
            String::from_utf8(base64url_decode(body["raw"].as_str().unwrap()).unwrap()).unwrap();
        assert!(decoded.contains("To: p@customer.com\r\n"), "{decoded}");
        assert!(decoded.contains("Subject: Re: Deal\r\n"));
        assert!(decoded.contains("In-Reply-To: <orig@ext>\r\n"));
        assert!(decoded.contains("References: <root@ext> <orig@ext>\r\n"));
    }

    #[test]
    fn a_callers_reply_cc_is_merged_not_dropped() {
        assert_eq!(
            merge_reply_cc("", "owner@mixpeek.com", "p@customer.com"),
            "owner@mixpeek.com"
        );
        assert_eq!(
            merge_reply_cc("a@x.com", "b@y.com, A@x.com", "p@customer.com"),
            "a@x.com, b@y.com",
            "no duplicates"
        );
        assert_eq!(
            merge_reply_cc("", "p@customer.com", "p@customer.com"),
            "",
            "nobody in To is copied again"
        );
    }

    #[tokio::test]
    async fn reply_send_cc_puts_the_callers_cc_on_the_wire() {
        let home = temp_home_with_token("acct@example.com", true);
        let orig = json!({
            "id": "g1", "threadId": "T1",
            "payload": { "headers": [
                { "name": "Message-ID", "value": "<orig@ext>" },
                { "name": "Subject", "value": "Deal" },
                { "name": "From", "value": "P <p@customer.com>" },
                { "name": "To", "value": "acct@example.com" },
            ]},
        });
        let http = MockHttp::new(vec![
            (
                "GET",
                "q=rfc822msgid",
                200,
                json!({ "messages": [{ "id": "g1" }] }),
            ),
            ("GET", "/messages/g1", 200, orig),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "m3", "threadId": "T1" }),
            ),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        let res = client
            .reply_send_cc(
                "acct@example.com",
                "<orig@ext>",
                "thanks!",
                false,
                false,
                false,
                &[],
                "owner@mixpeek.com",
            )
            .await
            .unwrap();
        assert_eq!(res["cc"], json!("owner@mixpeek.com"));
        let calls = http.calls.lock().unwrap();
        let (_, _, body) = calls
            .iter()
            .find(|(m, u, _)| m == "POST" && u.contains("/messages/send"))
            .unwrap();
        let decoded = String::from_utf8(
            base64url_decode(body.as_ref().unwrap()["raw"].as_str().unwrap()).unwrap(),
        )
        .unwrap();
        assert!(decoded.contains("Cc: owner@mixpeek.com\r\n"), "{decoded}");
    }

    #[tokio::test]
    async fn rfc822_lookup_reaches_spam_and_trash() {
        let home = temp_home_with_token("acct@example.com", true);
        let http = MockHttp::new(vec![(
            "GET",
            "q=rfc822msgid",
            200,
            json!({ "messages": [] }),
        )]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        let _ = client
            .find_message_by_rfc822("acct@example.com", "<x@host>")
            .await;
        let calls = http.calls.lock().unwrap();
        let (_, url, _) = calls
            .iter()
            .find(|(_, u, _)| u.contains("q=rfc822msgid"))
            .unwrap();
        assert!(
            url.contains(&urlencode("rfc822msgid:x@host in:anywhere")),
            "{url}"
        );
    }

    #[tokio::test]
    async fn reply_send_missing_message_is_pythons_error() {
        let home = temp_home_with_token("acct@example.com", true);
        let http = MockHttp::new(vec![(
            "GET",
            "q=rfc822msgid",
            200,
            json!({ "messages": [] }),
        )]);
        let client = GmailClient::new(http, home.path().to_path_buf());
        let err = client
            .reply_send(
                "acct@example.com",
                "<gone@id>",
                "b",
                false,
                false,
                false,
                &[],
            )
            .await
            .unwrap_err();
        assert_eq!(
            err,
            "message not found in any connected account — check message_id"
        );
    }

    // 2026-12-09 18:10-18:19Z: Gmail answered 502 and three releases of an
    // approved reply said the parent was "not found". A failed lookup is
    // reported as one, so the caller retries instead of doubting the id.
    #[tokio::test]
    async fn reply_send_reports_a_failed_lookup_as_a_failure_not_a_missing_message() {
        let home = temp_home_with_token("acct@example.com", true);
        let http = MockHttp::new(vec![("GET", "q=rfc822msgid", 502, json!({ "error": "bad gateway" }))]);
        let client = GmailClient::new(http, home.path().to_path_buf());
        let err = client
            .reply_send("acct@example.com", "<CAPK+uBso@mail.gmail.com>", "b", false, false, false, &[])
            .await
            .unwrap_err();
        assert!(err.starts_with("could not look up the message at Gmail"), "{err}");
        assert!(!err.contains("not found in any connected account"), "{err}");
        assert!(gmail_error_is_transient("gmail api 502 after retries: x"));
        assert!(!gmail_error_is_transient("gmail api 404: nope"));
    }

    #[tokio::test]
    async fn inbox_builds_authoritative_after_query_and_marks_truncation() {
        let home = temp_home_with_token("acct@example.com", true);
        let meta = |mid: &str, msgid: &str| {
            json!({
                "id": mid, "threadId": "T", "snippet": "snip", "labelIds": ["INBOX", "UNREAD"],
                "payload": { "headers": [
                    { "name": "From", "value": "a@ext.com" },
                    { "name": "To", "value": "acct@example.com" },
                    { "name": "Subject", "value": "s" },
                    { "name": "Date", "value": "Sun, 09 Aug 2026 10:00:00 -0400" },
                    { "name": "Message-ID", "value": msgid },
                ]},
            })
        };
        let http = MockHttp::new(vec![
            (
                "GET",
                "/messages?q=",
                200,
                json!({
                    "messages": [{ "id": "g1" }, { "id": "g2" }],
                    "nextPageToken": "more",
                }),
            ),
            ("GET", "/messages/g1", 200, meta("g1", "<m1@x>")),
            ("GET", "/messages/g2", 200, meta("g2", "<m2@x>")),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        let res = client
            .inbox_messages("acct@example.com", 2, "", 3.0, None)
            .await
            .unwrap();
        // Window held more than the cap: a caller can tell 0 from capped.
        assert_eq!(res["truncated"], json!(true));
        // AF-704: the cursor to resume past the cap rides beside `truncated`,
        // not just a bare boolean saying more exists with no way to get it.
        assert_eq!(res["next_page_token"], json!("more"));
        let msgs = res["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["message_id"], json!("<m1@x>"));
        assert_eq!(msgs[0]["read"], json!(false));
        assert_eq!(msgs[0]["body"], json!("snip"));
        assert_eq!(msgs[0]["account"], json!("acct@example.com"));
        // The list call carried in:inbox + an epoch after: filter.
        let calls = http.calls.lock().unwrap();
        let url = &calls
            .iter()
            .find(|(m, u, _)| m == "GET" && u.contains("/messages?q="))
            .unwrap()
            .1;
        assert!(url.contains(&urlencode("in:inbox after:")[..20]), "{url}");
    }

    /// AF-704: `resume_from` must reach Gmail's own `pageToken` param, and the
    /// NEW cursor Gmail hands back for the page after that must come back out
    /// — this is the whole mechanism a caller needs to walk a window in
    /// slices instead of re-hitting the same capped page on every retry.
    #[tokio::test]
    async fn inbox_messages_resumes_from_a_prior_page_token_and_reports_the_next_one() {
        let home = temp_home_with_token("acct@example.com", true);
        let meta = |mid: &str, msgid: &str| {
            json!({
                "id": mid, "threadId": "T", "snippet": "snip", "labelIds": ["INBOX"],
                "payload": { "headers": [
                    { "name": "From", "value": "a@ext.com" },
                    { "name": "To", "value": "acct@example.com" },
                    { "name": "Subject", "value": "s" },
                    { "name": "Date", "value": "Sun, 09 Aug 2026 10:00:00 -0400" },
                    { "name": "Message-ID", "value": msgid },
                ]},
            })
        };
        let http = MockHttp::new(vec![
            // Matched on the pageToken alone: proves resume_from reached the
            // real request rather than a fresh, tokenless one.
            (
                "GET",
                "pageToken=resume-tok-1",
                200,
                json!({
                    "messages": [{ "id": "g3" }],
                    "nextPageToken": "resume-tok-2",
                }),
            ),
            ("GET", "/messages/g3", 200, meta("g3", "<m3@x>")),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        let res = client
            .inbox_messages("acct@example.com", 1, "in:inbox", 0.0, Some("resume-tok-1"))
            .await
            .unwrap();
        assert_eq!(res["next_page_token"], json!("resume-tok-2"), "{res}");
        let msgs = res["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["message_id"], json!("<m3@x>"));
    }

    /// AMUX-3495 — a 429 must RETRY, not silently drop the message. The
    /// 8-wide inbox fetch sits just under Gmail's quota budget and its
    /// per-message caller used to `.ok()` failures, so quota pushback OMITTED
    /// messages from the response with nothing anywhere saying so — a reader
    /// concludes "no such mail". One 429 then 200 for the same id: the
    /// message must arrive; a SUSTAINED 429 (all retries eaten) must drop
    /// with the other message still served, never fail the whole inbox.
    #[tokio::test]
    async fn a_transient_429_retries_and_the_message_still_arrives() {
        let home = temp_home_with_token("acct@example.com", true);
        let meta = json!({
            "id": "g1", "threadId": "T", "snippet": "snip", "labelIds": ["INBOX"],
            "payload": { "headers": [
                { "name": "From", "value": "a@ext.com" },
                { "name": "Subject", "value": "s" },
                { "name": "Message-ID", "value": "<m1@x>" },
            ]},
        });
        let http = MockHttp::new(vec![
            (
                "GET",
                "/messages?q=",
                200,
                json!({ "messages": [{ "id": "g1" }] }),
            ),
            (
                "GET",
                "/messages/g1",
                429,
                json!({ "error": "rateLimitExceeded" }),
            ),
            ("GET", "/messages/g1", 200, meta),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        let res = client
            .inbox_messages("acct@example.com", 1, "", 3.0, None)
            .await
            .unwrap();
        let msgs = res["messages"].as_array().unwrap();
        assert_eq!(
            msgs.len(),
            1,
            "the 429'd message must be retried into the response"
        );
        assert_eq!(msgs[0]["message_id"], json!("<m1@x>"));
        // Both the 429 and the retry hit the wire.
        let gets = http
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, u, _)| m == "GET" && u.contains("/messages/g1"))
            .count();
        assert_eq!(gets, 2);
    }

    /// AMUX-3520 — the framing is the contract: the builder's Content-IDs
    /// are what re-align Google's out-of-order response parts, and the
    /// parser must survive exactly the shapes Google sends (CRLF, angle
    /// brackets, a non-JSON error part) by SKIPPING, never by mis-mapping.
    #[test]
    fn batch_multipart_builder_and_parser_round_google_shapes() {
        let body = batch_request_body(
            "B",
            &[
                "/gmail/v1/users/me/messages/a?x=1".into(),
                "/gmail/v1/users/me/messages/b?x=1".into(),
            ],
        );
        assert!(body.contains("--B\r\nContent-Type: application/http\r\nContent-ID: <item0>"));
        assert!(body.contains("GET /gmail/v1/users/me/messages/b?x=1 HTTP/1.1"));
        assert!(body.ends_with("--B--\r\n"));

        // Google-style response: parts OUT OF ORDER, one embedded 404, one
        // garbage part. Only the good parts map, each to its own index.
        let resp = "--batch_r\r\nContent-Type: application/http\r\nContent-ID: <response-item1>\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"id\":\"g1\"}\r\n\r\n--batch_r\r\nContent-Type: application/http\r\nContent-ID: <response-item0>\r\n\r\nHTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\n\r\n{\"error\":{\"code\":404}}\r\n\r\n--batch_r\r\nContent-ID: <response-item2>\r\n\r\nnot http at all\r\n--batch_r--\r\n";
        let parts = parse_batch_parts(resp);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(parts.contains(&(1, 200, serde_json::json!({"id":"g1"}))));
        assert!(parts.iter().any(|(i, st, _)| *i == 0 && *st == 404));
    }

    /// AMUX-3520 end to end: above the threshold ONE batch call does the
    /// bulk and only the batch's holes go through the single path — which is
    /// also the cell proving a partial batch cannot lose a message.
    #[tokio::test]
    async fn inbox_batches_above_threshold_and_single_fetches_the_holes() {
        let home = temp_home_with_token("acct@example.com", true);
        let n = 25usize;
        let ids: Vec<Value> = (0..n).map(|i| json!({"id": format!("g{i}")})).collect();
        // Canned RESPONSE multipart: every part except item7 (the hole).
        let mut resp = String::new();
        for i in (0..n).rev() {
            // reverse order on purpose: Content-ID is what re-aligns
            if i == 7 {
                continue;
            }
            resp.push_str(&format!(
                "--batch_r\r\nContent-Type: application/http\r\nContent-ID: <response-item{i}>\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{{\"id\":\"g{i}\",\"threadId\":\"T\",\"snippet\":\"s\",\"payload\":{{\"headers\":[{{\"name\":\"Message-ID\",\"value\":\"<m{i}@x>\"}}]}}}}\r\n\r\n"
            ));
        }
        resp.push_str("--batch_r--\r\n");
        let meta7 = json!({
            "id": "g7", "threadId": "T", "snippet": "s",
            "payload": { "headers": [ { "name": "Message-ID", "value": "<m7@x>" } ] },
        });
        let http = MockHttp::new(vec![
            ("GET", "/messages?q=", 200, json!({ "messages": ids })),
            ("RAW", "/batch/gmail/v1", 200, Value::String(resp)),
            // ONLY the hole may fall back to a single GET.
            ("GET", "/messages/g7", 200, meta7),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        let res = client
            .inbox_messages("acct@example.com", n, "", 3.0, None)
            .await
            .unwrap();
        let msgs = res["messages"].as_array().unwrap();
        assert_eq!(
            msgs.len(),
            n,
            "batch + hole-fallback must deliver every message"
        );
        assert_eq!(
            msgs[7]["message_id"],
            json!("<m7@x>"),
            "the hole came via fallback, in place"
        );
        let calls = http.calls.lock().unwrap();
        let raw_calls = calls.iter().filter(|(m, _, _)| m == "RAW").count();
        let single_gets = calls
            .iter()
            .filter(|(m, u, _)| m == "GET" && u.contains("/messages/g"))
            .count();
        assert_eq!(raw_calls, 1, "one batch round-trip for 25 ids");
        assert_eq!(
            single_gets, 1,
            "only the hole single-fetches: {single_gets}"
        );
    }

    #[tokio::test]
    async fn a_sustained_429_drops_one_message_never_the_whole_inbox() {
        let home = temp_home_with_token("acct@example.com", true);
        let meta = json!({
            "id": "g2", "threadId": "T", "snippet": "ok", "labelIds": ["INBOX"],
            "payload": { "headers": [ { "name": "Message-ID", "value": "<m2@x>" } ] },
        });
        let http = MockHttp::new(vec![
            (
                "GET",
                "/messages?q=",
                200,
                json!({ "messages": [{ "id": "g1" }, { "id": "g2" }] }),
            ),
            // g1: four 429s — every attempt eaten, the message drops (loudly, WARN).
            (
                "GET",
                "/messages/g1",
                429,
                json!({ "error": "rateLimitExceeded" }),
            ),
            (
                "GET",
                "/messages/g1",
                429,
                json!({ "error": "rateLimitExceeded" }),
            ),
            (
                "GET",
                "/messages/g1",
                429,
                json!({ "error": "rateLimitExceeded" }),
            ),
            (
                "GET",
                "/messages/g1",
                429,
                json!({ "error": "rateLimitExceeded" }),
            ),
            ("GET", "/messages/g2", 200, meta),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        let res = client
            .inbox_messages("acct@example.com", 2, "", 3.0, None)
            .await
            .unwrap();
        let msgs = res["messages"].as_array().unwrap();
        assert_eq!(
            msgs.len(),
            1,
            "g2 must survive g1's sustained quota failure"
        );
        assert_eq!(msgs[0]["message_id"], json!("<m2@x>"));
    }

    #[tokio::test]
    async fn latest_matching_filters_by_subject_and_fails_open() {
        let home = temp_home_with_token("acct@example.com", true);
        let meta = json!({
            "id": "g9", "threadId": "T7",
            "payload": { "headers": [
                { "name": "From", "value": "ceo@customer.com" },
                { "name": "To", "value": "acct@example.com" },
                { "name": "Subject", "value": "Pilot kickoff" },
                { "name": "Message-ID", "value": "<pilot@x>" },
                { "name": "Date", "value": "Sun, 09 Aug 2026 10:00:00 -0400" },
            ]},
        });
        let http = MockHttp::new(vec![
            (
                "GET",
                "/messages?q=",
                200,
                json!({ "messages": [{ "id": "g9" }] }),
            ),
            ("GET", "/messages/g9", 200, meta),
        ]);
        let client = GmailClient::new(http.clone(), home.path().to_path_buf());
        let hit = client
            .latest_matching("acct@example.com", "", "ceo@customer.com", "pilot", 14)
            .await
            .unwrap();
        assert_eq!(hit["message_id"], json!("<pilot@x>"));
        assert_eq!(hit["thread_id"], json!("T7"));
        // ONE guard, values CLONED out before the next await: `&lock()[i]`
        // extends the temporary guard to end of scope — a second lock()
        // self-deadlocks and a held guard across an await blocks the runtime.
        let (url, list_url) = {
            let calls = http.calls.lock().unwrap();
            (calls[1].1.clone(), calls[0].1.clone())
        };
        assert!(
            list_url.contains(&urlencode(
                "(from:ceo@customer.com OR to:ceo@customer.com) newer_than:14d"
            )),
            "{list_url} {url}"
        );
        // API error -> None (fail-open guard, never a gate).
        let http2 = MockHttp::new(vec![(
            "GET",
            "/messages?q=",
            500,
            json!({ "error": "boom" }),
        )]);
        let client2 = GmailClient::new(http2, home.path().to_path_buf());
        assert!(client2
            .latest_matching("acct@example.com", "x@y.z", "", "", 14)
            .await
            .is_none());
    }

    // ---- send-audit ledger ------------------------------------------------

    #[test]
    fn email_log_appends_and_reads_with_session_filter() {
        let dir = tempfile::tempdir().unwrap();
        email_log(
            dir.path(),
            json!({ "endpoint": "send", "via": "gmail", "from": "a@b.c", "to": "x@y.z",
                    "subject": "s", "session": "sess-1" }),
        );
        email_log(
            dir.path(),
            json!({ "endpoint": "reply", "via": "gmail", "from": "a@b.c",
                    "in_reply_to": "<m@x>", "session": null }),
        );
        let all = read_email_log(dir.path(), 7, 50, "");
        assert_eq!(all["count"], json!(2));
        // Newest first (Python: out[-limit:][::-1]).
        assert_eq!(all["log"][0]["endpoint"], json!("reply"));
        assert_eq!(all["log"][0]["session"], json!("unattributed"));
        let mine = read_email_log(dir.path(), 7, 50, "sess-1");
        assert_eq!(mine["count"], json!(1));
        assert_eq!(mine["log"][0]["session"], json!("sess-1"));
        let unattr = read_email_log(dir.path(), 7, 50, "unattributed");
        assert_eq!(unattr["count"], json!(1));
        assert_eq!(unattr["log"][0]["endpoint"], json!("reply"));
    }

    #[test]
    fn connected_accounts_lists_token_stems_sorted() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join("gmail-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        std::fs::write(tokens.join("b@x.com.json"), "{}").unwrap();
        std::fs::write(tokens.join("a@x.com.json"), "{}").unwrap();
        std::fs::write(tokens.join("notes.txt"), "").unwrap();
        assert_eq!(
            connected_accounts_in(dir.path()),
            vec!["a@x.com", "b@x.com"]
        );
        assert!(connected_accounts_in(&dir.path().join("missing")).is_empty());
    }

    #[test]
    fn a_youtube_brand_channel_is_not_a_mailbox() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join("gmail-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        std::fs::write(tokens.join("a@x.com.json"), "{}").unwrap();
        std::fs::write(tokens.join("mixpeek@youtube.brand.json"), "{}").unwrap();
        assert_eq!(connected_accounts_in(dir.path()), vec!["a@x.com"]);
        assert_eq!(connected_accounts_by_freshness_in(dir.path()), vec!["a@x.com"]);
    }
}

/// AMUX-4833: the quota backoff must fire on the shape Gmail actually sends.
#[cfg(test)]
mod gmail_rate_limit_tests {
    use super::*;

    fn real_body() -> Value {
        serde_json::json!({"error":{"code":403,"details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","domain":"googleapis.com","metadata":{"quota_limit":"defaultPerMinutePerUser","quota_limit_value":"15000","quota_metric":"gmail.googleapis.com/default"},"reason":"RATE_LIMIT_EXCEEDED"}],"errors":[{"domain":"usageLimits","message":"Quota exceeded for quota metric 'Queries'"}]}})
    }

    /// THE DEFECT THIS FIXES. The retry loop was written for quota pushback and
    /// matched only 429/503, but Gmail answers rate limiting with HTTP 403 and
    /// puts the reason in the body. So the backoff that exists to absorb a
    /// transient limit never fired on the form the API actually uses.
    #[test]
    fn gmails_403_rate_limit_is_recognised() {
        assert!(GmailClient::gmail_rate_limited(403, &real_body()));
    }

    /// Both spellings Google uses, and the lowerCamel variants from the older
    /// error format.
    #[test]
    fn every_spelling_google_uses_counts() {
        for reason in [
            "RATE_LIMIT_EXCEEDED",
            "rateLimitExceeded",
            "userRateLimitExceeded",
        ] {
            let b = serde_json::json!({"error":{"details":[{"reason":reason}]}});
            assert!(
                GmailClient::gmail_rate_limited(403, &b),
                "reason {reason} must count"
            );
        }
        // The legacy shape carries no `details`, only `errors[].domain`.
        let legacy = serde_json::json!({"error":{"errors":[{"domain":"usageLimits","message":"Quota exceeded"}]}});
        assert!(GmailClient::gmail_rate_limited(403, &legacy));
    }

    /// STRUCTURE, NOT SUBSTRING. A genuine fault whose text merely mentions a
    /// quota must not be retried as one; that is the same reasoning
    /// `oauth_refusal_code` gives for parsing instead of searching.
    #[test]
    fn a_fault_that_merely_mentions_a_quota_is_not_a_quota_refusal() {
        let b = serde_json::json!({"error":{"code":500,"message":"RATE_LIMIT_EXCEEDED usageLimits appeared in a log line"}});
        assert!(!GmailClient::gmail_rate_limited(500, &b));
        assert!(
            !GmailClient::gmail_rate_limited(403, &b),
            "403 alone is not a rate limit"
        );
    }

    /// A 403 is ALSO how Gmail says "forbidden". Permission failures must keep
    /// failing fast instead of burning three backoffs on something that will
    /// never succeed.
    #[test]
    fn an_ordinary_403_is_not_retried() {
        let forbidden = serde_json::json!({"error":{"code":403,"errors":[{"domain":"global","reason":"forbidden"}],"message":"Insufficient Permission"}});
        assert!(
            !GmailClient::gmail_rate_limited(403, &forbidden),
            "a permission failure is permanent; retrying it wastes the caller's time"
        );
    }

    /// The status gate: a 200 carrying quota-shaped JSON is not a refusal.
    #[test]
    fn only_403_and_429_can_be_rate_limits() {
        assert!(!GmailClient::gmail_rate_limited(200, &real_body()));
        assert!(!GmailClient::gmail_rate_limited(500, &real_body()));
        assert!(GmailClient::gmail_rate_limited(429, &real_body()));
    }

    /// THE SHIPPED RETRY DECISION, driven directly. The `api()` loop calls this
    /// exact function, so dropping the 403 arm reddens here. A predicate-only
    /// test could not: it never touches the call site where the defect lived.
    #[test]
    fn the_retry_decision_covers_gmails_403_and_still_gives_up() {
        let quota = real_body();
        assert!(
            GmailClient::should_retry_upstream(403, &quota, 0),
            "the original defect"
        );
        assert!(GmailClient::should_retry_upstream(429, &quota, 0));
        assert!(GmailClient::should_retry_upstream(
            503,
            &serde_json::Value::Null,
            0
        ));
        // A sustained limit must still stop: three backoffs, then error.
        assert!(
            !GmailClient::should_retry_upstream(403, &quota, 3),
            "attempt 3 is the last; retrying forever would hide a sustained quota"
        );
        // And a permission 403 fails fast rather than burning the backoffs.
        let forbidden = serde_json::json!({"error":{"code":403,"errors":[{"domain":"global","reason":"forbidden"}]}});
        assert!(!GmailClient::should_retry_upstream(403, &forbidden, 0));
    }
}

/// The Email tab's conversation view and thread writes (Gmail's shape).
#[path = "gmail_mailbox.rs"]
pub mod mailbox;
