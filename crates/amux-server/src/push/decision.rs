//! The one decision on whether something amux raises reaches the owner's
//! devices (owner, 2026-12-26: "for concierge i'm getting a notification for
//! converse every turn", "a notification every time voice happens", and an
//! "amux events replied in #general" push circled as unwanted).
//!
//! A device notification is for something that needs the owner: a person
//! writing to them, an owner alert, a needs-you. Routine traffic (each line of
//! a voice call's log, an event subscription's post) stays visible in the app
//! and is quiet on the device unless the owner turns its kind on.
//!
//! The owner's choices are the Settings list "Notify me when a worker"
//! (app.js `_NOTIF_KINDS`), written to the `notif_kinds` pref as a JSON object
//! `{kind: bool}` by `_notifSetKind`. Every web push (`push::send_to`) and every
//! Messages notification decision (`conversations::owner_post_decision`, which
//! the page reads through `?notify=1`) asks [`decide`]. Each answer is logged
//! with `verdict=push_sent` or `verdict=push_suppressed reason=...`.

use serde_json::{Map, Value};

/// The pref the Settings kind list writes.
pub const PREF_KEY: &str = "notif_kinds";

/// What a notification is about. The string of each kind is its key in
/// `notif_kinds` and in app.js `_NOTIF_KINDS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A Messages post addressed to the owner (a DM, a mention, a reply in
    /// their thread). The conversation's own settings decide it.
    Message,
    /// A line of a voice call's log (Converse): the owner was on the call.
    Voice,
    /// A post or push from an event subscription ("amux events").
    Events,
    /// A worker met its /goal.
    Goal,
    /// A worker is stopped on a permission prompt.
    Blocked,
    /// Everything else amux pushes: owner alerts, approvals, needs-you, tests.
    /// Always sent; these exist because they need the owner.
    Other,
}

impl Kind {
    /// The key in `notif_kinds`, or None for a kind the list does not carry.
    pub fn key(self) -> Option<&'static str> {
        match self {
            Kind::Voice => Some("voice"),
            Kind::Events => Some("events"),
            Kind::Goal => Some("goal"),
            Kind::Blocked => Some("blocked"),
            Kind::Message | Kind::Other => None,
        }
    }

    /// Whether this kind notifies when the owner never chose. Routine kinds
    /// are quiet by default.
    pub fn default_on(self) -> bool {
        !matches!(self, Kind::Voice | Kind::Events)
    }

    /// The kind of a web push, from its tag (the tags its callers pass).
    pub fn for_tag(tag: &str) -> Kind {
        if tag.starts_with("sub-") {
            Kind::Events
        } else if tag.starts_with("goal-met:") {
            Kind::Goal
        } else if tag.starts_with("goal-prompt:") {
            Kind::Blocked
        } else if tag.starts_with("conv-") {
            Kind::Message
        } else {
            Kind::Other
        }
    }
}

/// The answer, and why. `reason` is what the log line and the page show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    pub send: bool,
    pub reason: &'static str,
}

impl Decision {
    pub fn quiet(reason: &'static str) -> Decision {
        Decision { send: false, reason }
    }
}

/// Send a notification of `kind`, given the owner's `notif_kinds` choices?
/// An explicit choice wins; otherwise the kind's default. `owner_setting`
/// means the owner switched it off, `routine_kind` that it is quiet by default.
pub fn decide(kind: Kind, prefs: &Map<String, Value>) -> Decision {
    let Some(key) = kind.key() else { return Decision { send: true, reason: "needs_owner" } };
    match prefs.get(key).and_then(Value::as_bool) {
        Some(true) => Decision { send: true, reason: "owner_setting" },
        Some(false) => Decision::quiet("owner_setting"),
        None if kind.default_on() => Decision { send: true, reason: "default_on" },
        None => Decision::quiet("routine_kind"),
    }
}

/// The owner's `notif_kinds` choices; empty when unset or unreadable.
pub fn owner_kinds(conn: &rusqlite::Connection) -> Map<String, Value> {
    conn.query_row("SELECT value FROM prefs WHERE key=?1", [PREF_KEY], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|v| serde_json::from_str::<Value>(&v).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn prefs(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn routine_kinds_are_quiet_until_the_owner_turns_them_on() {
        let none = prefs(json!({}));
        assert_eq!(decide(Kind::Voice, &none), Decision::quiet("routine_kind"));
        assert_eq!(decide(Kind::Events, &none), Decision::quiet("routine_kind"));
        let on = prefs(json!({"voice": true, "events": true}));
        assert!(decide(Kind::Voice, &on).send);
        assert!(decide(Kind::Events, &on).send);
        assert_eq!(decide(Kind::Events, &on).reason, "owner_setting");
    }

    #[test]
    fn a_kind_the_owner_switched_off_is_quiet() {
        let none = prefs(json!({}));
        assert!(decide(Kind::Goal, &none).send);
        assert!(decide(Kind::Blocked, &none).send);
        let off = prefs(json!({"goal": false, "blocked": false}));
        assert_eq!(decide(Kind::Goal, &off), Decision::quiet("owner_setting"));
        assert_eq!(decide(Kind::Blocked, &off), Decision::quiet("owner_setting"));
    }

    #[test]
    fn what_needs_the_owner_always_sends() {
        // Messages are decided by the conversation's own settings, alerts and
        // needs-you are why the channel exists; no kind switch reaches them.
        let all_off = prefs(json!({"voice": false, "events": false, "goal": false, "blocked": false, "finished": false}));
        assert!(decide(Kind::Message, &all_off).send);
        assert!(decide(Kind::Other, &all_off).send);
    }

    #[test]
    fn a_push_tag_names_its_kind() {
        assert_eq!(Kind::for_tag("sub-stuck-on-sign-in"), Kind::Events);
        assert_eq!(Kind::for_tag("goal-met:amux"), Kind::Goal);
        assert_eq!(Kind::for_tag("goal-prompt:amux"), Kind::Blocked);
        assert_eq!(Kind::for_tag("conv-g:general"), Kind::Message);
        assert_eq!(Kind::for_tag("owner-alert"), Kind::Other);
        assert_eq!(Kind::for_tag("email-approvals-digest"), Kind::Other);
    }

    #[test]
    fn the_owner_choices_are_read_from_the_pref_the_settings_list_writes() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE prefs (key TEXT PRIMARY KEY, value TEXT)").unwrap();
        assert!(owner_kinds(&c).is_empty());
        c.execute("INSERT INTO prefs VALUES ('notif_kinds', '{\"events\":true,\"goal\":false}')", []).unwrap();
        let k = owner_kinds(&c);
        assert!(decide(Kind::Events, &k).send);
        assert!(!decide(Kind::Goal, &k).send);
        c.execute("UPDATE prefs SET value='not json' WHERE key='notif_kinds'", []).unwrap();
        assert!(owner_kinds(&c).is_empty(), "a broken value falls back to the defaults");
    }
}
