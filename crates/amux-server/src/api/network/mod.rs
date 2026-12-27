//! The Networking and Security tabs: one set of facts about this machine's network, seen two ways.
//! Design and what is still missing: docs/design/network-security.md.
//!
//! - `GET /api/network?since_h=24`: the network, its devices, health over time, what changed, and
//!   each source with whether it was read.
//! - `GET /api/network/traffic?since_h=24`: bytes by program and by the worker it ran for.
//! - `POST /api/network/check {kind: slow|reach|scan, target}`: a fixed set of checks, never a command.
//! - `GET /api/network/checks/{id}`: one result, so a worker can be pointed at it.
//! - `PATCH /api/network/devices/{id} {name, trust}`: the owner says what a device is.
//! - `GET /api/security`: findings, open services, known flaws and who can reach this machine.
//! - `PATCH /api/network/findings/{id} {status, note, worker}`: a worker adds what it learned; only
//!   the owner closes one.
//!
//! No model runs here (Vision A24). Investigating is a worker's job, and explaining a term is Lookup's.

mod check;
mod rules;
mod sense;
mod store;
mod vulns;

use super::land_approvals::{owner_only, worker_origin};
use super::{attribution, AppState};
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use store::Db;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/network", get(overview))
        .route("/api/network/traffic", get(traffic))
        .route("/api/network/check", post(check_now))
        .route("/api/network/checks/{id}", get(check_read))
        .route("/api/network/devices/{id}", patch(device_edit))
        .route("/api/network/findings/{id}", patch(finding_edit))
        .route("/api/security", get(security))
}

fn db() -> &'static Db {
    static D: OnceLock<Db> = OnceLock::new();
    D.get_or_init(|| Db::new(&crate::config::amux_home()))
}

fn now_s() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The address outside this network that latency is measured to.
fn outside() -> String {
    crate::environment::process("AMUX_NETWORK_PING_TARGET").map(|s| s.trim().to_string()).filter(|s| s.parse::<std::net::IpAddr>().is_ok()).unwrap_or_else(|| "1.1.1.1".into())
}

fn device_id(net: &str, mac: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("d_{}", hex::encode(&Sha256::digest(format!("{net}|{mac}"))[..8]))
}

// ── The minute tick ─────────────────────────────────────────────────────────

pub fn spawn() -> crate::runtime_jobs::PeriodicTask {
    crate::runtime_jobs::spawn_periodic(crate::runtime_jobs::registry::ids::NETWORK_SENSE, 60, || async {
        match tokio::task::spawn_blocking(|| tick(db())).await {
            Ok(Ok(())) => super::live::touch("network"),
            Ok(Err(e)) => tracing::warn!(error = %e, verdict = "network_sense_failed", measured = false, n_considered = 0, "a look at the network was not saved"),
            Err(e) => tracing::warn!(error = %e, verdict = "network_sense_stopped", measured = false, n_considered = 0, "a look at the network stopped early"),
        }
    })
}

/// Counters from the last look. Losing them costs one minute of rates.
#[derive(Default)]
struct Last {
    n: u64,
    at: Option<Instant>,
    iface: Option<(String, u64, u64)>,
    programs: HashMap<u32, (u64, u64)>,
}

fn last() -> &'static Mutex<Last> {
    static L: OnceLock<Mutex<Last>> = OnceLock::new();
    L.get_or_init(Mutex::default)
}

fn tick(db: &Db) -> rusqlite::Result<()> {
    let mut l = last().lock().unwrap_or_else(|e| e.into_inner());
    // Slower questions every tenth look, and never while the machine is overloaded.
    let deep = l.n % 10 == 0 && (l.n == 0 || crate::runtime_jobs::host_guard::critical_now().is_none());
    l.n += 1;
    let now = now_s();
    let mut sources: Vec<(&str, Result<usize, String>)> = Vec::new();

    let route = if sense::MAC { sense::run("route", &["-n", "get", "default"], 5) } else { sense::run("ip", &["route", "show", "default"], 5) }
        .and_then(|t| sense::parse_route(&t).ok_or_else(|| "This machine has no route to the internet.".to_string()));
    let (gateway, iface) = route.clone().unwrap_or_default();
    let boxed = sense::in_container();
    let mine = if sense::MAC { sense::run("ipconfig", &["getifaddr", iface.as_str()], 5) } else { sense::run("hostname", &["-I"], 5) };
    let mine = mine.ok().and_then(|t| t.split_whitespace().next().map(str::to_string)).unwrap_or_default();

    let found = if boxed {
        Err("amux runs in a container here, so the machines beside it are not looked at.".to_string())
    } else if route.is_err() {
        Err("No network is connected.".to_string())
    } else {
        if sense::MAC { sense::run("arp", &["-an"], 8) } else { sense::run("ip", &["neigh"], 5) }.map(|t| sense::parse_neighbours(&t, &iface))
    };
    sources.push(("devices", found.as_ref().map(Vec::len).map_err(Clone::clone)));

    let (gw, out, name) = std::thread::scope(|s| {
        let g = s.spawn(|| if gateway.is_empty() { Err("no router was found".to_string()) } else { sense::ping(&gateway, 4) });
        let o = s.spawn(|| sense::ping(&outside(), 4));
        let d = s.spawn(|| sense::dns("example.com"));
        let lost = || "the check stopped".to_string();
        (g.join().unwrap_or(Err(lost())), o.join().unwrap_or(Err(lost())), d.join().unwrap_or(Err(lost())))
    });
    sources.push(("latency", out.as_ref().map(|_| 1).map_err(Clone::clone)));
    sources.push(("dns", name.as_ref().map(|_| 1).map_err(Clone::clone)));

    let counters = if sense::MAC { sense::run("netstat", &["-ibn"], 8) } else { std::fs::read_to_string("/proc/net/dev").map_err(|e| e.to_string()) }
        .and_then(|t| sense::parse_counters(&t, &iface).ok_or_else(|| "The connection's counters were not found.".to_string()));
    let secs = l.at.map(|t| t.elapsed().as_secs_f64()).filter(|s| *s > 1.0);
    let rates = counters.as_ref().ok().and_then(|(r, t)| {
        let (_, r0, t0) = l.iface.as_ref().filter(|x| x.0 == iface)?;
        // A counter that went back was reset. That minute has no rate.
        Some((r.checked_sub(*r0)? as f64 / secs?, t.checked_sub(*t0)? as f64 / secs?))
    });
    sources.push(("throughput", counters.as_ref().map(|_| 1).map_err(Clone::clone)));
    l.iface = counters.as_ref().ok().map(|c| (iface.clone(), c.0, c.1));

    let owners = crate::runtime_jobs::worker_resources::process_owners();
    let per = if sense::MAC { sense::run("nettop", &["-P", "-L", "1", "-x", "-texternal", "-J", "bytes_in,bytes_out"], 10).map(|t| sense::parse_nettop(&t)) } else { Err("Traffic by program is measured on a Mac only so far.".to_string()) }
        .and_then(|p| if p.is_empty() { Err("nettop listed no programs.".to_string()) } else { Ok(p) });
    sources.push(("programs", match (&per, &owners) { (Ok(_), None) => Err("The list of programs could not be read.".into()), (Ok(p), _) => Ok(p.len()), (Err(e), _) => Err(e.clone()) }));
    let mut talk: HashMap<(String, String), (u64, u64)> = HashMap::new();
    if let (Ok(p), Some(o)) = (&per, &owners) {
        for (pid, rx, tx) in sense::moved(&l.programs, p) {
            let who = o.get(&pid).cloned().unwrap_or_else(|| ("A program that has ended".into(), String::new()));
            let t = talk.entry((sense::clean(&who.0), who.1)).or_default();
            *t = (t.0 + rx, t.1 + tx);
        }
        l.programs.clone_from(p);
    }
    l.at = Some(Instant::now());
    let mut talk: Vec<_> = talk.into_iter().collect();
    talk.sort_by_key(|t| std::cmp::Reverse(t.1 .0 + t.1 .1));
    talk.truncate(25);

    // What each device says of itself: every new one now, everyone on a deep look.
    let net = found.as_ref().ok().and_then(|f| f.iter().find(|x| x.0 == gateway)).map(|x| format!("n_{}", x.1.replace(':', ""))).unwrap_or_default();
    let known: HashSet<String> = db.read()?.prepare("SELECT mac FROM devices WHERE net=?1")?.query_map([&net], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let first_look = !net.is_empty() && known.is_empty();
    let asked: HashMap<String, (String, Vec<String>)> = if net.is_empty() { HashMap::new() } else {
        let list: Vec<&(String, String)> = found.iter().flatten().filter(|x| deep || !known.contains(&x.1)).take(64).collect();
        let mut got = HashMap::new();
        for group in list.chunks(8) {
            std::thread::scope(|s| {
                let hs: Vec<_> = group.iter().map(|x| s.spawn(move || (x.1.clone(), sense::bonjour(&x.0)))).collect();
                got.extend(hs.into_iter().filter_map(|h| h.join().ok()));
            });
        }
        got
    };

    let listening = if deep { owners.as_ref().map(sense::listeners).unwrap_or_else(|| Err("The list of programs could not be read.".into())).map(Some) } else { Ok(None) };
    let firewall = if !deep { None } else if !sense::MAC { Some(Err("The firewall is read on a Mac only so far.".to_string())) } else {
        Some(sense::run("/usr/libexec/ApplicationFirewall/socketfilterfw", &["--getglobalstate"], 8).and_then(|t| if t.contains("State = 0") { Ok(false) } else if t.contains("State =") { Ok(true) } else { Err("The firewall did not say.".into()) }))
    };
    let router = (deep && !boxed && !gateway.is_empty()).then(|| sense::open_ports(&gateway, &[22, 23, 80, 443]).map(|p| (p, sense::maker(&gateway))));
    let tailnet = deep.then(tailnet);
    let flaws = deep.then(|| vulns::read(&crate::config::amux_home(), now));
    if deep {
        sources.push(("services", listening.as_ref().map(|v| v.as_ref().map_or(0, Vec::len)).map_err(Clone::clone)));
        if let Some(f) = &firewall { sources.push(("firewall", f.as_ref().map(|_| 1).map_err(Clone::clone))); }
        if let Some(r) = &router { sources.push(("router", r.as_ref().map(|p| p.0.len()).map_err(Clone::clone))); }
        if let Some(t) = &tailnet { sources.push(("tailnet", t.as_ref().map(Vec::len).map_err(Clone::clone))); }
        if let Some(v) = &flaws { sources.push(("vulnerabilities", v.as_ref().map(|v| v["total"].as_u64().unwrap_or(0) as usize).map_err(Clone::clone))); }
    }
    drop(l);

    let fresh = db.write(|c| {
        for (n, got) in &sources { store::source(c, now, n, got)?; }
        store::set_kv(c, "here", &json!({"net": net, "gateway": gateway, "iface": iface, "ip": mine, "container": boxed}))?;
        if gw.is_ok() || out.is_ok() || rates.is_some() {
            c.execute("INSERT OR REPLACE INTO samples(ts,gw_ms,gw_loss,net_ms,net_loss,dns_ms,rx,tx) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                params![now, gw.as_ref().ok().and_then(|x| x.1), gw.as_ref().ok().map(|x| x.0), out.as_ref().ok().and_then(|x| x.1), out.as_ref().ok().map(|x| x.0), name.as_ref().ok().map(|x| x.0), rates.map(|r| r.0), rates.map(|r| r.1)])?;
        }
        for ((p, w), (rx, tx)) in &talk {
            c.execute("INSERT INTO talkers(ts,process,worker,rx,tx) VALUES(?1,?2,?3,?4,?5)", params![now, p, w, *rx as i64, *tx as i64])?;
        }
        if let Ok(Some(v)) = &listening { store::set_kv(c, "listeners", &json!(v))?; }
        if let Some(Ok(v)) = &firewall { store::set_kv(c, "firewall", &json!(v))?; }
        if let Some(Ok((p, m))) = &router { store::set_kv(c, "router", &json!({"ports": p, "maker": m}))?; }
        if let Some(Ok(v)) = &tailnet { store::set_kv(c, "tailnet", &json!(v))?; }
        if let Some(Ok(v)) = &flaws { store::set_kv(c, "vulns", v)?; }
        let new_devices = if net.is_empty() { Vec::new() } else { meet(c, now, &net, &gateway, &mine, found.as_deref().unwrap_or_default(), &asked, first_look)? };

        let good: HashSet<&str> = sources.iter().filter(|s| s.1.is_ok()).map(|s| s.0).collect();
        let loss = c.prepare("SELECT gw_loss,net_loss,dns_ms IS NOT NULL FROM samples WHERE ts > ?1 ORDER BY ts DESC LIMIT 3")?.query_map([now - 600], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
        let seen = rules::Seen {
            new_devices,
            unreviewed: c.query_row("SELECT COUNT(*) FROM devices WHERE net=?1 AND trust='new' AND kind NOT IN ('router','this') AND online=1", [&net], |r| r.get::<_, i64>(0))? as usize,
            firewall_on: store::kv(c, "firewall")?.and_then(|v| v.as_bool()),
            listeners: store::kv(c, "listeners")?.and_then(|v| serde_json::from_value(v).ok()),
            gateway: gateway.clone(),
            gateway_ports: store::kv(c, "router")?.and_then(|v| serde_json::from_value(v["ports"].clone()).ok()),
            exploited: store::kv(c, "vulns")?.and_then(|v| serde_json::from_value(v["exploited"].clone()).ok()),
            loss: loss.into_iter().map(|(g, n, named)| real_loss(g, n, named)).collect(),
        };
        let fresh = rules::record(c, now, &rules::judge(&seen), &good)?;
        store::prune(c, now)?;
        Ok(fresh)
    })?;
    if fresh > 0 {
        tracing::info!(verdict = "network_findings_new", measured = true, n_considered = fresh, "the network rules found something new");
    }
    Ok(())
}

/// What a sample says about loss, to the router and beyond it. Many routers never answer a ping: all lost there while the
/// internet answers is not loss. A cloud network drops every ping, so all lost in both places while a name was looked up in
/// the same check is a network without pings, and every AWS server said "Packets are being lost" (2026-12-27).
fn real_loss(router: Option<f64>, internet: Option<f64>, named: bool) -> (Option<f64>, Option<f64>) {
    let all = |x: Option<f64>| x.is_some_and(|x| x >= 100.0);
    match (all(router), all(internet)) {
        (true, true) if named => (None, None),
        (true, false) if internet.is_some() => (None, internet),
        _ => (router, internet),
    }
}

/// Update the devices of this network and say who is new. The first look at a network meets
/// everyone at once, so it calls nobody new.
#[allow(clippy::too_many_arguments)]
fn meet(c: &rusqlite::Connection, now: i64, net: &str, gateway: &str, mine: &str, found: &[(String, String)], asked: &HashMap<String, (String, Vec<String>)>, first_look: bool) -> rusqlite::Result<Vec<(String, String, bool)>> {
    let mut fresh = Vec::new();
    c.execute("INSERT INTO nets(id,gateway,first,last) VALUES(?1,?2,?3,?3) ON CONFLICT(id) DO UPDATE SET gateway=excluded.gateway,last=excluded.last", params![net, gateway, now])?;
    for (ip, mac) in found {
        let private = sense::is_private_mac(mac);
        let (host, services) = asked.get(mac).cloned().unwrap_or_default();
        let kind = if ip == gateway { "router" } else if ip == mine { "this" } else { sense::kind(&host, &services) };
        let old: Option<(String, i64)> = c.query_row("SELECT id,online FROM devices WHERE net=?1 AND mac=?2", params![net, mac], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        // A phone that changed its private address and kept its name is the same phone, once the old address is gone.
        let old = match old {
            None if private && !host.is_empty() => c.query_row("SELECT id,online FROM devices WHERE net=?1 AND host=?2 AND private=1 AND online=0 ORDER BY last DESC LIMIT 1", params![net, host], |r| Ok((r.get(0)?, r.get(1)?))).optional()?,
            x => x,
        };
        match old {
            Some((id, online)) => {
                c.execute("UPDATE devices SET mac=?2,ip=?3,last=?4,online=1,host=CASE WHEN ?5='' THEN host ELSE ?5 END,kind=CASE WHEN ?6='' THEN kind ELSE ?6 END,services=CASE WHEN ?7='[]' THEN services ELSE ?7 END WHERE id=?1",
                    params![id, mac, ip, now, host, kind, json!(services).to_string()])?;
                if online == 0 { store::event(c, now, "back", &id, &format!("{} came back", if host.is_empty() { ip } else { &host }))?; }
            }
            None => {
                let id = device_id(net, mac);
                c.execute("INSERT INTO devices(id,net,mac,ip,private,host,kind,services,trust,first,last) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10)",
                    params![id, net, mac, ip, private, host, kind, json!(services).to_string(), if matches!(kind, "router" | "this") { "mine" } else { "new" }, now])?;
                if !first_look {
                    let name = if host.is_empty() { ip.clone() } else { host.clone() };
                    store::event(c, now, "joined", &id, &format!("{name} joined for the first time"))?;
                    fresh.push((id, name, private));
                }
            }
        }
    }
    if first_look {
        store::event(c, now, "network", net, &format!("amux started watching this network and met {} devices", found.len()))?;
    }
    // The system forgets a silent neighbour after about 20 minutes, so gone means gone from that list.
    if !found.is_empty() {
        for d in store::rows(c, "SELECT id,ip,host,name FROM devices WHERE online=1 AND (net<>?1 OR last<?2)", &[&net, &now], &[])? {
            let s = |k: &str| d[k].as_str().unwrap_or("").to_string();
            c.execute("UPDATE devices SET online=0 WHERE id=?1", [s("id")])?;
            let name = [s("name"), s("host"), s("ip")].into_iter().find(|x| !x.is_empty()).unwrap_or_default();
            store::event(c, now, "left", &s("id"), &format!("{name} left"))?;
        }
    }
    Ok(fresh)
}

/// Machines that reach this one over Tailscale.
fn tailnet() -> Result<Vec<Value>, String> {
    let t = sense::run("tailscale", &["status", "--json"], 8).or_else(|_| sense::run("/Applications/Tailscale.app/Contents/MacOS/Tailscale", &["status", "--json"], 8)).map_err(|_| "Tailscale is not installed or did not answer.".to_string())?;
    let v: Value = serde_json::from_str(&t).map_err(|_| "Tailscale is not signed in.".to_string())?;
    Ok(peers(&v))
}

/// The machines in `tailscale status --json`. Tailscale's own relays for shared links are among
/// them: they are marked and still counted, so nothing can hide by wearing their tag.
fn peers(v: &Value) -> Vec<Value> {
    let me = &v["Self"]["UserID"];
    let name = |p: &Value| {
        let host = p["HostName"].as_str().unwrap_or("");
        // Phones call themselves localhost. The name Tailscale gave them says more.
        sense::clean(if host == "localhost" { p["DNSName"].as_str().and_then(|d| d.split('.').next()).filter(|d| !d.is_empty()).unwrap_or(host) } else { host })
    };
    v["Peer"].as_object().into_iter().flatten().map(|(_, p)| json!({
        "relay": p["ShareeNode"] == true && p["Tags"].as_array().is_some_and(|t| t.iter().any(|x| x == "tag:ingress")),
        "name": name(p), "os": sense::clean(p["OS"].as_str().unwrap_or("")), "online": p["Online"] == true,
        "ip": p["TailscaleIPs"][0], "yours": &p["UserID"] == me, "shared": p["ShareeNode"] == true,
    })).collect()
}

// ── Reading ─────────────────────────────────────────────────────────────────

fn no(code: StatusCode, error: &str) -> Response {
    (code, Json(json!({"ok": false, "error": error}))).into_response()
}

async fn answer(f: impl FnOnce(&Db) -> rusqlite::Result<Value> + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(move || f(db())).await {
        Ok(Ok(v)) => Json(v).into_response(),
        e => {
            let error = e.map(|r| r.err());
            tracing::warn!(?error, verdict = "network_read_failed", measured = false, n_considered = 0, "the network's records could not be read");
            no(StatusCode::INTERNAL_SERVER_ERROR, "The network's records could not be read. Try again.")
        }
    }
}

fn since_h(q: &HashMap<String, String>) -> i64 {
    q.get("since_h").and_then(|v| v.parse::<i64>().ok()).unwrap_or(24).clamp(1, 168)
}

const DEVICE: &str = "SELECT id,mac,ip,private,host,kind,services,ports,name,trust,first,last,online FROM devices";

fn sources(c: &rusqlite::Connection, now: i64) -> rusqlite::Result<Vec<Value>> {
    let mut list = store::rows(c, "SELECT name,measured,n,said,tried,ok FROM sources ORDER BY name", &[], &[])?;
    for s in &mut list {
        // The slow ones are read every ten minutes, or later on a busy machine.
        s["stale"] = json!(s["ok"].as_i64().is_none_or(|t| now - t > 1800));
    }
    Ok(list)
}

async fn overview(Query(q): Query<HashMap<String, String>>) -> Response {
    let h = since_h(&q);
    answer(move |db| {
        let (c, now) = (db.read()?, now_s());
        let here = store::kv(&c, "here")?.unwrap_or(Value::Null);
        let net = here["net"].as_str().unwrap_or("").to_string();
        let (from, step) = (now - h * 3600, (h * 3600 / 120).max(60));
        let samples = store::rows(&c, "SELECT (ts/?2)*?2 AS t, AVG(gw_ms) AS gw_ms, AVG(net_ms) AS net_ms, MAX(net_loss) AS net_loss, AVG(dns_ms) AS dns_ms, AVG(rx)*8/1e6 AS down, AVG(tx)*8/1e6 AS up FROM samples WHERE ts>?1 GROUP BY 1 ORDER BY 1", &[&from, &step], &[])?;
        let mut ms: Vec<f64> = c.prepare("SELECT net_ms FROM samples WHERE ts>?1 AND net_ms IS NOT NULL")?.query_map([from], |r| r.get(0))?.collect::<Result<_, _>>()?;
        ms.sort_by(f64::total_cmp);
        let at = |p: f64| ms.get(((ms.len() as f64 - 1.0).max(0.0) * p).round() as usize);
        let latest = store::rows(&c, "SELECT ts, gw_ms, gw_loss, net_ms, net_loss, dns_ms, rx*8/1e6 AS down, tx*8/1e6 AS up FROM samples ORDER BY ts DESC LIMIT 1", &[], &[])?.pop();
        let devices = store::rows(&c, &format!("{DEVICE} WHERE net=?1 ORDER BY online DESC, last DESC LIMIT 500"), &[&net], &["services", "ports"])?;
        let src = sources(&c, now)?;
        Ok(json!({
            "measured": latest.as_ref().is_some_and(|l| now - l["ts"].as_i64().unwrap_or(0) < 300), "n_considered": devices.len(),
            "here": here, "router": store::kv(&c, "router")?, "firewall": store::kv(&c, "firewall")?, "now": latest, "samples": samples, "typical": {"p50": at(0.5), "p95": at(0.95)}, "devices": devices, "sources": src, "since_h": h,
            "tailnet": store::kv(&c, "tailnet")?, "gaps": gaps(),
            "events": store::rows(&c, "SELECT id,ts,kind,entity,said FROM events WHERE ts>?1 ORDER BY id DESC LIMIT 300", &[&from], &[])?,
            "checks": store::rows(&c, "SELECT id,ts,kind,target,by,json_extract(result,'$.title') AS title FROM checks ORDER BY ts DESC LIMIT 12", &[], &[])?,
            "findings": findings(&c, Some("network"))?,
        }))
    }).await
}

/// What this sensor cannot see, and what would show it. Said on the screen, so nobody takes silence for safety.
fn gaps() -> Value {
    json!([
        {"what": "What other devices send and receive", "why": "A computer sees its own traffic. The rest passes through the router without coming near it.", "unlock": "Traffic data from the router or a mirrored switch port."},
        {"what": "The contents of packets", "why": "Capturing needs administrator rights, and most traffic is encrypted.", "unlock": "A capture helper you install and switch on. It is not built yet."},
        {"what": "Wi-Fi signal and channels", "why": "macOS gives them only to an app allowed to use your location.", "unlock": "A connection to the Wi-Fi controller. It is not built yet."},
        {"what": "Other sites and cloud accounts", "why": "Only the machine amux runs on is a sensor today.", "unlock": "A sensor for each place, and a read-only cloud connection. Both come next."},
    ])
}

async fn traffic(Query(q): Query<HashMap<String, String>>) -> Response {
    let h = since_h(&q).min(72);
    answer(move |db| {
        let (c, now) = (db.read()?, now_s());
        let (from, step) = (now - h * 3600, (h * 3600 / 48).max(60));
        let rows = store::rows(&c, "SELECT process,worker,SUM(rx) AS rx,SUM(tx) AS tx,MAX(ts) AS last FROM talkers WHERE ts>?1 GROUP BY 1,2 ORDER BY SUM(rx)+SUM(tx) DESC LIMIT 100", &[&from], &[])?;
        let series = store::rows(&c, "SELECT (ts/?2)*?2 AS t, process, worker, SUM(rx)+SUM(tx) AS bytes FROM talkers WHERE ts>?1 GROUP BY 1,2,3 ORDER BY 1", &[&from, &step], &[])?;
        let src = sources(&c, now)?.into_iter().find(|s| s["name"] == "programs");
        Ok(json!({"measured": src.as_ref().is_some_and(|s| s["measured"] == 1), "n_considered": rows.len(), "why_unmeasured": src.as_ref().map(|s| s["said"].clone()), "since_h": h, "step": step, "rows": rows, "series": series}))
    }).await
}

fn findings(c: &rusqlite::Connection, area: Option<&str>) -> rusqlite::Result<Vec<Value>> {
    let mut out = store::rows(c, "SELECT id,area,source,body,status,worker,first,last FROM findings WHERE (?1 IS NULL OR area=?1) AND (status IN ('new','investigating') OR last > strftime('%s','now')-30*86400) ORDER BY json_extract(body,'$.severity') DESC, first DESC LIMIT 300", &[&area], &["body"])?;
    for f in &mut out {
        let id = f["id"].as_str().unwrap_or("").to_string();
        f["notes"] = json!(store::rows(c, "SELECT ts,by,status,note FROM notes WHERE finding=?1 ORDER BY id DESC LIMIT 20", &[&id], &[])?);
        if let Some(Value::Object(b)) = f.as_object_mut().and_then(|o| o.remove("body")) {
            for (k, v) in b { f[k] = v; }
        }
    }
    Ok(out)
}

async fn security() -> Response {
    answer(|db| {
        let (c, now) = (db.read()?, now_s());
        let src = sources(&c, now)?;
        let all = findings(&c, None)?;
        let listeners: Vec<Value> = store::kv(&c, "listeners")?.and_then(|v| v.as_array().cloned()).unwrap_or_default().into_iter().map(|mut l| {
            if let Some((what, sev)) = l["port"].as_u64().and_then(|p| rules::risky(p as u16)) { l["what"] = json!(what); l["severity"] = json!(sev); }
            l
        }).collect();
        Ok(json!({
            "measured": src.iter().any(|s| s["measured"] == 1), "n_considered": src.len(), "findings": all, "services": listeners, "firewall": store::kv(&c, "firewall")?,
            "vulns": store::kv(&c, "vulns")?, "tailnet": store::kv(&c, "tailnet")?, "sources": src, "gaps": gaps(), "here": store::kv(&c, "here")?,
            "devices": store::rows(&c, &format!("{DEVICE} WHERE net=(SELECT json_extract(v,'$.net') FROM kv WHERE k='here') AND ports IS NOT NULL AND ports<>'[]'"), &[], &["services", "ports"])?,
        }))
    }).await
}

// ── Asking and changing ─────────────────────────────────────────────────────

/// Who asks: the owner, or a worker acting for them. Members are refused at the door (api/org.rs).
fn asker(headers: &HeaderMap) -> String {
    worker_origin(headers).map(|w| format!("worker:{w}")).unwrap_or_else(|| attribution::decider(headers))
}

async fn check_now(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Json(b): Json<Value>) -> Response {
    static ONE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let (kind, typed) = (b["kind"].as_str().unwrap_or("").to_string(), b["target"].as_str().unwrap_or("").trim().to_string());
    let target = match kind.as_str() {
        "slow" => None,
        "reach" => match check::target(&typed) { Ok(t) => Some(t), Err(e) => return no(StatusCode::UNPROCESSABLE_ENTITY, &e) },
        "scan" => {
            // It knocks on every device, so it is a person's decision.
            if let Err(r) = owner_only(&state, &headers, &uri, "network_scan_refused", "scan the network") { return *r; }
            None
        }
        _ => return no(StatusCode::UNPROCESSABLE_ENTITY, "Pick a check: slow, reach or scan."),
    };
    let Ok(_turn) = ONE.try_acquire() else { return no(StatusCode::TOO_MANY_REQUESTS, "Two checks are already running. Try again in a few seconds.") };
    let by = asker(&headers);
    answer(move |db| {
        let here = store::kv(&db.read()?, "here")?.unwrap_or(Value::Null);
        let mut r = match (kind.as_str(), target) {
            ("reach", Some(t)) => check::run_reach(t),
            ("scan", _) => scan(db, &here)?,
            _ => {
                let top = store::rows(&db.read()?, "SELECT process,worker,(rx+tx)*8/60/1e6 AS mbps FROM talkers WHERE ts=(SELECT MAX(ts) FROM talkers) AND ts>strftime('%s','now')-180 ORDER BY rx+tx DESC LIMIT 1", &[], &[])?.pop();
                let top = top.map(|t| { let w = t["worker"].as_str().unwrap_or(""); (format!("{}{}", t["process"].as_str().unwrap_or(""), if w.is_empty() { String::new() } else { format!(" (worker {w})") }), t["mbps"].as_f64().unwrap_or(0.0)) });
                check::run_slow(here["gateway"].as_str().filter(|g| !g.is_empty()).map(str::to_string), top)
            }
        };
        let (id, now) = (format!("c_{}", super::bookings::new_id(16)), now_s());
        r["id"] = json!(id);
        r["kind"] = json!(kind);
        r["target"] = json!(typed);
        r["ts"] = json!(now);
        db.write(|c| {
            c.execute("INSERT INTO checks(id,ts,kind,target,by,result) VALUES(?1,?2,?3,?4,?5,?6)", params![id, now, kind, typed, by, r.to_string()])?;
            store::event(c, now, "check", &id, r["title"].as_str().unwrap_or(""))
        })?;
        Ok(r)
    }).await
}

fn scan(db: &Db, here: &Value) -> rusqlite::Result<Value> {
    if here["container"] == true {
        return Ok(json!({"title": "This network was not scanned", "next": "amux runs in a container here, and the machines beside it may belong to someone else.", "steps": [], "measured": false, "n_considered": 0}));
    }
    let ports: Vec<u16> = rules::RISKY.iter().map(|r| r.0).chain([80, 443, 8080]).collect();
    let list = store::rows(&db.read()?, "SELECT id,ip,host,name FROM devices WHERE net=?1 AND online=1 AND kind<>'this' LIMIT 64", &[&here["net"].as_str().unwrap_or("")], &[])?;
    let (mut steps, mut failed) = (Vec::new(), String::new());
    let ports = ports.as_slice();
    for group in list.chunks(4) {
        let got: Vec<(&Value, Result<Vec<u16>, String>)> = std::thread::scope(|s| {
            let hs: Vec<_> = group.iter().map(|d| (d, s.spawn(move || sense::open_ports(d["ip"].as_str().unwrap_or(""), ports)))).collect();
            hs.into_iter().map(|(d, h)| (d, h.join().unwrap_or(Err("the scan stopped".into())))).collect()
        });
        for (d, r) in got {
            let name = ["name", "host", "ip"].iter().find_map(|k| d[*k].as_str().filter(|x| !x.is_empty())).unwrap_or("");
            match r {
                Err(e) => failed = e,
                Ok(p) => {
                    db.write(|c| c.execute("UPDATE devices SET ports=?2 WHERE id=?1", params![d["id"].as_str(), json!(p).to_string()]))?;
                    let said: Vec<String> = p.iter().map(|p| rules::risky(*p).map_or(format!("web page on {p}"), |r| format!("{} on {p}", r.0))).collect();
                    let worst = p.iter().filter_map(|p| rules::risky(*p)).map(|r| r.1).max().unwrap_or(0);
                    steps.push(json!({"label": name, "state": if worst >= 3 { "warn" } else { "ok" }, "said": if said.is_empty() { "Nothing open among the services checked.".to_string() } else { format!("Open: {}.", said.join(", ")) }}));
                }
            }
        }
    }
    let open = steps.iter().filter(|s| s["state"] == "warn").count();
    let title = if steps.is_empty() { if failed.is_empty() { "No other devices are online".to_string() } else { format!("The scan could not run: {failed}") } }
        else if open > 0 { format!("{open} of {} devices offer something worth a look", steps.len()) } else { format!("Nothing worrying on {} devices", steps.len()) };
    Ok(json!({"title": title, "next": if open > 0 { "Check that each of these is meant to be on." } else { "" }, "measured": !steps.is_empty(), "n_considered": steps.len(), "steps": steps}))
}

async fn check_read(AxPath(id): AxPath<String>) -> Response {
    match tokio::task::spawn_blocking(move || db().read().and_then(|c| c.query_row("SELECT result FROM checks WHERE id=?1", [id], |r| r.get::<_, String>(0)).optional())).await {
        Ok(Ok(Some(s))) => Json(serde_json::from_str::<Value>(&s).unwrap_or(Value::Null)).into_response(),
        Ok(Ok(None)) => no(StatusCode::NOT_FOUND, "That check is not here. Results are kept 30 days."),
        _ => no(StatusCode::INTERNAL_SERVER_ERROR, "The result could not be read. Try again."),
    }
}

async fn device_edit(State(state): State<AppState>, headers: HeaderMap, uri: Uri, AxPath(id): AxPath<String>, Json(b): Json<Value>) -> Response {
    if let Err(r) = owner_only(&state, &headers, &uri, "network_device_refused", "say what a device is") { return *r; }
    let name = b["name"].as_str().map(sense::clean);
    let trust = b["trust"].as_str().map(str::to_string);
    if trust.as_deref().is_some_and(|t| !matches!(t, "mine" | "guest" | "new")) {
        return no(StatusCode::UNPROCESSABLE_ENTITY, "A device is mine, guest or new.");
    }
    let (by, key, did) = (asker(&headers), format!("device:{id}"), id.clone());
    let step = trust.clone().unwrap_or_else(|| "renamed".into());
    let r = tokio::task::spawn_blocking(move || db().write(|c| {
        let n = c.execute("UPDATE devices SET name=COALESCE(?2,name),trust=COALESCE(?3,trust) WHERE id=?1", params![did, name, trust])?;
        if n > 0 && trust.as_deref().is_some_and(|t| t != "new") {
            // Saying whose it is answers the question the finding asked.
            c.execute("INSERT INTO notes(finding,ts,by,status,note) SELECT id,?2,?3,'resolved',?4 FROM findings WHERE key=?1 AND status IN ('new','investigating')", params![key, now_s(), by, if trust.as_deref() == Some("guest") { "A guest's device." } else { "Yours." }])?;
            c.execute("UPDATE findings SET status='resolved' WHERE key=?1", [&key])?;
        }
        Ok(n)
    })).await;
    finish(&state, &headers, "network_device", &id, &step, None, r, "That device is not here.").await
}

async fn finding_edit(State(state): State<AppState>, headers: HeaderMap, uri: Uri, AxPath(id): AxPath<String>, Json(b): Json<Value>) -> Response {
    let text = |k: &str| b[k].as_str().map(str::trim).filter(|s| !s.is_empty()).map(|s| s.chars().take(4000).collect::<String>());
    let (status, note, worker) = (text("status"), text("note"), text("worker"));
    if status.as_deref().is_some_and(|s| !matches!(s, "new" | "investigating" | "dismissed" | "resolved")) {
        return no(StatusCode::UNPROCESSABLE_ENTITY, "A finding is new, investigating, dismissed or resolved.");
    }
    if status.is_none() && note.is_none() {
        return no(StatusCode::UNPROCESSABLE_ENTITY, "Send a status or a note.");
    }
    if status.as_deref() == Some("dismissed") && note.is_none() {
        return no(StatusCode::UNPROCESSABLE_ENTITY, "Say why, so the next person knows.");
    }
    // A worker reports what it found. Closing a finding, or handing it to somebody, is the owner's.
    let adds_only = matches!(status.as_deref(), None | Some("investigating")) && worker.is_none();
    if !(adds_only && worker_origin(&headers).is_some()) {
        if let Err(r) = owner_only(&state, &headers, &uri, "network_finding_refused", "close or assign a finding") { return *r; }
    }
    let (by, fid, step, said) = (asker(&headers), id.clone(), status.clone().unwrap_or_else(|| "note".into()), note.clone());
    let r = tokio::task::spawn_blocking(move || db().write(|c| {
        let now = now_s();
        // A worker cannot reopen what the owner closed.
        let n = c.execute("UPDATE findings SET status=COALESCE(?2,status),worker=COALESCE(?3,worker) WHERE id=?1 AND (?4=0 OR status IN ('new','investigating'))", params![fid, status, worker, by.starts_with("worker:")])?;
        if n > 0 {
            c.execute("INSERT INTO notes(finding,ts,by,status,note) VALUES(?1,?2,?3,?4,?5)", params![fid, now, by, status.unwrap_or_default(), note.unwrap_or_default()])?;
        }
        Ok(n)
    })).await;
    finish(&state, &headers, "network_finding", &id, &step, said, r, "That finding is not here, or the owner has closed it.").await
}

#[allow(clippy::too_many_arguments)]
async fn finish(state: &AppState, headers: &HeaderMap, kind: &str, id: &str, step: &str, reason: Option<String>, r: Result<rusqlite::Result<usize>, tokio::task::JoinError>, gone: &str) -> Response {
    match r {
        Ok(Ok(0)) => no(StatusCode::NOT_FOUND, gone),
        Ok(Ok(_)) => {
            attribution::note(&state.store, kind, id, step, &asker(headers), reason).await;
            Json(json!({"ok": true, "id": id})).into_response()
        }
        e => {
            let error = e.map(|x| x.err());
            tracing::warn!(?error, kind, verdict = "network_write_failed", measured = true, n_considered = 1, "a change to the network's records was not saved");
            no(StatusCode::INTERNAL_SERVER_ERROR, "That was not saved. Try again.")
        }
    }
}

#[cfg(test)]
mod tests;
