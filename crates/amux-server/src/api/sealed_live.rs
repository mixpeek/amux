//! What sealed workers really have, read from the processes that are running.
//!
//! The boundary (customer_isolation.rs) is made at launch and never changed after. A server that is updated goes on with the
//! workers it finds, so one launched before a rule existed runs without it for as long as it lives, and a report made from
//! the settings says all is well (security, 2026-12-27: an agent two days old had the machine's network and the model key).
//!
//! So: at start, a sealed worker that lacks what a new one gets is ended. Its next message or schedule starts it again,
//! inside today's boundary, with its conversation. And the two lines of `customer_isolation::report` about networks and keys
//! come from here: true only when every sealed process there is agrees.
use serde_json::{json, Value};

/// Names a sealed worker holds only when it was given the customer's own model access.
const KEYS: [&str; 3] = ["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN", "OPENAI_API_KEY"];

/// One process inside a sandbox, and whose it is.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Seen {
    pid: i32,
    lane: String,
    own_net: bool,
    /// The NAME of a key it holds. Never the value.
    key: Option<&'static str>,
    /// Whether the filter on system calls (sealed_calls.rs) is on it.
    filtered: bool,
}

/// The worker a process belongs to and the key it holds, from its environment. Values are looked at for the name alone.
fn who(environ: &[u8]) -> Option<(String, Option<&'static str>)> {
    let (mut lane, mut key) = (None, None);
    for e in environ.split(|b| *b == 0) {
        let Some(i) = e.iter().position(|b| *b == b'=') else { continue };
        let (k, v) = (&e[..i], &e[i + 1..]);
        if matches!(k, b"AMUX_WORKER" | b"AMUX_SESSION") && !v.is_empty() {
            lane = Some(String::from_utf8_lossy(v).into_owned());
        }
        key = key.or_else(|| KEYS.iter().copied().find(|n| n.as_bytes() == k && !v.is_empty()));
    }
    lane.map(|l| (l, key))
}

/// The kernel's word on the filter. True as well for the two programs that are there before it is put on: bwrap, and the
/// forwarder of sealed_net.rs.
fn filtered(status: &str, exe: &str, first_argument: &str) -> bool {
    status.lines().any(|l| l.strip_prefix("Seccomp:").is_some_and(|v| v.trim() == "2")) || exe == "bwrap" || (exe.starts_with("amux-server") && first_argument.starts_with("sealed-net"))
}

/// What a new worker would have and this one does not.
fn lacks(s: &Seen, network: bool, relay: bool) -> Vec<&'static str> {
    let mut v = vec![];
    if network && !s.own_net {
        v.push("a network of its own");
    }
    // It is put on by what enters that network, so a server that wants the one has the other.
    if network && !s.filtered {
        v.push("the filter on system calls");
    }
    if relay && s.key.is_some() {
        v.push("the model relay in place of a key");
    }
    v
}

/// Every process of this user in a mount namespace that is not this server's. None where there is no /proc to read.
fn seen() -> Option<Vec<Seen>> {
    let ns = |pid: &str, n: &str| std::fs::read_link(format!("/proc/{pid}/ns/{n}")).ok();
    let (mnt, net) = (ns("self", "mnt")?, ns("self", "net")?);
    let mut all = vec![];
    for d in std::fs::read_dir("/proc").ok()?.flatten() {
        let name = d.file_name().to_string_lossy().into_owned();
        // One that ends while it is read, or is another user's, is not a worker's that runs.
        let (Ok(pid), Some(m), Some(n)) = (name.parse::<i32>(), ns(&name, "mnt"), ns(&name, "net")) else {
            continue;
        };
        if m == mnt {
            continue;
        }
        if let Some((lane, key)) = std::fs::read(d.path().join("environ")).ok().and_then(|e| who(&e)) {
            let text = |f: &str| std::fs::read_to_string(d.path().join(f)).unwrap_or_default();
            let exe = std::fs::read_link(d.path().join("exe")).ok().and_then(|p| Some(p.file_name()?.to_string_lossy().into_owned())).unwrap_or_default();
            let filtered = filtered(&text("status"), &exe, text("cmdline").split('\0').nth(1).unwrap_or_default());
            all.push(Seen {
                pid,
                lane,
                own_net: n != net,
                key,
                filtered,
            });
        }
    }
    Some(all)
}

fn wanted() -> (bool, bool) {
    (super::sealed_net::wanted(), super::model_relay::on())
}

/// At start, before any worker is served: the sealed ones that an older server launched without today's rules are ended.
pub fn end_outdated() {
    let (network, relay) = wanted();
    let Some(all) = seen() else { return };
    let mut said = std::collections::BTreeMap::<&str, Vec<&str>>::new();
    for s in &all {
        let l = lacks(s, network, relay);
        if l.is_empty() {
            continue;
        }
        said.entry(&s.lane).or_insert(l);
        // SAFETY: a signal to a process of this user, found in /proc a moment ago.
        unsafe { libc::kill(s.pid, libc::SIGKILL) };
    }
    for (lane, lacks) in &said {
        tracing::warn!(session = %lane, lacks = %lacks.join(", "), measured = true, n_considered = all.len(), verdict = "sealed_worker_outdated_ended",
            "a sealed worker ran under older rules than this server's; it was ended, and starts again inside the new ones at its next message");
    }
    tracing::info!(
        ended = said.len(),
        measured = true,
        n_considered = all.len(),
        verdict = "sealed_workers_checked",
        "the sealed workers that were running were looked at"
    );
}

/// `(every one has a network of its own, none holds a key, the count behind both)`. None where it could not be read.
pub(crate) fn measured() -> Option<(bool, bool, Value)> {
    let all = seen()?;
    let bad: Vec<Value> = all
        .iter()
        .filter_map(|s| {
            let l = lacks(s, true, true);
            (!l.is_empty()).then(|| json!({ "worker": s.lane, "pid": s.pid, "lacks": l }))
        })
        .collect();
    Some((
        all.iter().all(|s| s.own_net),
        all.iter().all(|s| s.key.is_none()),
        json!({ "measured": true, "n_considered": all.len(), "outdated": bad }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_is_known_by_its_environment_and_a_key_by_its_name_alone() {
        let e = b"PATH=/bin\0AMUX_WORKER=desk\0ANTHROPIC_API_KEY=not-shown\0";
        let (lane, key) = who(e).unwrap();
        assert_eq!((lane.as_str(), key), ("desk", Some("ANTHROPIC_API_KEY")));
        // What a new launch has: the worker's own token for the relay.
        assert_eq!(
            who(b"AMUX_SESSION=desk\0ANTHROPIC_AUTH_TOKEN=t\0ANTHROPIC_BASE_URL=http://127.0.0.1:8924\0"),
            Some(("desk".into(), None))
        );
        assert_eq!(
            who(b"AMUX_SESSION=desk\0ANTHROPIC_API_KEY=\0"),
            Some(("desk".into(), None)),
            "an empty one gives nothing"
        );
        assert_eq!(who(b"PATH=/bin\0"), None);
    }

    #[test]
    fn an_older_launch_lacks_what_a_new_one_gets() {
        let s = |own_net, key| Seen {
            pid: 1,
            lane: "desk".into(),
            own_net,
            key,
            filtered: true,
        };
        let (old, new) = (s(false, Some("ANTHROPIC_API_KEY")), s(true, None));
        assert_eq!(lacks(&old, true, true).len(), 2);
        assert!(lacks(&new, true, true).is_empty());
        assert_eq!(lacks(&s(false, None), true, true), ["a network of its own"]);
        assert_eq!(lacks(&s(true, Some("OPENAI_API_KEY")), true, true), ["the model relay in place of a key"]);
        assert!(lacks(&old, false, false).is_empty(), "a server that wants neither ends nobody");
    }

    #[test]
    fn a_worker_from_before_the_filter_is_ended_and_what_makes_the_sandbox_is_not_taken_for_one() {
        let (on, off) = ("Name:\tclaude\nSeccomp:\t2\nSeccomp_filters:\t1\n", "Name:\tclaude\nSeccomp:\t0\nSeccomp_filters:\t0\n");
        assert!(filtered(on, "claude", "--model") && !filtered(off, "claude", "--model"));
        assert!(filtered(off, "bwrap", "--die-with-parent") && filtered(off, "amux-server-rs (deleted)", "sealed-net-forward"));
        assert!(!filtered(off, "amux-server-rs", "serve") && !filtered(off, "bash", "sealed-net-forward"));
        let old = Seen { pid: 1, lane: "desk".into(), own_net: true, key: None, filtered: false };
        assert_eq!(lacks(&old, true, true), ["the filter on system calls"]);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn this_very_process_is_not_taken_for_a_sealed_one() {
        let all = seen().expect("/proc is there");
        assert!(all.iter().all(|s| s.pid != std::process::id() as i32));
    }
}
