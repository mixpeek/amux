//! The questions a network engineer asks first, run as a fixed list of checks. Each step says what
//! it found in plain words and keeps the raw numbers; the answer is the first step that explains
//! the problem. A caller picks a question and a target, never a command.

use super::sense::{self, run};
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Step {
    pub label: &'static str,
    /// ok, warn, bad or skip.
    pub state: &'static str,
    pub said: String,
}

fn step(label: &'static str, state: &'static str, said: impl Into<String>) -> Step {
    Step { label, state, said: said.into() }
}

pub type Ping = Result<(f64, Option<f64>), String>;

/// What "Why is it slow?" measured.
pub struct Slow {
    pub gateway: Ping,
    pub internet: Ping,
    pub dns: Result<f64, String>,
    /// The program sending or receiving most, and its Mbps.
    pub busiest: Option<(String, f64)>,
    pub overloaded: Option<String>,
}

fn ping_step(label: &'static str, p: &Ping, slow_ms: f64) -> Step {
    match p {
        Err(e) => step(label, "skip", format!("Could not measure: {e}.")),
        Ok((l, _)) if *l >= 100.0 => step(label, "bad", "No answer."),
        Ok((l, Some(ms))) if *l >= 5.0 => step(label, "bad", format!("{l:.0}% of packets lost, {ms:.0} ms.")),
        Ok((_, Some(ms))) if *ms > slow_ms => step(label, "warn", format!("{ms:.0} ms, which is slow.")),
        Ok((_, Some(ms))) => step(label, "ok", format!("{ms:.0} ms, nothing lost.")),
        Ok(_) => step(label, "skip", "No timing came back."),
    }
}

/// `(steps, title, what to do)`.
pub fn slow(s: &Slow) -> (Vec<Step>, String, String) {
    let (g, i) = (ping_step("To your router", &s.gateway, 30.0), ping_step("Out to the internet", &s.internet, 120.0));
    let d = match &s.dns {
        Err(e) => step("Looking up names (DNS)", "bad", format!("Failed: {e}.")),
        Ok(ms) if *ms > 200.0 => step("Looking up names (DNS)", "warn", format!("{ms:.0} ms, which is slow.")),
        Ok(ms) => step("Looking up names (DNS)", "ok", format!("{ms:.0} ms.")),
    };
    let b = match &s.busiest {
        None => step("Heavy users on this machine", "skip", "Not measured yet."),
        Some((n, m)) if *m >= 20.0 => step("Heavy users on this machine", "warn", format!("{n} is moving {m:.0} Mbps.")),
        Some((n, m)) => step("Heavy users on this machine", "ok", format!("Nothing heavy. The most is {n} at {m:.1} Mbps.")),
    };
    let poor = |x: &Step| x.state == "bad" || x.state == "warn";
    // Many routers do not answer ping. That is only a fault when nothing beyond them answers either.
    let gateway_silent = matches!(&s.gateway, Ok((l, _)) if *l >= 100.0) && matches!(i.state, "ok" | "warn");
    let g = if gateway_silent { step("To your router", "skip", "The router does not answer pings, which is normal for some.") } else { g };
    let (title, next) = if g.state == "bad" && i.state == "bad" && matches!(&s.gateway, Ok((l, _)) if *l >= 100.0) {
        ("This machine cannot reach your router", "Check that Wi-Fi or the cable is connected, then restart the router.")
    } else if poor(&g) {
        ("The slow part is between this machine and your router", "Move closer to the router or use a cable, and look for something heavy on the Wi-Fi.")
    } else if poor(&i) {
        ("Your own network is fine. The slow part is the internet connection", "Restart the modem. If it stays slow, send this result to your provider.")
    } else if poor(&d) {
        ("Connections are fine, but looking up names is slow", "Use another name server, such as 1.1.1.1, in the router or on this machine.")
    } else if b.state == "warn" {
        ("The network is healthy, but one program is using a lot of it", "Pause that program, or let it finish, and try again.")
    } else if g.state == "skip" && i.state == "skip" {
        ("The path could not be measured", "See each step for why.")
    } else {
        ("The network looks healthy right now", "If one site is slow, use \"Can't reach something?\" with its address.")
    };
    let mut steps = vec![g, i, d, b];
    if let Some(why) = &s.overloaded {
        steps.push(step("This machine", "warn", format!("It is overloaded ({why}), so the timings above can read high.")));
    }
    let next = if s.overloaded.is_some() && title.contains("slow part") { format!("This machine is overloaded, so check again when it is quieter before blaming the network. {next}") } else { next.to_string() };
    (steps, title.to_string(), next)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    /// http or https when a page can be asked for.
    pub scheme: Option<&'static str>,
}

/// What a person typed: an address, a name, a name and port, or a link.
pub fn target(s: &str) -> Result<Target, String> {
    let s = s.trim();
    let (scheme, rest) = match s.split_once("://") {
        Some(("https", r)) => (Some("https"), r),
        Some(("http", r)) => (Some("http"), r),
        Some(_) => return Err("Use a web address, a name or an IP address.".into()),
        None => (None, s),
    };
    let rest = rest.split(['/', '?', '#']).next().unwrap_or("");
    // "[::1]" has colons and no port.
    let v6 = rest.parse::<std::net::Ipv6Addr>().is_ok() || rest.ends_with(']');
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) if !v6 => (h, Some(p.parse::<u16>().ok().filter(|p| *p > 0).ok_or("That port is not a number from 1 to 65535.")?)),
        _ => (rest, None),
    };
    let host = host.trim_matches(|c| c == '[' || c == ']').to_lowercase();
    let port = port.unwrap_or(if scheme == Some("http") { 80 } else { 443 });
    let plain = !host.is_empty() && host.len() <= 253 && !host.starts_with(['-', '.']) && host.chars().all(|c| c.is_ascii_alphanumeric() || ".-:_".contains(c));
    if !plain {
        return Err("Type a name such as example.com, an IP address or a link.".into());
    }
    if refused(&host) {
        return Err("amux does not check that address: cloud machines keep their credentials there.".into());
    }
    let scheme = scheme.or(match port { 443 | 8443 => Some("https"), 80 | 8080 => Some("http"), _ => None });
    Ok(Target { host, port, scheme })
}

/// Link-local addresses, where clouds serve machine credentials, by number or by name.
pub fn refused(host: &str) -> bool {
    host == "metadata" || host.contains("metadata.google") || match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(a)) => a.is_link_local() || a.is_unspecified() || a.is_multicast() || a.is_broadcast(),
        Ok(std::net::IpAddr::V6(a)) => a.is_unspecified() || a.is_multicast() || (a.segments()[0] & 0xffc0) == 0xfe80 || a.to_ipv4_mapped().is_some_and(|b| b.is_link_local()) || a.segments()[0] == 0xfd00 && a.segments()[1] == 0xec2,
        // 2852039166 and 0xa9fea9fe are the same address in other clothes.
        Err(_) => host.starts_with("0x") || host.chars().all(|c| c.is_ascii_digit() || c == '.'),
    }
}

/// What curl said: name lookup, connect, TLS and first byte in seconds, the status, and its exit reason.
pub fn parse_curl(t: &str) -> Option<([f64; 4], u16, u16)> {
    let w: Vec<&str> = t.split_whitespace().collect();
    Some(([w.first()?.parse().ok()?, w.get(1)?.parse().ok()?, w.get(2)?.parse().ok()?, w.get(3)?.parse().ok()?], w.get(4)?.parse().ok()?, w.get(5)?.parse().ok()?))
}

pub struct Reach {
    pub target: Target,
    /// None when the target is already an address.
    pub names: Option<Result<Vec<String>, String>>,
    pub ping: Ping,
    pub port: Result<bool, String>,
    pub page: Option<Result<([f64; 4], u16, u16), String>>,
    pub hops: Result<Vec<String>, String>,
}

pub fn reach(r: &Reach) -> (Vec<Step>, String, String) {
    let (h, p) = (&r.target.host, r.target.port);
    let mut s = Vec::new();
    let name_bad = match &r.names {
        None => false,
        Some(Ok(a)) if !a.is_empty() => { s.push(step("Find its address", "ok", a.join(", "))); false }
        Some(Ok(_)) => { s.push(step("Find its address", "bad", "The name has no address.")); true }
        Some(Err(e)) => { s.push(step("Find its address", "bad", format!("Failed: {e}."))); true }
    };
    let open = r.port.as_ref().is_ok_and(|x| *x);
    s.push(match &r.ping {
        Ok((l, _)) if *l >= 100.0 => step("Answers a ping", "skip", if open { "No, but the port answers, so pings are being blocked." } else { "No. Many machines ignore pings, so this alone proves nothing." }),
        p => ping_step("Answers a ping", p, 200.0),
    });
    s.push(match &r.port {
        Err(e) => step("Port open", "skip", format!("Could not measure: {e}.")),
        Ok(true) => step("Port open", "ok", format!("Port {p} accepts connections.")),
        Ok(false) => step("Port open", "bad", format!("Port {p} did not accept a connection.")),
    });
    let mut cert = false;
    let mut http = 0;
    if let Some(page) = &r.page {
        s.push(match page {
            Err(e) => step("Page answers", "bad", format!("Failed: {e}.")),
            // 60, 51 and 35 are curl's words for a certificate it does not trust, one for another name, and a failed handshake.
            Ok((_, _, c @ (60 | 51 | 35))) => { cert = true; step("Secure connection", "bad", match c { 35 => "The two sides could not agree on a secure connection.", 51 => "The certificate is for another name.", _ => "The certificate is not trusted: expired, self-signed or for another name." }) }
            Ok((_, 0, c)) => step("Page answers", "bad", format!("Nothing came back (curl error {c}).")),
            Ok((t, code, _)) => {
                http = *code;
                step("Page answers", if *code >= 500 { "bad" } else if t[3] > 2.0 || *code >= 400 { "warn" } else { "ok" }, format!("HTTP {code} in {:.0} ms.", t[3] * 1000.0))
            }
        });
    }
    if let Ok(hops) = &r.hops {
        let last = hops.iter().rposition(|x| x != "*").map(|i| i + 1).unwrap_or(0);
        s.push(step("Path there", if last == 0 { "skip" } else { "ok" }, if last == 0 { "No step on the way answered.".to_string() } else { format!("{last} step{} answered: {}", if last == 1 { "" } else { "s" }, hops[..last].join(" → ")) }));
    }
    let (title, next) = if name_bad {
        (format!("{h} cannot be found"), "Check the spelling. If the name is right, the name server is at fault: try another one.")
    } else if r.port.is_err() {
        (format!("{h} could not be checked"), "See each step for why.")
    } else if !open && matches!(&r.ping, Ok((l, _)) if *l < 100.0) {
        (format!("{h} is up, but nothing accepts connections on port {p}"), "The service is stopped, listens on another port, or a firewall blocks this one.")
    } else if !open {
        (format!("{h} does not answer"), "It is off, on another network, or blocked. The path shows how far the packets got.")
    } else if cert {
        (format!("{h} answers, but its certificate has a problem"), "Renew or replace the certificate on that server. Do not sign in until it is fixed.")
    } else if http >= 500 {
        (format!("You can reach {h}. The site itself is failing"), "Nothing on your network will fix this. Its owner has to.")
    } else if r.page.as_ref().is_some_and(|x| !matches!(x, Ok((_, c, _)) if *c > 0)) {
        (format!("Port {p} on {h} is open, but no page came back"), "The service may expect another protocol, or is stuck.")
    } else {
        (format!("{h} is reachable"), "If it still fails for you, the problem is in the app or the account, past the network.")
    };
    (s, title, next.to_string())
}

pub fn parse_hops(t: &str) -> Vec<String> {
    t.lines().filter_map(|l| {
        let mut w = l.split_whitespace();
        w.next()?.parse::<u32>().ok()?;
        let a = w.next()?;
        Some(if a.parse::<std::net::IpAddr>().is_ok() { a.to_string() } else { "*".into() })
    }).collect()
}

fn result(steps: Vec<Step>, title: String, next: String) -> Value {
    json!({"title": title, "next": next, "steps": steps, "measured": steps.iter().any(|s| s.state != "skip"), "n_considered": steps.len()})
}

pub fn run_slow(gateway: Option<String>, busiest: Option<(String, f64)>) -> Value {
    let (g, i, d) = std::thread::scope(|s| {
        let g = s.spawn(|| gateway.as_deref().map_or(Err("no router was found".into()), |g| sense::ping(g, 8)));
        let i = s.spawn(|| sense::ping(&super::outside(), 8));
        let d = s.spawn(|| sense::dns("example.com").map(|x| x.0));
        let lost = || "the check stopped".to_string();
        (g.join().unwrap_or(Err(lost())), i.join().unwrap_or(Err(lost())), d.join().unwrap_or(Err(lost())))
    });
    let (s, t, n) = slow(&Slow { gateway: g, internet: i, dns: d, busiest, overloaded: crate::runtime_jobs::host_guard::critical_now() });
    result(s, t, n)
}

pub fn run_reach(t: Target) -> Value {
    let ip = t.host.parse::<std::net::IpAddr>().is_ok();
    // A name can lead to an address amux refuses, so what it resolves to is checked too, and
    // every later step uses that one answer.
    let names = (!ip).then(|| {
        use std::net::ToSocketAddrs;
        (t.host.as_str(), t.port).to_socket_addrs().map(|a| { let mut v: Vec<String> = a.map(|x| x.ip().to_string()).collect(); v.sort_by_key(|x| x.contains(':')); v.dedup(); v }).map_err(|_| "no name server knew it".to_string())
    });
    if names.iter().flatten().flatten().any(|a| refused(a)) {
        return result(vec![step("Find its address", "bad", "It leads to an address amux does not check.")], format!("{} was not checked", t.host), "That address is where cloud machines keep their credentials.".into());
    }
    let at = match &names { None => Some(t.host.clone()), Some(Ok(a)) => a.first().cloned(), Some(Err(_)) => None };
    let Some(at) = at else {
        let r = Reach { target: t, names, ping: Err("no address".into()), port: Ok(false), page: None, hops: Err(String::new()) };
        let (s, a, b) = reach(&r);
        return result(s.into_iter().take(1).collect(), a, b);
    };
    let (ping, port, page, hops) = std::thread::scope(|s| {
        let (a, tt) = (at.as_str(), &t);
        let p = s.spawn(move || sense::ping(a, 4));
        let o = s.spawn(move || sense::open_ports(a, &[tt.port]).map(|v| !v.is_empty()));
        let g = s.spawn(move || tt.scheme.map(|sc| {
            let host = if tt.host.contains(':') { format!("[{}]", tt.host) } else { tt.host.clone() };
            let pin = format!("{}:{}:{}", tt.host, tt.port, if a.contains(':') { format!("[{a}]") } else { a.to_string() });
            let url = format!("{sc}://{host}:{}/", tt.port);
            let mut args = vec!["-s", "-o", "/dev/null", "-m", "8", "-w", "%{time_namelookup} %{time_connect} %{time_appconnect} %{time_starttransfer} %{http_code} %{exitcode}"];
            if !ip { args.extend(["--resolve", pin.as_str()]); }
            args.push(&url);
            run("curl", &args, 10).and_then(|x| parse_curl(&x).ok_or_else(|| "curl gave no result".into()))
        }));
        let h = s.spawn(move || run("traceroute", &["-n", "-q", "1", "-w", "1", "-m", "14", a], 12).map(|x| parse_hops(&x)));
        let lost = || "the check stopped".to_string();
        (p.join().unwrap_or(Err(lost())), o.join().unwrap_or(Err(lost())), g.join().unwrap_or(None), h.join().unwrap_or(Err(lost())))
    });
    let (s, a, b) = reach(&Reach { target: t, names, ping, port, page, hops });
    result(s, a, b)
}
