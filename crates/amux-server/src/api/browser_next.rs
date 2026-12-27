//! What a worker does after the browser refuses or fails.
//!
//! Two surfaces: the amux browser, and the computer (`amux computer`). From
//! 2026-12-10 to 12-24, 323 of 376 refused starts were followed by the same
//! start, refused again, half a second later: the reply said what was wrong
//! and not what to run. So every failed route call carries `next`, one command
//! to run, and the same call failing the same way three times in a row carries
//! `repeating`, which names the other surface.
//!
//! A refusal that is a RULE (profile scope, an approval, the owner holding the
//! browser) never points at the other surface: the rule holds there too.
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// The step from the browser to the computer, carrying the page and profile.
pub const TO_COMPUTER: &str = "amux browser route advance '{\"reason\":\"<what the page would not let you do>\"}'";
const READ_AGAIN: &str = "amux browser route state";
/// The same failure this many times in a row is a loop.
const LOOP_AT: u32 = 3;
const FORGET: Duration = Duration::from_secs(30 * 60);

/// What a worker does at a sign-in and what only the owner does: the one place
/// the server says it. A macro, so a `const` text can be built from it too.
macro_rules! sign_in_rule {
    () => {
        "A sign-in code texted to the owner is yours to read: `amux code <site> --wait` prints it; enter it only on the site it names. A CAPTCHA, a password or any other 2-step prompt is the owner's."
    };
}
pub(crate) use sign_in_rule;
pub const SIGN_IN_RULE: &str = sign_in_rule!();

/// What only the owner does, said the same way everywhere.
pub fn owner_step(session: &str) -> String {
    format!("{SIGN_IN_RULE} Do not try to solve what is the owner's: give the owner the dashboard link \
        #browser={session}, which opens this page live for them, say what it asks for, and go on with other work.")
}

/// A refusal that comes from a rule, so another surface is no way round it.
fn is_rule(status: u16, code: &str) -> bool {
    status == 403 || matches!(code, "owner_took_over" | "outbound_needs_approval")
}

fn start_cmd(url: &str, profile: &str) -> String {
    let mut b = serde_json::Map::new();
    if !profile.is_empty() {
        b.insert("profile".into(), json!(profile));
    }
    b.insert("url".into(), json!(if url.is_empty() { "https://<the page>" } else { url }));
    // A quote in a URL would end the shell's own quoting.
    format!("amux browser route start '{}'", Value::Object(b).to_string().replace('\'', "%27"))
}

pub struct Failed<'a> {
    pub verb: &'a str,
    pub status: u16,
    pub code: &'a str,
    pub error: &'a str,
    pub backend: &'a str,
    pub url: &'a str,
    pub profile: &'a str,
}

/// The one command to run after this failure.
pub fn next_for(f: &Failed) -> String {
    let e = f.error.to_ascii_lowercase();
    let has = |s: &str| e.contains(s);
    if f.code == "dialog_open" || f.code == "dialog_blocking" {
        return "amux browser route action '{\"action\":\"dialog\",\"accept\":true}'  (accept:false cancels it), then amux browser route state".into();
    }
    if is_rule(f.status, f.code) {
        return "This is a rule, and it is the same on every surface, so do not retry it elsewhere. \
            amux browser profiles   lists the profiles you may use; if none fits, say which one you need and why.".into();
    }
    if has("requires a url") || has("requires an http") || has("must be http") {
        return format!("{}  (http or https; serve a local file on localhost first)", start_cmd("", f.profile));
    }
    if has("start the browser route first") || has("browser is closed") || has("tab is gone") || has("no amux-launched browser") {
        return start_cmd(f.url, f.profile);
    }
    // Not the computer: the profile is only missing, and one command makes it.
    if has("does not exist at") {
        let profile = if f.profile.is_empty() { "<name>" } else { f.profile };
        return format!("amux browser create {profile}   makes that profile, then start again. A public page needs none: {}", start_cmd(f.url, ""));
    }
    if has("is covered") {
        return format!("{READ_AGAIN}  then close what covers it (a banner or a dialog has its own button) and click again");
    }
    if has("needs ref") || has("needs selector") || has("no element matches") || has("not an element ref") {
        return format!("{READ_AGAIN}  then act with a ref from that reply: amux browser route action '{{\"action\":\"click\",\"ref\":\"e12\"}}'");
    }
    if has("final configured route") || has("all configured browser routes failed") || (f.backend == "cua" && f.status >= 500) {
        return "amux computer status   says whether the computer can run. If it cannot, report the page, what you tried and this error; \
            do not repeat the call.".into();
    }
    if f.backend == "cua" {
        return "amux browser route shot   then Read the picture and act by x,y: amux browser route action '{\"action\":\"click\",\"x\":640,\"y\":400}'".into();
    }
    if (400..500).contains(&f.status) && f.verb == "action" && (has("unknown") || has("unsupported") || has("needs")) {
        return "amux browser actions   lists every action and what it takes".into();
    }
    if f.verb == "start" {
        return "amux browser status   shows what is running. If the profile cannot open here, open the page on the computer: \
            amux computer open <url> --profile <name>".into();
    }
    format!("{READ_AGAIN}  once; if the page still will not do it, move to the computer: {TO_COMPUTER}")
}

struct Last {
    sig: u64,
    n: u32,
    at: Instant,
}
static LAST: LazyLock<Mutex<HashMap<String, Last>>> = LazyLock::new(Default::default);

/// How many times in a row this session's same call failed the same way. Only
/// a hash is kept: the body can hold what was typed.
pub fn count_failure(session: &str, verb: &str, body: &Value, error: &str) -> u32 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // Digits vary between two copies of one failure (a pid, a duration).
    let shape: String = error.chars().filter(|c| !c.is_ascii_digit()).take(200).collect();
    (verb, body.to_string(), shape).hash(&mut h);
    let sig = h.finish();
    let mut all = LAST.lock().unwrap_or_else(|p| p.into_inner());
    all.retain(|_, l| l.at.elapsed() < FORGET);
    let l = all.entry(session.to_string()).or_insert(Last { sig, n: 0, at: Instant::now() });
    l.n = if l.sig == sig { l.n + 1 } else { 1 };
    l.sig = sig;
    l.at = Instant::now();
    l.n
}

pub fn worked(session: &str) {
    LAST.lock().unwrap_or_else(|p| p.into_inner()).remove(session);
}

/// The `repeating` field, from the third time on.
pub fn repeating(n: u32, f: &Failed) -> Option<Value> {
    if n < LOOP_AT {
        return None;
    }
    let (surface, next) = if is_rule(f.status, f.code) {
        (Value::Null, "Stop: this is a rule and the answer will not change. Tell the owner what you need and why.".to_string())
    } else if f.backend == "cua" {
        (json!("browser"), start_cmd(f.url, f.profile))
    } else if f.backend.is_empty() {
        // No browser is open, so there is nothing to advance from.
        let url = if f.url.is_empty() { "<url>" } else { f.url };
        (json!("computer"), format!("amux computer open '{}'", url.replace('\'', "%27")))
    } else {
        (json!("computer"), TO_COMPUTER.to_string())
    };
    Some(json!({ "times": n, "surface": surface, "next": next,
        "why": "the same call failed the same way each time; running it again will not change that" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f<'a>(verb: &'a str, status: u16, error: &'a str, backend: &'a str) -> Failed<'a> {
        Failed { verb, status, code: "", error, backend, url: "https://shop.example/cart", profile: "shop" }
    }

    /// The failures workers actually hit, 2026-12-10 to 12-24, each with a command.
    #[test]
    fn every_measured_failure_names_a_command() {
        for (x, want) in [
            (f("state", 409, "select a profile and start the browser route first", ""), "route start '{\"profile\":\"shop\",\"url\":\"https://shop.example/cart\"}'"),
            (f("action", 409, "the browser is closed (stopped); start it again", ""), "amux browser route start"),
            (f("action", 400, "click needs ref (from GET /api/browser/state), selector, index, or x,y", "amux"), "amux browser route state"),
            (f("action", 404, "no element matches ref e3", "amux"), "amux browser route state"),
            (f("action", 409, "ref e5 is covered at its centre by div", "amux"), "close what covers it"),
            (f("start", 400, "start requires an HTTP(S) or about: URL", ""), "localhost"),
            (f("start", 404, "Chrome profile \"shop\" does not exist at /x/shop", ""), "amux browser create shop"),
            (f("start", 503, "all configured browser routes failed", ""), "amux computer status"),
            (f("action", 504, "CDP Runtime.evaluate timed out after 30s", "amux"), "route advance"),
            (f("action", 400, "CUA requires an observed visual action", "cua"), "route shot"),
            (f("action", 400, "unsupported key", "amux"), "amux browser actions"),
        ] {
            let n = next_for(&x);
            assert!(n.contains(want), "{}: {n}", x.error);
            assert!(n.contains("amux ") && !n.to_ascii_lowercase().contains("cdp"), "{n}");
        }
    }

    #[test]
    fn a_rule_is_never_answered_with_another_surface() {
        let mut x = f("start", 403, "worker 'w' may not use browser profile 'bank'", "");
        assert!(!next_for(&x).contains("computer"));
        let r = repeating(5, &x).unwrap();
        assert!(r["surface"].is_null() && !r["next"].as_str().unwrap().contains("computer"));
        x.status = 409;
        x.code = "owner_took_over";
        assert!(repeating(3, &x).unwrap()["surface"].is_null());
    }

    #[test]
    fn the_third_same_failure_names_the_other_surface() {
        let s = "browser-next-loop-test";
        let b = json!({"action": "click", "ref": "e3"});
        let n: Vec<u32> = (0..3).map(|i| count_failure(s, "action", &b, &format!("timed out after {i}s"))).collect();
        assert_eq!(n, [1, 2, 3], "a changed number is the same failure");
        let x = f("action", 504, "timed out", "amux");
        assert!(repeating(2, &x).is_none());
        assert_eq!(repeating(3, &x).unwrap()["surface"], "computer");
        assert_eq!(repeating(3, &f("action", 502, "x", "cua")).unwrap()["surface"], "browser");
        assert!(repeating(3, &f("start", 502, "x", "")).unwrap()["next"].as_str().unwrap().contains("computer open"));
        assert_eq!(count_failure(s, "action", &json!({"action": "click", "ref": "e4"}), "timed out"), 1, "another call starts again");
        worked(s);
        assert_eq!(count_failure(s, "action", &json!({"action": "click", "ref": "e4"}), "timed out"), 1, "so does a success");
    }

    #[test]
    fn a_url_cannot_end_the_quoted_command() {
        assert!(!start_cmd("https://x.example/?q='; rm -rf ~'", "").trim_start_matches("amux browser route start '").trim_end_matches('\'').contains('\''));
    }
}
