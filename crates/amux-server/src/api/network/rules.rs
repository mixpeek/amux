//! What is worth a person's attention, decided by plain rules. No model runs here (Vision A24):
//! a rule can only say what it saw, and a worker is asked when somebody wants to know why.

use super::store;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashSet;

/// One thing found. `key` names the fact, so seeing it again is the same finding.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub key: String,
    /// `network` or `security`: the tab it belongs to.
    pub area: &'static str,
    /// The source whose reading it rests on. Only a good reading of that source can clear it.
    pub source: &'static str,
    /// 1 to note, 2 to look at, 3 soon, 4 now.
    pub severity: u8,
    pub title: String,
    pub why: Vec<String>,
    pub fix: String,
    pub entity: String,
    /// Stays until a person answers it, even when the fact is no longer there.
    pub sticky: bool,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Listener {
    pub process: String,
    pub port: u16,
    pub worker: String,
}

/// What the rules read. `None` is a source that could not be read, never an empty one.
#[derive(Debug, Default)]
pub struct Seen {
    pub new_devices: Vec<(String, String, bool)>,
    pub unreviewed: usize,
    pub firewall_on: Option<bool>,
    pub listeners: Option<Vec<Listener>>,
    pub gateway: String,
    pub gateway_ports: Option<Vec<u16>>,
    pub exploited: Option<Vec<String>>,
    /// The last samples, newest first: (router loss %, internet loss %).
    pub loss: Vec<(Option<f64>, Option<f64>)>,
}

/// Services that give data or control to whoever can reach them.
pub const RISKY: &[(u16, &str, u8)] = &[
    (21, "FTP file sharing", 3), (22, "remote login (SSH)", 2), (23, "Telnet", 4), (445, "file sharing (SMB)", 2),
    (548, "file sharing (AFP)", 2), (2375, "Docker control without a password", 4), (3283, "Apple Remote Desktop", 2), (3306, "a MySQL database", 3),
    (3389, "Windows remote desktop", 3), (5432, "a Postgres database", 3), (5900, "screen sharing (VNC)", 3),
    (6379, "a Redis database", 3), (9200, "an Elasticsearch database", 3), (11211, "a Memcached store", 3), (27017, "a MongoDB database", 3),
];

pub fn risky(port: u16) -> Option<(&'static str, u8)> {
    RISKY.iter().find(|r| r.0 == port).map(|r| (r.1, r.2))
}

fn all(list: &[(Option<f64>, Option<f64>)], n: usize, f: impl Fn(&(Option<f64>, Option<f64>)) -> bool) -> bool {
    list.len() >= n && list[..n].iter().all(f)
}

pub fn judge(s: &Seen) -> Vec<Finding> {
    let mut out = Vec::new();
    for (id, name, private) in &s.new_devices {
        out.push(Finding {
            key: format!("device:{id}"), area: "security", source: "devices", severity: if *private { 1 } else { 2 },
            title: format!("New device on your network: {name}"),
            why: vec![
                "It was not here when amux started watching this network.".into(),
                if *private { "It uses a private address, as phones and laptops do, so it may be one you know under a new address.".into() } else { "Its hardware address is a fixed one.".into() },
            ],
            fix: "Say whether you know it. If nobody does, change the Wi-Fi password.".into(), entity: id.clone(), sticky: true,
        });
    }
    let open: Vec<(&Listener, &str, u8)> = s.listeners.iter().flatten().filter_map(|l| risky(l.port).map(|(n, v)| (l, n, v))).collect();
    if s.firewall_on == Some(false) {
        let mut why = vec!["Every service on this machine that listens on the network can be reached by any device on it.".to_string()];
        // The combination is what makes it matter: an open door, something behind it, and a stranger near it.
        if !open.is_empty() {
            let mut names: Vec<&str> = open.iter().map(|o| o.1).collect();
            names.sort_unstable();
            names.dedup();
            why.push(format!("Reachable now: {}.", names.join(", ")));
        }
        if s.unreviewed > 0 {
            why.push(format!("{} on this network {} not been reviewed.", if s.unreviewed == 1 { "1 device".to_string() } else { format!("{} devices", s.unreviewed) }, if s.unreviewed == 1 { "has" } else { "have" }));
        }
        out.push(Finding {
            key: "firewall:off".into(), area: "security", source: "firewall", severity: if open.is_empty() { 2 } else { 3 },
            title: "This machine's firewall is off".into(), why,
            fix: "Turn it on in System Settings, Network, Firewall.".into(), entity: "this".into(), sticky: false,
        });
    }
    let mut seen = HashSet::new();
    for (l, what, sev) in open {
        if !seen.insert(l.port) {
            continue;
        }
        let shut = s.firewall_on == Some(true);
        out.push(Finding {
            key: format!("listen:{}", l.port), area: "security", source: "services", severity: if shut { 1 } else { sev },
            title: format!("Open to the network: {what}"),
            why: vec![
                format!("{} accepts connections on port {} from other devices{}.", l.process, l.port, if l.worker.is_empty() { String::new() } else { format!(", started by the worker {}", l.worker) }),
                if shut { "The firewall is on and may still block it.".into() } else { "Nothing on this machine is known to block it.".into() },
            ],
            fix: "Turn the service off if nobody uses it, or have it listen on this machine only.".into(), entity: "this".into(), sticky: false,
        });
    }
    for (port, what, sev) in s.gateway_ports.iter().flatten().filter_map(|p| risky(*p).map(|(n, v)| (*p, n, v))) {
        out.push(Finding {
            key: format!("router:{port}"), area: "security", source: "router", severity: sev,
            title: format!("Your router offers {what}"),
            why: vec![format!("{} answers on port {port} to devices on your network.", s.gateway), "This says nothing about whether it is reachable from the internet.".into()],
            fix: "Turn it off in the router's settings unless you use it.".into(), entity: "router".into(), sticky: false,
        });
    }
    if let Some(list) = s.exploited.as_ref().filter(|l| !l.is_empty()) {
        out.push(Finding {
            key: "vuln:exploited".into(), area: "security", source: "vulnerabilities", severity: 4,
            title: format!("{} known to be used by attackers may apply here", if list.len() == 1 { "1 flaw".to_string() } else { format!("{} flaws", list.len()) }),
            why: list.iter().take(4).cloned().collect(),
            fix: "Install the pending system update, then look again.".into(), entity: "this".into(), sticky: false,
        });
    }
    // Three in a row: one lost packet is not news.
    if all(&s.loss, 3, |l| l.0.is_some_and(|x| x >= 30.0)) {
        out.push(Finding {
            key: "loss:router".into(), area: "network", source: "latency", severity: 3, title: "Packets are being lost before they reach the router".into(),
            why: vec!["At least 3 in 10 went missing in each of the last three checks.".into(), "The fault is between this machine and the router: Wi-Fi signal, a cable, or the router itself.".into()],
            fix: "Run \"Why is it slow?\" for the full path.".into(), entity: "router".into(), sticky: false,
        });
    } else if all(&s.loss, 3, |l| l.1.is_some_and(|x| x >= 30.0)) {
        out.push(Finding {
            key: "loss:internet".into(), area: "network", source: "latency", severity: 3, title: "The internet connection is dropping packets".into(),
            why: vec!["At least 3 in 10 went missing in each of the last three checks, and the router itself answers.".into()],
            fix: "Run \"Why is it slow?\", then restart the modem or call the provider with the result.".into(), entity: "internet".into(), sticky: false,
        });
    }
    out
}

/// Record what the rules said. A finding that is gone is resolved only when its source was
/// read this time: a feed that stopped proves nothing. A dismissed one stays dismissed, and one
/// that was resolved comes back as new.
pub fn record(c: &Connection, now: i64, found: &[Finding], read_ok: &HashSet<&str>) -> rusqlite::Result<usize> {
    let mut fresh = 0;
    let mut here = HashSet::new();
    for f in found {
        here.insert(f.key.clone());
        let body = json!({"severity": f.severity, "title": f.title, "why": f.why, "fix": f.fix, "entity": f.entity, "sticky": f.sticky}).to_string();
        let old: Option<(String, String)> = c.query_row("SELECT id,status FROM findings WHERE key=?1", [&f.key], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        match old {
            None => {
                c.execute("INSERT INTO findings(id,key,area,source,body,first,last) VALUES(?1,?2,?3,?4,?5,?6,?6)", params![format!("f_{}", super::super::bookings::new_id(16)), f.key, f.area, f.source, body, now])?;
                store::event(c, now, "finding", &f.entity, &f.title)?;
                fresh += 1;
            }
            Some((id, status)) => {
                c.execute("UPDATE findings SET body=?2,last=?3 WHERE id=?1", params![id, body, now])?;
                if status == "resolved" && !f.sticky {
                    c.execute("UPDATE findings SET status='new',worker='' WHERE id=?1", [&id])?;
                    c.execute("INSERT INTO notes(finding,ts,by,status,note) VALUES(?1,?2,'amux','new','It is back.')", params![id, now])?;
                    fresh += 1;
                }
            }
        }
    }
    for f in store::rows(c, "SELECT id,key,source,body FROM findings WHERE status IN ('new','investigating')", &[], &["body"])? {
        let (id, key, source) = (f["id"].as_str().unwrap_or(""), f["key"].as_str().unwrap_or(""), f["source"].as_str().unwrap_or(""));
        if here.contains(key) || f["body"]["sticky"] == Value::Bool(true) || !read_ok.contains(source) {
            continue;
        }
        c.execute("UPDATE findings SET status='resolved' WHERE id=?1", [id])?;
        c.execute("INSERT INTO notes(finding,ts,by,status,note) VALUES(?1,?2,'amux','resolved','A fresh check no longer finds it.')", params![id, now])?;
    }
    Ok(fresh)
}
