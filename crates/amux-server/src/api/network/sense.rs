//! The sensor: what this machine can see of its network, once a minute, with no special rights
//! and no model. Each source says whether it was read. Names that come off the network (a device's
//! name, a service) are other people's text: they are cut to a short plain set before they are kept.
//!
//! The probes are the system's own programs, not sockets of ours: macOS asks a person before
//! another program may talk to the local network, and answers "no route to host" until they agree.

use super::rules::Listener;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub const MAC: bool = cfg!(target_os = "macos");

/// Stop a program that took too long, and say so if it would not stop.
fn end(ch: &mut Child, cmd: &str) {
    if let Err(e) = ch.kill().and_then(|()| ch.wait()) {
        tracing::warn!(error = %e, cmd, verdict = "network_probe_not_ended", measured = true, n_considered = 1, "a network check did not stop when told to");
    }
}

/// Run a program and give up at `secs`. The reason is said when it gives nothing.
pub fn run(cmd: &str, args: &[&str], secs: u64) -> Result<String, String> {
    use std::io::Read;
    let mut ch = Command::new(cmd).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
        .map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { format!("{cmd} is not installed") } else { format!("{cmd} did not start") })?;
    let pipe = ch.stdout.take().ok_or("no output")?;
    // Read while waiting, so a program with a lot to say is not stuck on a full pipe. The
    // reader ends with the program, and this call ends with the reader.
    let (ended, bytes) = std::thread::scope(|s| {
        let reader = s.spawn(move || {
            let mut b = Vec::new();
            pipe.take(4 << 20).read_to_end(&mut b).map(|_| b)
        });
        let until = Instant::now() + Duration::from_secs(secs);
        let ended = loop {
            match ch.try_wait() {
                Ok(Some(_)) => break true,
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(25)),
                _ => {
                    end(&mut ch, cmd);
                    break false;
                }
            }
        };
        (ended, reader.join())
    });
    let Ok(Ok(bytes)) = bytes else { return Err(format!("what {cmd} said could not be read")) };
    let out = String::from_utf8_lossy(&bytes).into_owned();
    if !ended && out.trim().is_empty() { Err(format!("{cmd} did not answer in {secs} seconds")) } else { Ok(out) }
}

/// Someone else's text, made safe to keep and show: letters, digits and a few marks.
pub fn clean(s: &str) -> String {
    let t: String = s.chars().map(|c| if c.is_alphanumeric() || " ._-'’()+&\"".contains(c) { c } else { ' ' }).collect();
    t.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(48).collect()
}

/// `5c:00:00:00:00:01` from whatever the system printed (`f8:0:0:2:8c:7f`).
pub fn mac(s: &str) -> Option<String> {
    let p: Vec<u8> = s.split(':').map(|x| u8::from_str_radix(x, 16)).collect::<Result<_, _>>().ok()?;
    (p.len() == 6 && p[0] & 1 == 0 && p.iter().any(|b| *b != 0)).then(|| p.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":"))
}

/// An address the device made up, as phones do for each network. It cannot name a maker.
pub fn is_private_mac(m: &str) -> bool {
    u8::from_str_radix(m.get(..2).unwrap_or("0"), 16).unwrap_or(0) & 2 != 0
}

/// `(gateway, interface)` from `route -n get default` or `ip route show default`.
pub fn parse_route(t: &str) -> Option<(String, String)> {
    let after = |k: &str| t.lines().find_map(|l| l.trim().strip_prefix(k).map(|v| v.trim().to_string()));
    if let (Some(g), Some(i)) = (after("gateway:"), after("interface:")) {
        return Some((g, i));
    }
    let w: Vec<&str> = t.lines().next()?.split_whitespace().collect();
    let at = |k: &str| w.iter().position(|x| *x == k).and_then(|i| w.get(i + 1)).map(|s| s.to_string());
    Some((at("via")?, at("dev")?))
}

/// `(ip, mac)` for the neighbours on `iface`, from `arp -an` or `ip neigh`.
pub fn parse_neighbours(t: &str, iface: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = t.lines().filter_map(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        let next = |k: &str| w.iter().position(|x| *x == k).and_then(|i| w.get(i + 1)).copied();
        let (ip, m, dev) = if l.trim_start().starts_with('?') || l.contains(" at ") {
            (w.iter().find(|x| x.starts_with('('))?.trim_matches(|c| c == '(' || c == ')'), next("at")?, next("on")?)
        } else {
            (*w.first()?, next("lladdr")?, next("dev")?)
        };
        (dev == iface && ip.parse::<std::net::Ipv4Addr>().is_ok()).then(|| mac(m).map(|m| (ip.to_string(), m)))?
    }).collect();
    out.sort();
    out.dedup();
    out
}

/// `(loss %, average ms)` from ping's closing lines.
pub fn parse_ping(t: &str) -> Option<(f64, Option<f64>)> {
    let loss = t.lines().find(|l| l.contains("packet loss"))?.split(',').find(|p| p.contains("packet loss"))?.trim().split('%').next()?.trim().parse().ok()?;
    let ms = t.lines().find(|l| l.contains("min/avg/max")).and_then(|l| l.split('=').nth(1)?.trim().split('/').nth(1)?.parse().ok());
    Some((loss, ms))
}

pub fn ping(host: &str, n: u32) -> Result<(f64, Option<f64>), String> {
    let n_s = n.to_string();
    // -t is the whole deadline on a Mac and the hop limit on Linux, where -w is the deadline.
    let wait = if MAC { format!("-t{}", n + 2) } else { format!("-w{}", n + 2) };
    let t = run("ping", &["-n", "-q", "-c", &n_s, "-i", "0.3", &wait, host], u64::from(n) + 4)?;
    parse_ping(&t).ok_or_else(|| "ping gave no result".to_string())
}

/// How long the machine's own resolver takes, in ms, and what it answered.
pub fn dns(name: &str) -> Result<(f64, Vec<String>), String> {
    let t = run("dig", &["+time=2", "+tries=1", name, "A"], 5)?;
    let ms = t.lines().find_map(|l| l.strip_prefix(";; Query time:")).and_then(|v| v.split_whitespace().next()?.parse().ok()).ok_or("the name server did not answer")?;
    Ok((ms, t.lines().filter(|l| !l.starts_with(';')).filter_map(|l| l.split_whitespace().last()).filter(|a| a.parse::<std::net::IpAddr>().is_ok()).map(str::to_string).collect()))
}

/// Bytes in and out of `iface` since it came up: `netstat -ibn` or `/proc/net/dev`.
pub fn parse_counters(t: &str, iface: &str) -> Option<(u64, u64)> {
    for l in t.lines() {
        let w: Vec<&str> = l.split_whitespace().collect();
        if w.first() == Some(&iface) && w.get(2).is_some_and(|x| x.starts_with("<Link")) {
            // The address column can be empty, so count from the end.
            let n = w.len();
            return Some((w.get(n.checked_sub(5)?)?.parse().ok()?, w.get(n.checked_sub(2)?)?.parse().ok()?));
        }
        if let Some(rest) = l.trim_start().strip_prefix(&format!("{iface}:")) {
            let n: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            return Some((*n.first()?, *n.get(8)?));
        }
    }
    None
}

/// Bytes per process id from `nettop -P -L 1 -x -J bytes_in,bytes_out`.
pub fn parse_nettop(t: &str) -> HashMap<u32, (u64, u64)> {
    t.lines().filter_map(|l| {
        let mut p = l.trim_end_matches(',').rsplitn(3, ',');
        let (o, i, who) = (p.next()?.parse().ok()?, p.next()?.parse().ok()?, p.next()?);
        Some((who.rsplit('.').next()?.parse().ok()?, (i, o)))
    }).collect()
}

/// What each process moved since the last look. A connection that closed takes its bytes with it,
/// so a count that fell says nothing and this is a lower bound.
pub fn moved(before: &HashMap<u32, (u64, u64)>, now: &HashMap<u32, (u64, u64)>) -> Vec<(u32, u64, u64)> {
    now.iter().filter_map(|(pid, n)| {
        let b = before.get(pid)?;
        let d = (n.0.saturating_sub(b.0), n.1.saturating_sub(b.1));
        (d.0 + d.1 > 0).then_some((*pid, d.0, d.1))
    }).collect()
}

/// Listening sockets other machines can reach: `netstat -anvW -p tcp` or `ss -ltnpH`. On a Mac
/// lsof shows a person only their own sockets, which leaves out SSH, file and screen sharing.
///
/// Also how many LISTEN lines there were, and how many had an address or owner that did not read.
pub fn parse_listeners(t: &str) -> (Vec<(u32, String, u16)>, usize, usize) {
    let (mut out, mut lines, mut unread) = (BTreeSet::new(), 0, 0);
    // None: not an address. Some(None): only this machine can reach it.
    let wide = |a: &str, sep: char| -> Option<Option<u16>> {
        let (h, p) = a.rsplit_once(sep)?;
        let h = h.trim_matches(|c| c == '[' || c == ']').split('%').next().unwrap_or("");
        if h.starts_with("127.") || h == "::1" || h == "localhost" { Some(None) } else { p.parse().ok().map(Some) }
    };
    for l in t.lines() {
        let w: Vec<&str> = l.split_whitespace().collect();
        if !w.contains(&"LISTEN") { continue }
        lines += 1;
        if l.starts_with("LISTEN") {
            let Some(at) = w.get(3).and_then(|a| wide(a, ':')) else { unread += 1; continue };
            let Some(port) = at else { continue };
            let who = l.split("((\"").nth(1).and_then(|x| x.split('"').next()).unwrap_or("");
            let id = l.split("pid=").nth(1).and_then(|x| x.split(',').next()?.parse().ok()).unwrap_or(0);
            // ss leaves the owner out when it is someone else's; one that is there must read.
            if l.contains("users:") && (id == 0 || who.is_empty()) { unread += 1; }
            out.insert((id, clean(who), port));
        } else if w.first().is_some_and(|x| x.starts_with("tcp")) && w.get(5) == Some(&"LISTEN") {
            let Some(at) = wide(w[3], '.') else { unread += 1; continue };
            let Some(port) = at else { continue };
            // Four counters, then `name:pid`, and a name can hold spaces.
            let rest = w.get(10..).unwrap_or_default();
            let end = rest.iter().position(|x| x.rsplit_once(':').is_some_and(|(_, n)| n.parse::<u32>().is_ok()));
            if end.is_none() { unread += 1; }
            let who = end.map(|e| rest[..=e].join(" ")).unwrap_or_default();
            let (name, id) = who.rsplit_once(':').unwrap_or(("", "0"));
            out.insert((id.parse().unwrap_or(0), clean(name), port));
        } else {
            unread += 1;
        }
    }
    (out.into_iter().collect(), lines, unread)
}

pub fn listeners(owners: &HashMap<u32, (String, String)>) -> Result<Vec<Listener>, String> {
    let t = if MAC { run("netstat", &["-anvW", "-p", "tcp"], 10)? } else { run("ss", &["-ltnpH"], 10)? };
    let (rows, lines, unread) = parse_listeners(&t);
    // Every look asks this, so it is said when it changes. 0: all read. MAX: no LISTEN line at all.
    static LAST: AtomicUsize = AtomicUsize::new(0);
    let now = if lines == 0 { usize::MAX } else { unread };
    if LAST.swap(now, Ordering::Relaxed) != now && now != 0 {
        tracing::warn!(unread, verdict = "network_listeners_unread", measured = lines > 0, n_considered = lines, "some listening services could not be read, so Exposure may be missing them or their names");
    }
    if rows.is_empty() && unread == lines { return Err("the list of listening services could not be read".into()); }
    let mut by: BTreeMap<(String, u16), String> = BTreeMap::new();
    for (pid, name, port) in rows {
        let (full, worker) = owners.get(&pid).cloned().unwrap_or_default();
        // launchd holds the door for the system's own services, so its name says nothing.
        let name = if pid == 1 && MAC { "macOS".to_string() } else if full.is_empty() { name } else { full };
        by.insert((name, port), worker);
    }
    Ok(by.into_iter().map(|((process, port), worker)| Listener { process: if process.is_empty() { "A program amux cannot name".into() } else { process }, port, worker }).collect())
}

/// What a device says it is, asked of the device itself over Bonjour.
pub fn bonjour(ip: &str) -> (String, Vec<String>) {
    let at = format!("@{ip}");
    let ask = |q: &[&str]| {
        let mut a = vec!["+short", "+time=1", "+tries=1", "-p", "5353", at.as_str()];
        a.extend_from_slice(q);
        run("dig", &a, 3).unwrap_or_default().lines().filter(|l| !l.starts_with(';')).map(|l| l.trim_end_matches('.').to_string()).collect::<Vec<_>>()
    };
    let host = ask(&["-x", ip]).first().map(|h| clean(h.trim_end_matches(".local"))).filter(|h| !matches!(h.to_lowercase().as_str(), "none" | "localhost" | "unknown")).unwrap_or_default();
    let mut s: Vec<String> = ask(&["_services._dns-sd._udp.local", "PTR"]).iter().filter_map(|l| l.strip_prefix('_')?.split('.').next().map(clean)).collect();
    s.sort();
    s.dedup();
    s.truncate(24);
    (host, s)
}

/// What kind of thing a device is, from its name and services. Empty when nothing says.
pub fn kind(host: &str, services: &[String]) -> &'static str {
    let h = host.to_lowercase();
    let has = |s: &str| services.iter().any(|x| x == s);
    let named = |l: &[&str]| l.iter().any(|x| h.contains(x));
    if has("ipp") || has("printer") || has("pdl-datastream") { "printer" }
    else if named(&["iphone", "ipad", "android", "pixel", "galaxy"]) { "phone" }
    else if named(&["macbook", "laptop", "thinkpad"]) { "laptop" }
    else if has("googlecast") || named(&["-tv", "appletv", "roku", "bravia"]) { "tv" }
    else if has("ssh") || has("smb") || has("companion-link") || named(&["mac", "desktop", "server"]) { "computer" }
    else if has("airplay") || has("raop") || has("spotify-connect") { "tv" }
    else if has("hap") { "home" }
    else { "" }
}

/// Which of `ports` answer on `host`, a few at a time.
pub fn open_ports(host: &str, ports: &[u16]) -> Result<Vec<u16>, String> {
    let mut out = Vec::new();
    for group in ports.chunks(8) {
        let got: Vec<Result<Option<u16>, String>> = std::thread::scope(|s| {
            let hs: Vec<_> = group.iter().map(|p| s.spawn(move || {
                let port = p.to_string();
                let mut ch = Command::new("nc").args(["-z", if MAC { "-G" } else { "-w" }, "2", host, &port]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|_| "nc is not installed".to_string())?;
                let until = Instant::now() + Duration::from_secs(4);
                loop {
                    match ch.try_wait() {
                        Ok(Some(st)) => return Ok(st.success().then_some(*p)),
                        Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(25)),
                        _ => { end(&mut ch, "nc"); return Ok(None); }
                    }
                }
            })).collect();
            hs.into_iter().map(|h| h.join().unwrap_or(Err("a probe stopped".into()))).collect()
        });
        for g in got { out.extend(g?); }
    }
    Ok(out)
}

/// The router's maker, when its own certificate or page says so.
pub fn maker(gateway: &str) -> String {
    let t = run("curl", &["-skv", "-m", "4", "-o", "/dev/null", "--stderr", "-", &format!("https://{gateway}/")], 6).unwrap_or_default().to_lowercase()
        + &run("curl", &["-sL", "-m", "4", "--max-filesize", "200000", &format!("http://{gateway}/")], 6).unwrap_or_default().to_lowercase();
    maker_in(&t).to_string()
}

pub fn maker_in(t: &str) -> &'static str {
    [("tplink", "TP-Link"), ("tp-link", "TP-Link"), ("ubiquiti", "UniFi"), ("unifi", "UniFi"), ("netgear", "Netgear"), ("asus", "ASUS"), ("eero", "eero"), ("mikrotik", "MikroTik"),
     ("routeros", "MikroTik"), ("fritz!box", "FRITZ!Box"), ("linksys", "Linksys"), ("d-link", "D-Link"), ("opnsense", "OPNsense"), ("pfsense", "pfSense"), ("openwrt", "OpenWrt"),
     ("meraki", "Cisco Meraki"), ("verizon", "Verizon"), ("xfinity", "Xfinity")].iter().find(|(k, _)| t.contains(k)).map(|x| x.1).unwrap_or("")
}

/// Inside a container the neighbours are other containers, which may be other people's.
pub fn in_container() -> bool {
    ["/.dockerenv", "/run/.containerenv"].iter().any(|p| std::path::Path::new(p).exists())
}
