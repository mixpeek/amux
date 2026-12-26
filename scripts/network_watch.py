#!/usr/bin/env python3
"""Network watch: who can reach this amux host, who did, and what it reaches out to.

Runs as a `kind: shell` schedule, so a quiet run costs no model call. Part of
docs/security/RED-TEAM-LOOP.md (see docs/security/NETWORK-WATCH.md for what each
check means and what it cannot see).

Each run takes one snapshot and compares it with a baseline the first run records:
  listeners  TCP sockets listening on a non-loopback address (LAN and tailnet
             can reach them). A new one is an anomaly.
  tailnet    peers, their owner, sharing, and serve/funnel exposure. A new peer,
             a peer owned by another user, a shared-in node, or any serve or
             funnel config is an anomaly.
  requests   the amux request log since the last run (read-only): a client that
             is neither loopback nor a known tailnet peer, and per-client bursts
             of 401/403.
  firewall   the macOS application firewall state. A change is an anomaly.
  egress     processes holding connections to public addresses. A process name
             not seen before is an anomaly. This is a point-in-time sample: it
             misses short-lived connections and sees no DNS. A shell or raw
             socket tool (bash, nc, socat, ...) is never accepted by name: each
             new destination is its own anomaly, since that is what a reverse
             shell looks like. GitHub's range is exempt for them because git's
             helpers hand their socket to the calling shell.

Auto-fix (--fix, which the schedule passes) is limited to one class that is
always wrong on this host and never load-bearing: an ad-hoc static file server
(`python -m http.server` and friends) listening on a non-loopback address. The
owner's rules forbid starting one. It is stopped with SIGTERM and the stop is
reported. Everything else is reported, never changed: blocking an address,
changing the firewall or tailnet ACLs needs root or the owner.

Fail closed. Exit codes:
  0  the checks ran; anything new was delivered
  2  a probe could not run (lsof, tailscale, the request log). Nothing is
     reported as clean and state is not advanced.
  3  something new was found but the message was not delivered. State is not
     advanced, so the next run tries again.
  4  every check ran except the tailnet probe (the tailscale CLI did not
     answer), and anything new was delivered. The schedule logs 4 rather than
     alerting; once the tailnet has gone unmeasured for TAILNET_GAP_ALERT_H
     hours (default 6) the run exits 2 instead, so a long blind spot alerts.

Request-log fields (paths, user agents) are attacker-controlled and this message
lands in an agent's turn, so only addresses, counts, ports and process names are
sent, each cleaned to a short safe charset.

--dry-run prints what it would send and records nothing. --rebaseline accepts the
current snapshot as normal, adding its listeners and egress names to those
already accepted (a backup or kubectl that is not running at that moment stays
accepted). To forget an accepted name, delete baseline.json and rebaseline.
"""

from __future__ import annotations

import ipaddress
import math
import json
import os
import re
import urllib.request
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path

WORKER = os.environ.get("NETWORK_WATCH_WORKER", "amux-security")
STATE = Path(
    os.environ.get(
        "NETWORK_WATCH_STATE", "~/.amux/tmp/amux-security/network-watch"
    )
).expanduser()
DB = Path(os.environ.get("NETWORK_WATCH_DB", "~/.amux/amux.db")).expanduser()
# The request log moved to amux-history.db when the append-only tables were split out
# of the live database on 2026-12-25 (scripts/split-history-db.py; the server ATTACHes it,
# cb9ee1501). Reading only amux.db then failed every run with "no such table". The
# watch reads whichever of the two holds the table, history first, and names it.
HISTORY_DB = Path(
    os.environ.get("NETWORK_WATCH_HISTORY_DB", str(DB.with_name("amux-history.db")))
).expanduser()
TAILSCALE = os.environ.get("NETWORK_WATCH_TAILSCALE", "tailscale")
# Listing every TCP socket walks every process. With ~100 listening processes on this
# host (2026-12-25) one lsof took 18 to 41 s at load 1/core, user time 0.05 s: it waits,
# it does not compute. The 30 s default failed the watch; the time is printed per run.
LSOF_TIMEOUT = int(os.environ.get("NETWORK_WATCH_LSOF_TIMEOUT", "120"))
AMUX = os.environ.get("NETWORK_WATCH_AMUX", "amux")
# Per client per run window. A dashboard with a stale token polls a few 401s an
# hour (measured 2026-11-04: 154 in 7 days from the owner's laptop), a guesser
# makes thousands.
AUTH_FAIL_BURST = int(os.environ.get("NETWORK_WATCH_AUTH_BURST", "60"))
# Listener command names whose ports are chosen at random per run (e2e servers).
# Matched as prefixes: lsof prints the full name here (amux-server,
# ControlCenter) and the old exact match on 9-character names never fired.
DYNAMIC_PORT_COMMANDS = ("amux-serv", "rapportd", "Spotify", "ControlCe", "identitys")
# A cargo test binary (target/<profile>/deps/<crate>-<16 hex>) picks fresh random
# ports on every run, so a port key alerted on every test run (mvs_shard, 2026-11-07
# to 11-09). Its listeners are keyed by binary instead: still reported, once per
# binary per SEEN_TTL, and a test binary on a fixed port is reported the same way.
# A process a test binary starts (the shard tests run target/debug/mvs-shard as a
# child, 2026-11-09) is judged by that parent: a plain target/ binary with no test
# parent may be a dev server and keeps its port key.
# Each rebuild gets a new hash, so the key drops it: one line per test crate per
# SEEN_TTL (three mvs_shard builds alerted on 11-27). A crate not seen that day
# still alerts.
# The profile directory is matched without requiring `target/` above it: a lane
# with its own CARGO_TARGET_DIR (~/.amux/tmp/mvs-infra/tgt-v1ready/debug/deps/...)
# alerted on every run of the shard's commit_tail_boot test (12-08).
TEST_HASH = re.compile(r"-[0-9a-f]{16}$")
TEST_BINARY = re.compile(r"/[^/ ]+/deps/[^/ ]+-[0-9a-f]{16}(\s|$)")
FILE_SERVER = re.compile(
    r"(-m\s+(http\.server|SimpleHTTPServer)\b|\bhttp-server\b|\bnpx\s+serve\b|\bserve\s+-[ls]\b)"
)


class CouldNotRun(Exception):
    pass


def clean(text: object, n: int = 60) -> str:
    return re.sub(r"[^A-Za-z0-9._:\[\]/@-]", "_", str(text))[:n]


def run(cmd: list[str], timeout: int = 30) -> str:
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    except (OSError, subprocess.SubprocessError) as exc:
        raise CouldNotRun(f"{cmd[0]}: {exc}") from exc
    # lsof exits 1 when a filter matches nothing; that is an empty answer.
    if p.returncode not in (0, 1) or (p.returncode == 1 and p.stderr.strip()):
        raise CouldNotRun(f"{cmd[0]} exit {p.returncode}: {p.stderr.strip()[:200]}")
    return p.stdout


def is_loopback(addr: str) -> bool:
    return addr.startswith("127.") or addr in ("::1", "[::1]", "localhost")


def is_tailnet(addr: str) -> bool:
    """A Tailscale address (100.64.0.0/10, or Tailscale's fd7a:115c:a1e0::/48)."""
    a = addr.strip("[]")
    if a.lower().startswith("fd7a:115c:a1e0:"):
        return True
    m = re.match(r"100\.(\d+)\.", a)
    return bool(m) and 64 <= int(m.group(1)) <= 127


def is_private(addr: str) -> bool:
    a = addr.strip("[]")
    if is_loopback(a) or a.startswith(("10.", "192.168.", "169.254.", "fe80:", "fd", "fc")):
        return True
    m = re.match(r"(\d+)\.(\d+)\.", a)
    if m:
        x, y = int(m.group(1)), int(m.group(2))
        return (x == 172 and 16 <= y <= 31) or (x == 100 and 64 <= y <= 127)
    return False


# A reverse shell holds its socket in one of these. They are judged per
# destination and never accepted by name.
SHELLS = {"bash", "sh", "zsh", "dash", "ksh", "nc", "ncat", "netcat", "socat",
          "telnet", "perl", "ruby", "php",
          # Launchers: `env X=1 git ...` and friends hold the socket the same way.
          "env", "xargs", "nohup", "timeout", "sudo"}

# git, and the utilities a git or gh script runs while its socket is open (a
# child of `git fetch` that execs `date` or `grep` inherits the connection and
# lsof names the child). Accepting these by name would hide them reaching any
# host, and alerting on GitHub alone was every alert they raised (11-22 to
# 11-24: grep, date and git, each to 140.82.112.0/20). So they are judged per
# destination like a shell: GitHub is quiet, anything else alerts.
# lsof and the kernel cut a name short (git-remot, git-remote-http), so any
# git-remote-* helper counts by prefix. The set holds the coreutils a hook or
# script commonly runs, so a new child (mkdir on 11-27) does not need its own
# alert and fix; none of them opens a socket of its own.
GIT_AND_INHERITORS = {"git", "date", "grep", "sed", "awk", "cat", "head", "tail",
                      "sort", "cut", "tr", "wc", "sleep", "mkdir", "rm", "mv", "cp",
                      "ls", "touch", "ln", "chmod", "basename", "dirname", "readlink",
                      "realpath", "mktemp", "tee", "printf", "echo", "expr", "test",
                      "uname", "stat", "find", "uniq", "diff", "true", "false", "id",
                      "whoami", "hostname", "pwd",
                      # macOS keychain CLI: gh (go-keyring) execs it to read its
                      # login while its GitHub socket is open (11-28).
                      "security"}
PER_DESTINATION = SHELLS | GIT_AND_INHERITORS


def per_destination(cmd: str) -> bool:
    return cmd in PER_DESTINATION or cmd.startswith("git-remot")


# GitHub's front ends, judged per destination for git and the tools it runs
# (see the block above). 140.82.112.0/20 is GitHub's own ASN. In 2026 GitHub
# moved github.com onto Azure, so the git/web front ends also answer from Azure:
# verified 12-22, github.com resolves into 40.121.125.0/24, the cert there is
# CN=github.com, and api.github.com/meta lists /28s inside it under git/web.
# codeload stays on 140.82.x. --rebaseline refreshes GITHUB_NETS from meta and
# caches it in the baseline (github_nets); this static set is the offline
# fallback and what an older baseline without that key uses, so the fix holds
# even before a rebaseline runs.
STATIC_GITHUB_NETS = ("140.82.112.0/20", "40.121.125.0/24")
GITHUB_META_KEYS = ("git", "web", "api", "hooks", "packages")


def _nets(cidrs) -> list:
    out = []
    for c in cidrs:
        try:
            out.append(ipaddress.ip_network(str(c), strict=False))
        except ValueError:
            pass
    return out


GITHUB_NETS = _nets(STATIC_GITHUB_NETS)  # replaced at runtime from the baseline


def github_nets_from_meta() -> list[str]:
    """GitHub's published IPv4 front-end CIDRs from api.github.com/meta, or []."""
    try:
        with urllib.request.urlopen("https://api.github.com/meta", timeout=10) as r:
            d = json.load(r)
    except Exception:
        return []
    cidrs = {c for k in GITHUB_META_KEYS for c in (d.get(k) or []) if ":" not in str(c)}
    return sorted(cidrs)


def is_github(addr: str) -> bool:
    try:
        ip = ipaddress.ip_address(addr.strip("[]"))
    except ValueError:
        return False
    return any(ip in n for n in GITHUB_NETS)


def split_hostport(s: str) -> tuple[str, str]:
    host, _, port = s.rpartition(":")
    return host, port


def norm_command(name: str) -> str:
    # Claude Code names its process after its version (2.1.318).
    return "claude" if re.fullmatch(r"\d+\.\d+\.\d+", name) else name


def parse_lsof(text: str) -> list[dict]:
    """lsof -F pcn output: p<pid>, c<command>, n<name> lines."""
    rows, pid, cmd = [], None, None
    for ln in text.splitlines():
        if not ln:
            continue
        tag, val = ln[0], ln[1:]
        if tag == "p":
            pid, cmd = int(val), None
        elif tag == "c":
            cmd = val
        elif tag == "n" and pid is not None:
            rows.append({"pid": pid, "command": norm_command(cmd or "?"), "name": val})
    return rows


def cmdline(pid: int) -> str:
    try:
        return run(["ps", "-o", "command=", "-p", str(pid)], timeout=10).strip()
    except CouldNotRun:
        return ""


def parent_cmdline(pid: int) -> str:
    try:
        ppid = run(["ps", "-o", "ppid=", "-p", str(pid)], timeout=10).strip()
    except CouldNotRun:
        return ""
    return cmdline(int(ppid)) if ppid.isdigit() and int(ppid) > 1 else ""


def cwd_of(pid: int) -> str:
    # The working directory names the lane that started a process (its
    # ~/.amux/tmp/<worker> scratch or its worktree), which is gone once the
    # process is stopped.
    try:
        out = run(["lsof", "-a", "-p", str(pid), "-d", "cwd", "-Fn"], timeout=10)
    except CouldNotRun:
        return ""
    return next((x[1:] for x in out.splitlines() if x.startswith("n")), "")


APP_PREFIXES = ("/Applications/", "/System/", "/usr/libexec/", "/usr/sbin/")


def exe_path(pid: int) -> str:
    try:
        return run(["ps", "-o", "comm=", "-p", str(pid)], timeout=10).strip()
    except CouldNotRun:
        return ""


def is_app_bundle(path: str) -> bool:
    return path.startswith(APP_PREFIXES) and (".app/" in path or not path.startswith("/Applications/"))


def collect() -> dict:
    t0 = time.monotonic()
    listen = parse_lsof(run(["lsof", "-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcn"], timeout=LSOF_TIMEOUT))
    if not listen:
        # amux itself listens, so an empty answer means lsof saw nothing.
        raise CouldNotRun("lsof returned no listeners")
    wide = []
    for r in listen:
        host, port = split_hostport(r["name"])
        if not is_loopback(host.strip("[]")):
            wide.append({**r, "host": host, "port": port})
    est = parse_lsof(run(["lsof", "-nP", "-iTCP", "-sTCP:ESTABLISHED", "-F", "pcn"], timeout=LSOF_TIMEOUT))
    lsof_s = time.monotonic() - t0
    egress: dict[str, set[str]] = {}
    paths: dict[int, str] = {}
    for r in est:
        _, _, remote = r["name"].partition("->")
        host, _ = split_hostport(remote)
        if remote and not is_private(host):
            if r["pid"] not in paths:
                paths[r["pid"]] = exe_path(r["pid"])
            # Installed app bundles and the OS reach the internet by design and
            # alerted on first sight with nothing to act on (Obsidian, Spotify).
            # A hijacked agent runs command-line tools, which still alert.
            if is_app_bundle(paths[r["pid"]]):
                continue
            egress.setdefault(r["command"], set()).add(host)
    # The tailnet probe alone may fail. On 2026-12-26 the tailscale CLI hung on
    # its local API for minutes while the tailnet itself served normally, and
    # one hung command took the listener, egress and request checks down with
    # it. Now the rest still runs and the gap is reported (main exits 2).
    tailnet_error = ""
    try:
        ts = json.loads(run([TAILSCALE, "status", "--json"]))
        serve = run([TAILSCALE, "serve", "status", "--json"]).strip()
    except (CouldNotRun, ValueError) as exc:
        tailnet_error = " ".join(str(exc).split())[:200]
        ts, serve = {}, ""
    me = ts.get("Self") or {}
    peers = {}
    for p in ([me, *(ts.get("Peer") or {}).values()] if ts else []):
        ips = p.get("TailscaleIPs") or []
        peers[p.get("ID") or p.get("PublicKey") or p.get("HostName")] = {
            "host": p.get("DNSName") or p.get("HostName") or "?",
            "ip": ips[0] if ips else "",
            "user": p.get("UserID"),
            "shared": bool(p.get("ShareeNode")),
        }
    serving = serve not in ("", "{}", "null")
    fw = run(["/usr/libexec/ApplicationFirewall/socketfilterfw", "--getglobalstate"]).strip()
    return {
        "lsof_s": lsof_s,
        "wide": wide,
        "egress": egress,
        "peers": peers,
        "self_user": me.get("UserID"),
        "serving": serving,
        "firewall": "on" if "enabled" in fw.lower() else "off" if "disabled" in fw.lower() else fw[:40],
        "tailnet_error": tailnet_error,
    }


def request_log_db() -> Path:
    """The database that holds _amux_request_log: the history database after the split,
    the live one before it. Refuses, naming every file it read, when neither has it."""
    tried = []
    for db in dict.fromkeys((HISTORY_DB, DB)):
        if not db.exists():
            tried.append(f"{db} (missing)")
            continue
        try:
            con = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=10)
            hit = con.execute(
                "select 1 from sqlite_master where type='table' and name='_amux_request_log'"
            ).fetchone()
            con.close()
        except sqlite3.Error as exc:
            tried.append(f"{db} ({exc})")
            continue
        if hit:
            return db
        tried.append(f"{db} (no table)")
    raise CouldNotRun("request log not found: " + "; ".join(tried))


def requests_since(since: float, peer_ips: set[str]) -> dict:
    db = request_log_db()
    try:
        con = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=10)
        rows = con.execute(
            "select coalesce(client_ip,''), count(*), sum(status in (401,403)), max(ts) "
            "from _amux_request_log where ts > ? group by 1",
            (since,),
        ).fetchall()
        newest = con.execute("select max(ts) from _amux_request_log").fetchone()[0]
        con.close()
    except sqlite3.Error as exc:
        raise CouldNotRun(f"request log: {exc}") from exc
    return {"clients": rows, "newest": newest or since, "peer_ips": peer_ips, "db": db.name}


def evaluate(snap: dict, base: dict, reqs: dict) -> list[dict]:
    out = []
    allowed = {(c, p) for c, p in base.get("listeners", [])}
    allowed_cmds = {c for c, _ in base.get("listeners", [])}
    for w in snap["wide"]:
        port = w["port"]
        known = (w["command"], port) in allowed or (
            w["command"].startswith(DYNAMIC_PORT_COMMANDS) and w["command"] in allowed_cmds
        )
        if FILE_SERVER.search(w.get("cmdline", "")):
            out.append({"key": f"fileserver:{w['pid']}:{port}", "kind": "FILE-SERVER", "w": w})
        elif not known:
            test = bool(TEST_BINARY.search(w.get("cmdline", ""))
                        or TEST_BINARY.search(w.get("parent", "")))
            name = TEST_HASH.sub("", w["command"]) if test else w["command"]
            key = f"listener:{name}:{'cargo-test' if test else port}"
            if not any(r["key"] == key for r in out):  # one line per test binary
                out.append({"key": key, "kind": "LISTENER", "w": w, "test": test})
    known_peers = set(base.get("peers", []))
    for pid, p in snap["peers"].items():
        if pid not in known_peers:
            out.append({"key": f"peer:{pid}", "kind": "NEW-PEER", "p": p})
        if p["shared"]:
            out.append({"key": f"shared:{pid}", "kind": "SHARED-PEER", "p": p})
        if snap.get("self_user") and p["user"] and p["user"] != snap["self_user"]:
            out.append({"key": f"foreign:{pid}", "kind": "FOREIGN-PEER", "p": p})
    if snap["serving"]:
        out.append({"key": "serve:on", "kind": "SERVE-ON"})
    if base.get("firewall") and snap["firewall"] != base["firewall"]:
        out.append({"key": f"firewall:{snap['firewall']}", "kind": "FIREWALL", "state": snap["firewall"]})
    known_egress = set(base.get("egress", []))
    for cmd in sorted(snap["egress"]):
        if per_destination(cmd):
            for addr in sorted(snap["egress"][cmd]):
                if not is_github(addr):
                    out.append({"key": f"egress:{cmd}:{addr}", "kind": "NEW-EGRESS",
                                "cmd": cmd, "n": 1, "to": [addr]})
            continue
        if cmd not in known_egress:
            out.append({"key": f"egress:{cmd}", "kind": "NEW-EGRESS", "cmd": cmd,
                        "n": len(snap["egress"][cmd]), "to": sorted(snap["egress"][cmd])[:3]})
    for ip, n, fails, _ in reqs["clients"]:
        # An empty client_ip is a request with no socket: the server calling its own
        # router in-process (the event dispatcher running a schedule, 12-09). It never
        # crossed the network, so it is no client; its refusals still count below.
        # Without the tailnet probe the peer list is unknown, so a tailnet
        # client cannot be judged; the summary names the gap, and the first
        # measured run after it judges the gap's tailnet clients (gap_clients).
        # Any other address is still judged.
        unjudged = snap.get("tailnet_error") and is_tailnet(ip or "")
        if ip and not is_loopback(ip) and not unjudged and ip not in reqs["peer_ips"]:
            out.append({"key": f"client:{ip}", "kind": "UNKNOWN-CLIENT", "ip": ip, "n": n, "fails": fails})
        if (fails or 0) >= AUTH_FAIL_BURST:
            # Keyed by hour so a continuing burst reports again, at most hourly.
            hour = int(time.time() // 3600)
            out.append({"key": f"burst:{ip}:{hour}", "kind": "AUTH-BURST", "ip": ip, "n": n, "fails": fails})
    # Tailnet clients seen during a gap that just ended, judged now that the peer
    # list is known. Refusals are not counted again: the runs in the gap did.
    seen_ips = {r.get("ip") for r in out}
    for ip, n, fails, _ in reqs.get("gap_clients", []):
        if ip and is_tailnet(ip) and ip not in reqs["peer_ips"] and ip not in seen_ips:
            out.append({"key": f"client:{ip}", "kind": "UNKNOWN-CLIENT", "ip": ip, "n": n, "fails": fails})
    return out


def line(r: dict) -> str:
    k = r["kind"]
    if "w" in r:
        w = r["w"]
        s = f"{k} {clean(w['command'])} pid {w['pid']} on {clean(w['host'])}:{clean(w['port'])}"
        s += " (stopped)" if r.get("stopped") else ""
        s += " (cargo test binary; its other random ports stay quiet for a day)" if r.get("test") else ""
        return s + (f" started in {clean(r['cwd'], 120)}" if r.get("cwd") else "")
    if "p" in r:
        return f"{k} {clean(r['p']['host'])} {clean(r['p']['ip'])}"
    if k == "NEW-EGRESS":
        to = " ".join(clean(a, 45) for a in r.get("to", []))
        return f"{k} {clean(r['cmd'])} to {r['n']} public address(es): {to}"
    if k in ("UNKNOWN-CLIENT", "AUTH-BURST"):
        return f"{k} {clean(r['ip'])}: {r['n']} requests, {r['fails']} refused (401/403)"
    if k == "FIREWALL":
        return f"{k} macOS application firewall is now {clean(r['state'])}"
    return f"{k} tailscale serve or funnel has a config"


def fix(rows: list[dict]) -> None:
    for r in rows:
        if r["kind"] != "FILE-SERVER":
            continue
        r["cwd"] = cwd_of(r["w"]["pid"])
        try:
            os.kill(r["w"]["pid"], signal.SIGTERM)
            r["stopped"] = True
        except OSError:
            r["stopped"] = False


def save(name: str, obj) -> None:
    STATE.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=STATE, prefix=f".{name}.")
    with os.fdopen(fd, "w") as fh:
        json.dump(obj, fh, indent=1, sort_keys=True)
    os.replace(tmp, STATE / name)


def load(name: str, default):
    p = STATE / name
    return json.loads(p.read_text()) if p.exists() else default


def baseline_of(snap: dict) -> dict:
    return {
        "listeners": sorted({(w["command"], w["port"]) for w in snap["wide"]
                             if not FILE_SERVER.search(w.get("cmdline", ""))}),
        "peers": sorted(snap["peers"]),
        "egress": sorted(snap["egress"]),
        "firewall": snap["firewall"],
        "github_nets": sorted(set(STATIC_GITHUB_NETS) | set(github_nets_from_meta())),
    }


def rebaselined(old: dict | None, snap: dict) -> dict:
    # Adds to what was accepted. Replacing it forgot every name not running
    # at that moment: restic, accepted at its 03:00 run on 11-24, alerted
    # again on 11-25 after later rebaselines taken while it was idle.
    new = baseline_of(snap)
    if old:
        new["listeners"] = sorted({tuple(x) for x in old.get("listeners", [])}
                                  | set(new["listeners"]))
        new["egress"] = sorted(set(old.get("egress", [])) | set(new["egress"]))
        # A rebaseline taken while the tailnet probe failed saw no peers; keep
        # the accepted ones rather than recording an empty tailnet.
        if snap.get("tailnet_error"):
            new["peers"] = sorted(old.get("peers", []))
        # Keep any GitHub blocks already cached, so a rebaseline whose meta
        # fetch failed does not drop them back to the static set.
        new["github_nets"] = sorted(set(old.get("github_nets", [])) | set(new["github_nets"]))
    return new


# An alerted key stays quiet this long after it was last present, so a dev
# server restarted every few minutes on the same wide port alerts once a day
# instead of on every return. Keys that carry a pid (file servers) still alert
# for each new process.
SEEN_TTL = int(os.environ.get("NETWORK_WATCH_SEEN_TTL", str(24 * 3600)))


def remember(seen, keys, now: float) -> dict:
    """Seen keys still inside the TTL, with the present ones stamped now."""
    if isinstance(seen, list):  # older state: a bare list of keys
        seen = {k: now for k in seen}
    kept = {k: t for k, t in seen.items() if now - t < SEEN_TTL}
    kept.update({k: now for k in keys})
    return kept


def main() -> int:
    dry, do_fix = "--dry-run" in sys.argv, "--fix" in sys.argv
    try:
        base = load("baseline.json", None)
        seen = remember(load("seen.json", {}), [], time.time())
        cursor = load("cursor.json", {}).get("ts", time.time() - 6 * 3600)
        snap = collect()
        for w in snap["wide"]:
            w["cmdline"] = cmdline(w["pid"])
            w["parent"] = parent_cmdline(w["pid"])
        peer_ips = {p["ip"] for p in snap["peers"].values() if p["ip"]}
        reqs = requests_since(cursor, peer_ips)
        # The first measured run after a tailnet gap also reads the gap's
        # requests, for its tailnet clients only. The cursor itself always
        # advances: holding it re-read the same window every run, and a burst
        # inside it re-alerted every hour (2026-12-26).
        since = gap_since()
        if since is not None and not snap.get("tailnet_error") and since < cursor:
            reqs["gap_clients"] = requests_since(since, peer_ips)["clients"]
    except (CouldNotRun, ValueError, OSError) as exc:
        print(f"network watch could not run: {type(exc).__name__}: {exc}", file=sys.stderr)
        return 2
    first = base is None or "--rebaseline" in sys.argv
    snap["no_baseline"] = base is None
    if first:
        base = rebaselined(base, snap)
    global GITHUB_NETS
    GITHUB_NETS = _nets(base.get("github_nets") or STATIC_GITHUB_NETS)
    rows = evaluate(snap, base, reqs)
    if not dry and snap.get("tailnet_error"):
        gap_started()  # before delivery, so a failed send cannot delay the clock
    fresh = [r for r in rows if r["key"] not in seen]
    if do_fix and not dry:
        fix(fresh)
    print(
        f"{len(snap['wide'])} wide listeners, "
        + (f"tailnet NOT MEASURED ({snap['tailnet_error']}), " if snap.get("tailnet_error")
           else f"{len(snap['peers'])} tailnet nodes, ")
        + f"{len(snap['egress'])} processes with public egress (lsof {snap.get('lsof_s', 0):.0f}s), firewall {snap['firewall']}, "
        f"{len(reqs['clients'])} clients in the request window ({reqs['db']}), "
        f"{len(rows)} anomalies, {len(fresh)} unseen"
        + ((" (baseline deferred until the tailnet answers)" if snap.get("tailnet_error") and not base.get("peers")
            else " (baseline recorded)") if first else "")
    )
    for r in fresh:
        print("  " + line(r))
    if fresh:
        body = "Network watch: new anomalies on this amux host.\n" + "\n".join(
            line(r) for r in fresh[:30]
        )
        if len(fresh) > 30:
            body += f"\n... and {len(fresh) - 30} more"
        body += "\nTriage per docs/security/NETWORK-WATCH.md; --rebaseline once one is accepted as normal."
        if dry:
            print(body)
            return tailnet_gap_code(snap, record=False)
        try:
            p = subprocess.run([AMUX, "send", WORKER, "--no-board", "--stdin"], input=body,
                               text=True, capture_output=True, timeout=60)
            sent, why = p.returncode == 0, p.stderr.strip()[:200]
        except (OSError, subprocess.SubprocessError) as exc:
            sent, why = False, str(exc)
        if not sent:
            print(f"network watch found {len(fresh)} but could not deliver: {why}", file=sys.stderr)
            return 3
    if not dry:
        # A first baseline taken without the tailnet would record no peers and
        # flag every node on the next healthy run; take it then instead.
        if first and not (snap.get("tailnet_error") and not base.get("peers")):  # same test as the summary
            save("baseline.json", base)
        save("seen.json", remember(seen, [r["key"] for r in rows], time.time()))
        save("cursor.json", {"ts": reqs["newest"]})
    return tailnet_gap_code(snap, record=not dry)


# A short tailscale outage is logged (exit 4); one this long alerts (exit 2).
def _gap_hours(raw: str | None) -> float:
    try:
        v = float(raw or "6")
    except ValueError:
        return 6.0
    return v if math.isfinite(v) and v >= 0 else 6.0


TAILNET_GAP_ALERT_H = _gap_hours(os.environ.get("NETWORK_WATCH_TAILNET_GAP_ALERT_H"))


def gap_since() -> float | None:
    """When the current tailnet gap began, or None. A corrupt record reads as
    no gap rather than failing every run."""
    try:
        v = load("tailnet_gap.json", {})
        since = float(v.get("since")) if isinstance(v, dict) and v.get("since") is not None else None
    except (ValueError, TypeError, OSError):
        return None
    return since if since is not None and math.isfinite(since) else None


def gap_started() -> None:
    if gap_since() is None:
        save("tailnet_gap.json", {"since": time.time()})


def tailnet_gap_code(snap: dict, record: bool) -> int:
    """0 with the tailnet measured; 4 inside a short gap; 2 once it is long.

    On 2026-12-26 the tailscale CLI hung for hours while the tailnet served
    normally. Exit 2 on every run woke the owning worker with nothing it could
    act on; a gap that lasts still alerts, because new peers, sharing and serve
    or funnel go unseen while it does."""
    if not snap.get("tailnet_error"):
        if record and (STATE / "tailnet_gap.json").exists():
            save("tailnet_gap.json", {})
        return 0
    now = time.time()
    since = gap_since() or now
    if record and gap_since() is None:
        save("tailnet_gap.json", {"since": now})
    hours = (now - since) / 3600
    print(f"network watch ran without the tailnet probe for {hours:.1f}h: {snap['tailnet_error']}",
          file=sys.stderr)
    # With no baseline the run compared the snapshot with itself, so it saw
    # nothing and must not read as a clean, logged run.
    if snap.get("no_baseline"):
        print("network watch has no baseline yet and will not take one without the tailnet", file=sys.stderr)
        return 2
    return 2 if hours >= TAILNET_GAP_ALERT_H else 4


if __name__ == "__main__":
    sys.exit(main())
