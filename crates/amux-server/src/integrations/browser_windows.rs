//! The windows a driven page opens: a pop-up sign-in, a `target=_blank` link.
//!
//! A session drives one tab. A window its page opened was a tab of nobody's: the
//! worker's `state` went on showing the first page, there was no way to get to
//! the new one, and a peer without a tab could be given it. Measured
//! 2026-12-25: the same task Athena finished in 57 s ended blocked here, after
//! a trip to the computer sandbox.
//!
//! Chrome names the page that opened a window (`openerId`), for a link with
//! `noopener` and for a window opened late from a timer too, and names none for
//! a tab opened over DevTools. The tab's standing connection
//! (`browser_keeper`) hears it and records it here. A session's tabs are its
//! own and every window that leads back to it.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

#[derive(Clone, Debug)]
struct Window {
    opener: String,
    url: String,
    title: String,
    /// The order they opened in.
    n: u64,
    closed: bool,
}

#[derive(Default)]
pub struct Windows {
    by_id: HashMap<String, Window>,
    count: u64,
}

/// Closed windows are kept, so a session left on one finds its way back.
const MOST: usize = 500;

impl Windows {
    /// One Target event from a page's connection. True when a window is new.
    pub fn hear(&mut self, method: &str, params: &Value) -> bool {
        if method == "Target.targetDestroyed" {
            if let Some(w) = params["targetId"].as_str().and_then(|id| self.by_id.get_mut(id)) {
                w.closed = true;
            }
            return false;
        }
        let t = &params["targetInfo"];
        let (Some(id), Some(opener), Some("page")) = (t["targetId"].as_str(), t["openerId"].as_str(), t["type"].as_str()) else { return false };
        let clip = |v: &Value| v.as_str().unwrap_or("").chars().take(500).collect::<String>();
        if let Some(w) = self.by_id.get_mut(id) {
            (w.url, w.title) = (clip(&t["url"]), clip(&t["title"]));
            return false;
        }
        if self.by_id.len() >= MOST {
            self.by_id.retain(|_, w| !w.closed);
        }
        self.count += 1;
        self.by_id.insert(id.to_string(), Window { opener: opener.to_string(), url: clip(&t["url"]), title: clip(&t["title"]), n: self.count, closed: false });
        true
    }

    /// `id`, then the page that opened it, and so on to the first.
    fn line(&self, id: &str) -> Vec<String> {
        let mut out = vec![id.to_string()];
        while let Some(w) = self.by_id.get(&out[out.len() - 1]) {
            if out.contains(&w.opener) { break; }
            out.push(w.opener.clone());
        }
        out
    }

    /// The nearest page still open that `id` came from.
    pub fn back_from(&self, id: &str, open: &HashSet<String>) -> Option<String> {
        self.line(id).into_iter().skip(1).find(|p| open.contains(p))
    }

    /// Every open window that leads back to the same first page as `id`, oldest first.
    pub fn windows_of(&self, id: &str) -> Vec<String> {
        let first = self.line(id).pop().unwrap_or_default();
        let mut v: Vec<(u64, &String)> = self.by_id.iter()
            .filter(|(w, i)| !i.closed && self.line(w).last() == Some(&first))
            .map(|(w, i)| (i.n, w)).collect();
        v.sort_unstable();
        v.into_iter().map(|(_, w)| w.clone()).collect()
    }

    /// The first page of `id`'s line, then every window that leads back to it.
    pub fn family(&self, id: &str) -> Vec<String> {
        let mut v: Vec<String> = self.line(id).pop().into_iter().collect();
        v.extend(self.windows_of(id));
        v
    }

    /// What is claimed once `claimed` are: every window those pages opened too.
    pub fn with_theirs(&self, claimed: &HashSet<String>) -> HashSet<String> {
        let mut all = claimed.clone();
        all.extend(self.by_id.keys().filter(|w| self.line(w).iter().any(|p| claimed.contains(p))).cloned());
        all
    }

    pub fn show(&self, id: &str) -> Value {
        let w = self.by_id.get(id);
        json!({ "tab": id, "url": w.map(|w| w.url.as_str()).unwrap_or(""), "title": w.map(|w| w.title.as_str()).unwrap_or("") })
    }

    /// The windows `id`'s own page has opened since `since` were known.
    pub fn new_since(&self, id: &str, since: u64) -> Vec<Value> {
        let mut v: Vec<(u64, &String)> = self.by_id.iter().filter(|(_, w)| w.opener == id && w.n > since && !w.closed).map(|(i, w)| (w.n, i)).collect();
        v.sort_unstable();
        v.into_iter().map(|(_, i)| self.show(i)).collect()
    }
}

static WINDOWS: LazyLock<Mutex<Windows>> = LazyLock::new(Default::default);

pub fn with<T>(f: impl FnOnce(&mut Windows) -> T) -> T {
    f(&mut WINDOWS.lock().unwrap_or_else(|p| p.into_inner()))
}

/// How many windows have opened so far; pass it to [`Windows::new_since`].
pub fn mark() -> u64 {
    with(|w| w.count)
}

pub fn opened_by_a_page(id: &str) -> bool {
    with(|w| w.by_id.contains_key(id))
}

/// The target a page's DevTools address names (`…/devtools/page/<id>`).
pub fn target_of(ws_url: &str) -> &str {
    ws_url.rsplit('/').next().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opened(w: &mut Windows, id: &str, opener: Option<&str>) -> bool {
        let mut t = json!({ "targetId": id, "type": "page", "url": format!("https://{id}.test/"), "title": id });
        if let Some(o) = opener { t["openerId"] = json!(o); }
        w.hear("Target.targetCreated", &json!({ "targetInfo": t }))
    }
    fn set(v: &[&str]) -> HashSet<String> { v.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn a_sessions_windows_are_the_ones_that_lead_back_to_its_page() {
        let mut w = Windows::default();
        assert!(opened(&mut w, "pop", Some("mine")) && opened(&mut w, "pop2", Some("pop")) && opened(&mut w, "peer", Some("theirs")));
        assert!(!opened(&mut w, "devtools", None), "a tab nobody's page opened is not a window of one");
        assert!(!opened(&mut w, "pop", Some("mine")), "heard twice, by two connections");
        for from in ["mine", "pop", "pop2"] {
            assert_eq!(w.windows_of(from), ["pop", "pop2"], "the same from {from}");
        }
        assert_eq!(w.windows_of("theirs"), ["peer"]);
        assert_eq!(w.with_theirs(&set(&["mine"])), set(&["mine", "pop", "pop2"]), "a peer is never given these");
        assert_eq!(w.new_since("mine", 0).len(), 1, "a page answers for its own windows only");
        assert_eq!(w.new_since("mine", 1).len(), 0);
    }

    #[test]
    fn a_window_that_closed_leads_back_to_the_nearest_open_page() {
        let mut w = Windows::default();
        opened(&mut w, "pop", Some("mine"));
        opened(&mut w, "pop2", Some("pop"));
        w.hear("Target.targetDestroyed", &json!({ "targetId": "pop2" }));
        assert_eq!(w.back_from("pop2", &set(&["mine", "pop"])).as_deref(), Some("pop"));
        assert_eq!(w.back_from("pop2", &set(&["mine"])).as_deref(), Some("mine"));
        assert_eq!(w.back_from("mine", &set(&["other"])), None, "a first page has nowhere to go back to");
        assert_eq!(w.windows_of("mine"), ["pop"]);
    }

    #[test]
    fn two_pages_that_name_each_other_end() {
        let mut w = Windows::default();
        opened(&mut w, "a", Some("b"));
        opened(&mut w, "b", Some("a"));
        assert_eq!(w.windows_of("a").len() + w.windows_of("b").len(), 2);
    }
}
