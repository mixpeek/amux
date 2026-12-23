#!/usr/bin/env python3
"""Create, update or remove the amux-land runner machine on Hetzner. COSTS MONEY while it exists: a flat monthly price.

    provision.py up [--type ccx33] [--slots 1] --approved MSG-N    create it if missing, then set it up
    provision.py status                                             machine, price, runners
    provision.py down --approved MSG-N                              delete the machine (billing stops)

It only ever touches servers labelled purpose=land-runner, and never makes more than MAX_MACHINES.
Needs HCLOUD_TOKEN in ~/.amux/server.env and a `gh` login that administers the repository.
SSH is open to one address: this machine's, as the server sees it (--from to set it).
"""
import argparse, json, os, subprocess, sys, time, urllib.error, urllib.request

API, REPO, LABEL = "https://api.hetzner.cloud/v1", "mixpeek/amux", "purpose=land-runner"
# Owner, 2026-12-23: "the cost should be fixed not unbound". Nothing here scales by itself; a
# second machine means changing this number, with the owner's yes to the new monthly price.
MAX_MACHINES = 1
HERE = os.path.dirname(os.path.abspath(__file__))
KEY = os.path.expanduser("~/.ssh/amux_land_runner")


def token():
    for line in open(os.path.expanduser("~/.amux/server.env")):
        if line.startswith("HCLOUD_TOKEN="):
            return line.split("=", 1)[1].strip().strip("\"'")
    raise SystemExit("HCLOUD_TOKEN is not in ~/.amux/server.env")


def hz(method, path, body=None):
    req = urllib.request.Request(API + path, method=method, data=json.dumps(body).encode() if body else None,
                                 headers={"Authorization": "Bearer " + token(), "Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return json.loads(r.read() or b"{}")
    except urllib.error.HTTPError as e:
        raise SystemExit("hetzner %s %s: %d %s" % (method, path, e.code, e.read()[:300].decode("utf8", "replace")))


def gh(*a):
    env = {k: v for k, v in os.environ.items() if k not in ("GH_TOKEN", "GITHUB_TOKEN")}
    return subprocess.run(["gh", "api", *a], env=env, check=True, capture_output=True, text=True).stdout


def machines():
    return hz("GET", "/servers?label_selector=" + LABEL)["servers"]


def ssh(ip, cmd, stdin=""):
    return subprocess.run(["ssh", "-i", KEY, "-o", "IdentitiesOnly=yes", "-o", "StrictHostKeyChecking=accept-new", "-o", "ConnectTimeout=10",
                           "-o", "ServerAliveInterval=20", "root@" + ip, cmd], input=stdin, text=True)


def up(a):
    if not os.path.exists(KEY):
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "amux-land-runner", "-f", KEY], check=True)
    pub = open(KEY + ".pub").read().strip()
    keys = [k for k in hz("GET", "/ssh_keys?name=amux-land-runner")["ssh_keys"]]
    key = keys[0] if keys else hz("POST", "/ssh_keys", {"name": "amux-land-runner", "public_key": pub})["ssh_key"]
    rules = [{"direction": "in", "protocol": "tcp", "port": "22", "source_ips": [a.source + "/32"], "description": "ssh from the amux Mac"}]
    fws = hz("GET", "/firewalls?name=amux-land-runner")["firewalls"]
    if fws:
        fw = fws[0]
        hz("POST", "/firewalls/%d/actions/set_rules" % fw["id"], {"rules": rules})
    else:
        fw = hz("POST", "/firewalls", {"name": "amux-land-runner", "rules": rules})["firewall"]
    have = machines()
    m = next((s for s in have if s["name"] == a.name), None)
    if not m:
        if len(have) >= MAX_MACHINES:
            raise SystemExit("already %d land machines; the pool is capped at %d" % (len(have), MAX_MACHINES))
        m = hz("POST", "/servers", {"name": a.name, "server_type": a.type, "location": a.location, "image": "ubuntu-24.04",
                                    "ssh_keys": [key["id"]], "firewalls": [{"firewall": fw["id"]}],
                                    "labels": {"purpose": "land-runner", "owner": "amux-cloud", "approved": a.approved}})["server"]
        print("verdict=land_machine_created name=%s type=%s location=%s" % (a.name, a.type, a.location), flush=True)
    ip = m["public_net"]["ipv4"]["ip"]
    for _ in range(40):
        if ssh(ip, "true").returncode == 0:
            break
        time.sleep(6)
    else:
        raise SystemExit("the machine never answered ssh")
    for f in ("setup.sh", "job-started.sh"):
        with open(os.path.join(HERE, f)) as fh:
            if ssh(ip, "umask 022; cat > /root/%s" % f, fh.read()).returncode:
                raise SystemExit("could not copy %s" % f)
    reg = json.loads(gh("-X", "POST", "repos/%s/actions/runners/registration-token" % REPO))["token"]
    return ssh(ip, "bash /root/setup.sh %d /root/job-started.sh" % a.slots, reg + "\n").returncode


def status(_):
    ms = machines()
    for m in ms:
        price = next(p for p in m["server_type"]["prices"] if p["location"] == (m.get("location") or m["datacenter"]["location"])["name"])
        print("%s %s %s %s since %s, %.0f/month" % (m["name"], m["server_type"]["name"], m["status"], m["public_net"]["ipv4"]["ip"],
                                                      m["created"][:16], float(price["price_monthly"]["net"])))
    print("%d land machine(s), cap %d" % (len(ms), MAX_MACHINES))
    for r in json.loads(gh("repos/%s/actions/runners?per_page=100" % REPO))["runners"]:
        print("runner %s %s busy=%s labels=%s" % (r["name"], r["status"], r["busy"], ",".join(l["name"] for l in r["labels"])))
    return 0


def down(a):
    for m in machines():
        if m["name"] == a.name:
            hz("DELETE", "/servers/%d" % m["id"])
            print("verdict=land_machine_deleted name=%s" % a.name)
    return 0


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("cmd", choices=("up", "status", "down"))
    ap.add_argument("--name", default="amux-land-1")
    ap.add_argument("--type", default="ccx33")
    ap.add_argument("--location", default="hel1")
    ap.add_argument("--slots", type=int, default=1)
    ap.add_argument("--from", dest="source", help="the one IPv4 address allowed to ssh in")
    ap.add_argument("--approved", help="the owner's go for the spend or the removal, e.g. MSG-123")
    a = ap.parse_args()
    if a.cmd != "status" and not a.approved:
        raise SystemExit("%s changes what Hetzner bills: pass --approved <the owner's go, e.g. MSG-123>" % a.cmd)
    if a.cmd == "up" and not a.source:
        raise SystemExit("up needs --from <this machine's public IPv4>")
    return {"up": up, "status": status, "down": down}[a.cmd](a)


if __name__ == "__main__":
    sys.exit(main())
