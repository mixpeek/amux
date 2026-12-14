#!/usr/bin/env python3
"""amux box: a narrowly scoped cloud machine for one goal, which expires.

    amux box up --goal "<one goal>" [--check "<cmd>"] [--ttl 4h] [--size m]
                [--grant bucket:<name>:read] [--grant registry:<loc>/<repo>:push]
                [--grant role:<role>] [--owner <worker>] [--standard] [--dry-run]
                [--bare] [--no-accounts] [--include-key KEY]
    amux box provision <id> [--only bootstrap|config|accounts] [--no-accounts] [--include-key KEY]
    amux box verify <id> [--json] [--no-ssh]
    amux box ls
    amux box ssh <id> [-- <command>]
    amux box down <id> [--why <text>]
    amux box reap <id>          (run by the box's reaper schedule)
    amux box quote [--size m] [--ttl 4h] [--standard]
    amux box receipts

A box ends on whichever comes first:
  - its TTL, enforced by the cloud itself (GCP max-run-duration with termination action
    DELETE), so it ends even when amux is down;
  - its goal check passing (exit 0, the AMUX_GOAL_CHECK contract), run by the reaper;
  - AMUX_BOX_IDLE_MIN (30) minutes with no login session and a quiet CPU: the box powers
    itself off and the reaper deletes it.

A box is an amux host like this one, without its workers (owner, 2026-12-14: "it should be a
copy of the amux server without all the workers. Same configurations however"). Once the
instance is up, `up` provisions it over the SSH session: cloud/desktop/bootstrap.sh in box mode
(amux on 127.0.0.1 only; the claude, codex, gemini and grok CLIs; Claude account rotation), this
server's configuration (server.env, the global and group scope files, settings prefs, skills and
the Claude Code, Gemini and Codex settings, minus CONFIG_DENY), then signs the box into every
Claude account the local rotation has, each with the box's own token. Values travel on the SSH
session's stdin only, never in argv or instance metadata. `--bare` gives the old empty machine.
A failed step says so, stays on the box record and its receipt, and `amux box provision <id>`
resumes it.

It has no public IP. You reach it through an IAP TCP tunnel with OS Login (no SSH keys in
instance metadata), or Tailscale when AMUX_BOX_TAILSCALE_CLIENT_ID/SECRET name an OAuth
client: then the box joins with a one-time, ephemeral, pre-authorised key tagged
AMUX_BOX_TAILSCALE_TAG that expires with the box. It runs as its own service account that
holds only the --grant entries, and that account is deleted with the box.

Spend: spot unless --standard; labels owner, end-date, cost-per-day-usd-cents and anything
in AMUX_BOX_LABELS (e.g. cost-center=ci). AMUX_BOX_CAP_CHECK, when set, is a shell command
run before any resource is made, with AMUX_BOX_OWNER and AMUX_BOX_USD_DAY in its
environment; a non-zero exit refuses the box. Teardown writes a receipt (hours, USD, why)
to receipts.jsonl and sends it to the owning worker.

Settings come from the environment (server.env or the Scope tab; nothing here is specific
to any one company): AMUX_BOX_PROJECT (required), AMUX_BOX_ZONE (us-east1-b),
AMUX_BOX_ACCOUNT (gcloud --account), AMUX_BOX_NETWORK (default), AMUX_BOX_SUBNET,
AMUX_BOX_IMAGE (a host: Ubuntu 24.04, ubuntu-2404-lts-amd64; --bare: debian-12) or
AMUX_BOX_SNAPSHOT, AMUX_BOX_DISK_GB (50), AMUX_BOX_LABELS, AMUX_BOX_CAP_CHECK,
AMUX_BOX_IDLE_MIN, AMUX_BOX_REAP_EVERY (5m), AMUX_BOX_DIR (~/.amux/boxes), AMUX_BOX_SSH_WAIT_S
(300), AMUX_BOX_CONFIG_INCLUDE (denied keys to copy anyway, comma-separated), AMUX_BOX_REPO (where
cloud/desktop is read from: this checkout, then AMUX_REPO_DIR, then ~/Dev/amux; origin/main's
bytes when the checkout has them), AMUX_BOX_CLAUDE_ACCOUNTS=0 (skip the Claude sign-ins).
"""

from __future__ import annotations

import argparse
import base64
import datetime as dt
import io
import ipaddress
import json
import os
import re
import secrets
import shlex
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.parse
import urllib.request
from pathlib import Path

SIZES = {  # name -> machine type; any GCP machine type also works as --size
    "xs": "e2-standard-2",
    "s": "e2-standard-4",
    "m": "n2-standard-8",
    "hm": "n2-highmem-8",
    "l": "n2-standard-16",
    # GPU (owner, 2026-12-14): Google's G4, NVIDIA RTX PRO 6000 (Blackwell), one
    # 96 GB GPU per 48 vCPUs. Measured in us-east1 that day: g4-standard-48 is
    # about 3.40 USD/h on demand and 0.97 USD/h spot, GPU included in G4's rates.
    "gpu": "g4-standard-48",
    "gpu2": "g4-standard-96",
    "gpu4": "g4-standard-192",
    "gpu8": "g4-standard-384",
}
# Machine families that carry GPUs. A GPU machine cannot live-migrate, so it
# stops for host maintenance, and it boots an image with the NVIDIA driver.
GPU_FAMILIES = {"g4", "g2", "a2", "a3", "a4", "a4x"}
# Families that take no Persistent Disk: they boot from Hyperdisk.
HYPERDISK_FAMILIES = {"g4", "a3", "a4", "a4x"}
# Deep Learning VM, CUDA 12.9 with NVIDIA driver 580 (Blackwell), Ubuntu 24.04.
GPU_IMAGE = "projects/deeplearning-platform-release/global/images/family/common-cu129-ubuntu-2404-nvidia-580"


def family(machine: str) -> str:
    return machine.split("-", 1)[0]


def is_gpu(machine: str) -> bool:
    return family(machine) in GPU_FAMILIES


def disk_type(machine: str) -> str:
    return env("AMUX_BOX_DISK_TYPE") or ("hyperdisk-balanced" if family(machine) in HYPERDISK_FAMILIES else "pd-balanced")
# Catalog name of each machine family's per-vCPU and per-GiB SKUs.
FAMILY_SKU = {"e2": "E2", "n2": "N2", "n2d": "N2D AMD", "c2d": "C2D AMD", "c3": "C3", "t2d": "T2D AMD", "g4": "G4", "g2": "G2"}
COMPUTE_SERVICE = "6F81-5844-456A"
PRICE_TTL_S = 86400
HOURS_PER_MONTH = 730

STARTUP = r"""#!/bin/bash
# amux box: on a GPU machine, say whether the driver sees the GPU (Secure Boot can
# refuse an unsigned module, which shows here as box_gpu_missing).
if lspci 2>/dev/null | grep -qi nvidia; then
  if nvidia-smi -L >/tmp/amux-box-gpu 2>&1; then logger -t amux-box "verdict=box_gpu_ready $(head -1 /tmp/amux-box-gpu)"
  else logger -t amux-box "verdict=box_gpu_missing $(head -1 /tmp/amux-box-gpu)"; fi
fi
# amux box: power off after IDLE_MIN minutes with no login session and a quiet CPU.
IDLE_MIN=$(curl -s -H 'Metadata-Flavor: Google' http://metadata.google.internal/computeMetadata/v1/instance/attributes/amux-box-idle-min || echo 30)
TS_KEY=$(curl -sf -H 'Metadata-Flavor: Google' http://metadata.google.internal/computeMetadata/v1/instance/attributes/amux-box-ts-key || true)
if [ -n "$TS_KEY" ]; then
  command -v tailscale >/dev/null || curl -fsSL https://tailscale.com/install.sh | sh
  tailscale up --auth-key="$TS_KEY" --hostname="$(hostname)" --ssh && logger -t amux-box "verdict=box_tailscale_joined"
fi
cat > /usr/local/sbin/amux-box-idle <<'EOF'
#!/bin/bash
f=/run/amux-box-idle-since
busy() { [ -n "$(who)" ] || pgrep -f 'sshd: .*@|tailscale.*ssh' >/dev/null || awk '{exit !($1 > 0.3)}' /proc/loadavg; }
if busy; then rm -f $f; exit 0; fi
[ -f $f ] || date +%s > $f
if [ $(( $(date +%s) - $(cat $f) )) -ge $(( IDLE_MIN * 60 )) ]; then logger -t amux-box "verdict=box_idle_poweroff idle_min=$IDLE_MIN"; shutdown -h now; fi
EOF
sed -i "s/IDLE_MIN \* 60/$IDLE_MIN * 60/; s/idle_min=\$IDLE_MIN/idle_min=$IDLE_MIN/" /usr/local/sbin/amux-box-idle
chmod 755 /usr/local/sbin/amux-box-idle
echo '* * * * * root /usr/local/sbin/amux-box-idle' > /etc/cron.d/amux-box-idle
"""


def _env_file(path: Path) -> dict:
    out = {}
    try:
        for line in path.read_text().splitlines():
            m = re.match(r"\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=(.*)$", line)
            if m:
                out[m[1]] = m[2].strip().strip('"').strip("'")
    except OSError:
        pass
    return out


_SCOPE: dict = {}


def scope_env() -> dict:
    """The worker, group and global layers of amux's Scope tab, read from their files, in the
    server's order for AMUX_BOX_* (process first, then worker, group, global). A worker's process
    env is fixed when it starts, so a setting made in the Scope tab later reached `amux box` only
    after a restart: on 2026-12-14 mxp-presales could not start a box after AMUX_BOX_PROJECT was
    set for everyone. AMUX_BOX_SCOPE=0 reads the process env only."""
    if "v" in _SCOPE:
        return _SCOPE["v"]
    merged: dict = {}
    home = Path(os.environ.get("AMUX_HOME") or Path.home() / ".amux")
    me = os.environ.get("AMUX_SESSION", "").strip()
    if os.environ.get("AMUX_BOX_SCOPE", "1").strip() != "0" and me and "/" not in me:
        worker = _env_file(home / "sessions" / f"{me}.env")
        groups = [g.strip().lower() for g in worker.get("CC_TAGS", "").split(",") if g.strip()]
        merged.update(_env_file(home / "amux.env"))
        for g in reversed(groups):
            if "/" not in g and ".." not in g:
                merged.update(_env_file(home / "env" / f"{g}.env"))
        merged.update(worker)
    elif os.environ.get("AMUX_BOX_SCOPE", "1").strip() != "0":
        merged.update(_env_file(home / "amux.env"))
    _SCOPE["v"] = {k: v for k, v in merged.items() if k.startswith("AMUX_BOX_")}
    return _SCOPE["v"]


def env(name, default=""):
    v = os.environ.get(name, "").strip()
    if v:
        return v
    if name.startswith("AMUX_BOX_"):
        v = scope_env().get(name, "").strip()
        if v:
            return v
    return default.strip() if isinstance(default, str) else default


def box_dir() -> Path:
    d = Path(env("AMUX_BOX_DIR") or Path.home() / ".amux" / "boxes")
    d.mkdir(parents=True, exist_ok=True)
    return d


def say(msg):
    print(msg, flush=True)


def slug(s, n=40):
    return re.sub(r"[^a-z0-9-]+", "-", s.lower()).strip("-")[:n] or "unknown"


def parse_ttl(s: str) -> int:
    m = re.fullmatch(r"(\d+)\s*([mhd])", s.strip().lower())
    if not m:
        raise SystemExit(f"amux box: --ttl {s!r} is not like 90m, 4h or 1d")
    secs = int(m[1]) * {"m": 60, "h": 3600, "d": 86400}[m[2]]
    if not 600 <= secs <= 7 * 86400:
        raise SystemExit("amux box: --ttl must be between 10m and 7d")
    return secs


class Gcloud:
    """Every cloud call goes through here, so --dry-run and the tests see the exact commands."""

    def __init__(self, dry=False):
        self.dry = dry
        self.project = env("AMUX_BOX_PROJECT")
        self.zone = env("AMUX_BOX_ZONE", "us-east1-b")
        self.account = env("AMUX_BOX_ACCOUNT")

    def base(self):
        out = ["gcloud", "--quiet", f"--project={self.project}"]
        if self.account:
            out.append(f"--account={self.account}")
        return out

    def run(self, args, check=True, mutate=True):
        cmd = self.base() + args
        if self.dry and mutate:
            say("dry-run: " + shlex.join(cmd))
            return ""
        r = subprocess.run(cmd, capture_output=True, text=True)
        if check and r.returncode != 0:
            raise RuntimeError(f"{shlex.join(cmd[:6])}... failed: {r.stderr.strip()[-600:]}")
        return r.stdout if r.returncode == 0 else None

    def json(self, args):
        out = self.run(args + ["--format=json"], check=False, mutate=False)
        return json.loads(out) if out else None

    def token(self):
        return (self.run(["auth", "print-access-token"], mutate=False) or "").strip()


def machine_shape(g: Gcloud, machine: str):
    d = g.json(["compute", "machine-types", "describe", machine, f"--zone={g.zone}"])
    if not d:
        return None
    return d["guestCpus"], d["memoryMb"] / 1024


def price_table(g: Gcloud, region: str) -> dict:
    """{description: usd per unit} for this region's Compute SKUs, cached a day."""
    cache = box_dir() / f"prices-{region}.json"
    if cache.exists() and time.time() - cache.stat().st_mtime < PRICE_TTL_S:
        return json.loads(cache.read_text())
    tok, out, page = g.token(), {}, ""
    while True:
        q = {"pageSize": 5000, "currencyCode": "USD"}
        if page:
            q["pageToken"] = page
        u = f"https://cloudbilling.googleapis.com/v1/services/{COMPUTE_SERVICE}/skus?" + urllib.parse.urlencode(q)
        d = json.load(urllib.request.urlopen(urllib.request.Request(u, headers={"Authorization": "Bearer " + tok}), timeout=60))
        for s in d.get("skus", []):
            info = s.get("pricingInfo") or [{}]
            rates = info[0].get("pricingExpression", {}).get("tieredRates") or []
            if region in s.get("serviceRegions", []) and rates:
                r = rates[-1]["unitPrice"]
                out[s["description"]] = int(r.get("units") or 0) + r.get("nanos", 0) / 1e9
        page = d.get("nextPageToken")
        if not page:
            break
    cache.write_text(json.dumps(out))
    return out


def quote(g: Gcloud, machine: str, spot: bool, disk_gb: int) -> dict:
    """USD an hour from the live catalog, or measured=false with the reason."""
    region = g.zone.rsplit("-", 1)[0]
    fam = machine.split("-", 1)[0]
    shape = machine_shape(g, machine)
    if not shape:
        return {"measured": False, "why_unmeasured": f"machine type {machine} not found in {g.zone}"}
    if fam not in FAMILY_SKU:
        return {"measured": False, "why_unmeasured": f"no catalog mapping for machine family {fam}", "vcpus": shape[0], "ram_gb": shape[1]}
    try:
        prices = price_table(g, region)
    except Exception as e:  # noqa: BLE001 - any catalog failure is reported, never priced as zero
        return {"measured": False, "why_unmeasured": f"price catalog unreadable: {e}"}
    pre = "Spot Preemptible " if spot else ""
    name = FAMILY_SKU[fam]
    # The table holds only this region's SKUs. Most families are named "running
    # in Americas", G4 by its region ("running in South Carolina"), so match the
    # name up to "running in".
    def sku(prefix: str):
        hits = sorted(v for k, v in prices.items() if k.startswith(prefix))
        return hits[0] if hits else None
    core = sku(f"{pre}{name} Instance Core running in ")
    ram = sku(f"{pre}{name} Instance Ram running in ")
    disk = sku("Hyperdisk Balanced Capacity in ") if disk_type(machine) == "hyperdisk-balanced" else prices.get("Balanced PD Capacity")
    if core is None or ram is None or disk is None:
        return {"measured": False, "why_unmeasured": f"catalog has no {pre}{name} core/ram or disk SKU in {region}"}
    vcpus, ram_gb = shape
    usd_h = vcpus * core + ram_gb * ram + disk_gb * disk / HOURS_PER_MONTH
    return {"measured": True, "usd_hour": round(usd_h, 4), "vcpus": vcpus, "ram_gb": ram_gb,
            "source": f"Cloud Billing catalog, {region}, {'spot' if spot else 'on-demand'}"}


def state_path(box_id):
    return box_dir() / f"{box_id}.json"


def load(box_id) -> dict:
    p = state_path(box_id)
    if not p.exists():
        raise SystemExit(f"amux box: no box {box_id} (amux box ls)")
    return json.loads(p.read_text())


def save(st):
    p = state_path(st["id"])
    tmp = p.with_suffix(".tmp")
    tmp.write_text(json.dumps(st, indent=1))
    os.replace(tmp, p)


def parse_grant(s: str):
    kind, _, rest = s.partition(":")
    if kind == "role" and rest:
        return {"kind": "role", "role": rest if rest.startswith("roles/") else "roles/" + rest}
    target, _, mode = rest.rpartition(":")
    if kind == "bucket" and target and mode in ("read", "write"):
        return {"kind": "bucket", "bucket": target, "role": "roles/storage.objectViewer" if mode == "read" else "roles/storage.objectAdmin"}
    if kind == "registry" and "/" in target and mode in ("read", "push"):
        loc, repo = target.split("/", 1)
        return {"kind": "registry", "location": loc, "repo": repo,
                "role": "roles/artifactregistry.reader" if mode == "read" else "roles/artifactregistry.writer"}
    raise SystemExit(f"amux box: --grant {s!r} is not bucket:<name>:read|write, registry:<location>/<repo>:read|push or role:<role>")


def grant_args(gr, member, verb, project):
    if gr["kind"] == "bucket":
        return ["storage", "buckets", f"{verb}-iam-policy-binding", f"gs://{gr['bucket']}", f"--member={member}", f"--role={gr['role']}"]
    if gr["kind"] == "registry":
        return ["artifacts", "repositories", f"{verb}-iam-policy-binding", gr["repo"], f"--location={gr['location']}",
                f"--member={member}", f"--role={gr['role']}"]
    return ["projects", f"{verb}-iam-policy-binding", project, f"--member={member}", f"--role={gr['role']}",
            "--condition=None"]


def tailscale_key(ttl_s: int, name: str):
    cid, sec = env("AMUX_BOX_TAILSCALE_CLIENT_ID"), env("AMUX_BOX_TAILSCALE_CLIENT_SECRET")
    if not (cid and sec):
        return None
    tag = env("AMUX_BOX_TAILSCALE_TAG", "tag:amux-box")
    tok = json.load(urllib.request.urlopen(urllib.request.Request(
        "https://api.tailscale.com/api/v2/oauth/token",
        data=urllib.parse.urlencode({"client_id": cid, "client_secret": sec}).encode()), timeout=20))["access_token"]
    body = {"capabilities": {"devices": {"create": {"reusable": False, "ephemeral": True, "preauthorized": True, "tags": [tag]}}},
            "expirySeconds": min(ttl_s, 90 * 86400), "description": name[:50]}
    req = urllib.request.Request("https://api.tailscale.com/api/v2/tailnet/-/keys", data=json.dumps(body).encode(),
                                 headers={"Authorization": "Bearer " + tok, "Content-Type": "application/json"})
    return json.load(urllib.request.urlopen(req, timeout=20))["key"]


def amux_api(method, path, body=None):
    """An amux API call made by the CLI that ran us (`amux box _api`), so it carries that
    caller's identity. Returns (status, body text)."""
    cli = env("AMUX_BOX_CLI") or "amux"
    r = subprocess.run([cli, "box", "_api", method, path], input=json.dumps(body) if body is not None else "",
                       capture_output=True, text=True, timeout=60)
    text, _, code = r.stdout.rpartition("\n")
    return (int(code) if code.strip().isdigit() else 0), text


def cmd_quote(a):
    g = Gcloud()
    if not g.project:
        raise SystemExit("amux box: set AMUX_BOX_PROJECT")
    machine = SIZES.get(a.size, a.size)
    q = quote(g, machine, not a.standard, int(env("AMUX_BOX_DISK_GB", "50")))
    if q.get("measured"):
        q["usd_for_ttl"] = round(q["usd_hour"] * parse_ttl(a.ttl) / 3600, 2)
    say(json.dumps({"machine": machine, **q}))


def cmd_up(a):
    g = Gcloud(dry=a.dry_run)
    if not g.project:
        raise SystemExit("amux box: set AMUX_BOX_PROJECT (server.env or the Scope tab)")
    owner = slug(a.owner or env("AMUX_SESSION"), 50)
    if owner == "unknown":
        raise SystemExit("amux box: no owner (run it from a worker, or pass --owner)")
    ttl = parse_ttl(a.ttl)
    machine = SIZES.get(a.size, a.size)
    spot = not a.standard
    disk_gb = int(env("AMUX_BOX_DISK_GB", "50"))
    grants = [parse_grant(s) for s in a.grant]
    check = a.check if a.check is not None else env("AMUX_GOAL_CHECK")
    q = quote(g, machine, spot, disk_gb)
    usd_day = round(q["usd_hour"] * 24, 2) if q.get("measured") else None
    # The cap check runs before anything exists, so a refusal leaves nothing to clean up.
    cap = env("AMUX_BOX_CAP_CHECK")
    if cap:
        r = subprocess.run(["bash", "-c", cap], capture_output=True, text=True, timeout=120,
                           env={**scope_env(), **os.environ, "AMUX_BOX_OWNER": owner, "AMUX_BOX_USD_DAY": str(usd_day or "")})
        if r.returncode != 0:
            say(f"verdict=box_refused_over_cap owner={owner} exit={r.returncode}")
            say((r.stdout + r.stderr).strip()[-800:])
            return 3
        say(f"verdict=box_cap_ok owner={owner}")
    else:
        say("verdict=box_cap_unchecked (AMUX_BOX_CAP_CHECK is not set)")

    box_id = f"box-{slug(owner, 30)}-{secrets.token_hex(3)}"
    sa_name = f"amux-{box_id[-6:]}-{secrets.token_hex(2)}"
    sa = f"{sa_name}@{g.project}.iam.gserviceaccount.com"
    # A PROJECT THAT RESERVES ACCOUNT CREATION (mixpeek's deny policy
    # substrate-writes-reconcile-only, 12-09): AMUX_BOX_SERVICE_ACCOUNT names an
    # account made ahead of time on the sanctioned path. The box runs as it,
    # leaves it in place at teardown, and one box holds it at a time, so one
    # box's teardown never removes a grant a sibling still uses.
    fixed = env("AMUX_BOX_SERVICE_ACCOUNT").strip()
    if fixed:
        held = [x["id"] for x in (json.loads(p.read_text()) for p in box_dir().glob("box-*.json"))
                if x.get("service_account") == fixed and x.get("state") not in ("deleted", "failed")]
        if held:
            say(f"verdict=box_refused_account_held account={fixed} held_by={','.join(held)}")
            return 4
        sa = fixed
        say(f"verdict=box_fixed_account account={fixed}")
    now = int(time.time())
    end = dt.datetime.fromtimestamp(now + ttl, dt.timezone.utc).date().isoformat()
    labels = {"owner": owner, "amux-box": box_id, "end-date": end}
    if usd_day is not None:
        labels["cost-per-day-usd-cents"] = str(max(1, round(usd_day * 100)))
    for kv in filter(None, env("AMUX_BOX_LABELS").split(",")):
        k, _, v = kv.partition("=")
        labels[slug(k, 63)] = slug(v, 63)
    st = {"id": box_id, "owner": owner, "goal": a.goal, "check": check or "", "cwd": os.getcwd(),
          "project": g.project, "zone": g.zone, "account": g.account, "machine": machine, "spot": spot,
          "disk_gb": disk_gb, "ttl_s": ttl, "created": now, "expires": now + ttl, "service_account": sa,
          "grants": grants, "labels": labels, "quote": q, "state": "creating", "transport": "iap",
          "fixed_account": bool(fixed), "bare": bool(a.bare)}
    if not a.dry_run:
        save(st)
    try:
        if not fixed:
            g.run(["iam", "service-accounts", "create", sa_name, f"--display-name=amux box {box_id}",
                   f"--description=goal: {a.goal[:200]}"])
        for gr in grants:
            g.run(grant_args(gr, f"serviceAccount:{sa}", "add", g.project))
        ts = None if a.dry_run else tailscale_key(ttl, box_id)
        st["transport"] = "tailscale" if ts else "iap"
        script = box_dir() / f"{box_id}.startup.sh"
        script.write_text(STARTUP)
        meta = {"enable-oslogin": "TRUE", "block-project-ssh-keys": "TRUE",
                "amux-box-idle-min": env("AMUX_BOX_IDLE_MIN", "30")}
        goal_file = box_dir() / f"{box_id}.goal.txt"
        goal_file.write_text(a.goal)
        if ts:
            meta["amux-box-ts-key"] = ts
        rm_tags = ",".join(t.strip() for t in env("AMUX_BOX_RM_TAGS").split(",") if t.strip())
        create = ["compute", "instances", "create", box_id, f"--zone={g.zone}", f"--machine-type={machine}", "--no-address",
                  f"--network={env('AMUX_BOX_NETWORK', 'default')}", f"--tags={env('AMUX_BOX_TAG', 'amux-box')}",
                  "--labels=" + ",".join(f"{k}={v}" for k, v in labels.items()),
                  f"--service-account={sa}", "--scopes=cloud-platform",
                  "--metadata=" + ",".join(f"{k}={v}" for k, v in meta.items()),
                  f"--metadata-from-file=startup-script={script},amux-box-goal={goal_file}",
                  f"--provisioning-model={'SPOT' if spot else 'STANDARD'}", "--instance-termination-action=DELETE",
                  f"--max-run-duration={ttl}s", f"--boot-disk-size={disk_gb}GB", f"--boot-disk-type={disk_type(machine)}",
                  *(["--maintenance-policy=TERMINATE"] if is_gpu(machine) else []),
                  # Resource-manager tags (security, 12-09): an IAM condition or deny
                  # exception can match a tag; it cannot match a label.
                  *([f"--resource-manager-tags={rm_tags}"] if rm_tags else []),
                  "--shielded-secure-boot"]
        if env("AMUX_BOX_SUBNET"):
            create.append(f"--subnet={env('AMUX_BOX_SUBNET')}")
        if env("AMUX_BOX_SNAPSHOT"):
            create.append(f"--source-snapshot={env('AMUX_BOX_SNAPSHOT')}")
        else:
            # A GPU machine boots the GPU image; otherwise a host box runs cloud/desktop/bootstrap.sh,
            # written and tested for Ubuntu 24.04 (its packages, nodesource and docker.io), and a
            # bare box keeps the smaller Debian image.
            default_image = (env("AMUX_BOX_GPU_IMAGE", GPU_IMAGE) if is_gpu(machine)
                             else "projects/debian-cloud/global/images/family/debian-12" if a.bare
                             else "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64")
            create.append(f"--image={env('AMUX_BOX_IMAGE', default_image)}")
        g.run(create)
    except Exception as e:  # noqa: BLE001 - whatever failed, undo what was made and say what
        say(f"WARN verdict=box_create_failed id={box_id} error={e}")
        if not a.dry_run:
            st["state"] = "failed"
            save(st)
            teardown(st, "create_failed")
        return 1
    if a.dry_run:
        say("dry-run: " + ("a bare box: no host provisioning" if a.bare else
                           "then provision over ssh: bootstrap.sh in box mode, this server's configuration, "
                           f"{len(local_claude_pairs())} Claude account sign-in(s)"))
        return 0
    st["state"] = "running"
    every = env("AMUX_BOX_REAP_EVERY", "every 5m")
    every = every if every.startswith("every ") else "every " + every
    me = Path(__file__).resolve()
    code, body = amux_api("POST", "/api/schedules", {
        "title": f"amux box reaper: {box_id}", "session": owner, "kind": "shell",
        "command": f"python3 {shlex.quote(str(me))} reap {box_id}", "schedule_expr": every,
        "until": dt.datetime.fromtimestamp(now + ttl + 3600, dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")})
    if 200 <= code < 300:
        st["reaper"] = json.loads(body).get("id")
        say(f"verdict=box_reaper_scheduled schedule={st['reaper']} {every}")
    else:
        say(f"WARN verdict=box_reaper_unscheduled http={code}: the TTL still ends the box at {end}; "
            f"run `amux box down {box_id}` when done. {body[:200]}")
    save(st)
    hours = ttl / 3600
    cost = f"{q['usd_hour']:.3f} USD/h, at most {q['usd_hour'] * hours:.2f} USD for {hours:g} h" if q.get("measured") \
        else f"price unmeasured ({q.get('why_unmeasured')})"
    say(f"verdict=box_up id={box_id} owner={owner} machine={machine} {'spot' if spot else 'standard'} ttl={hours:g}h")
    say(f"cost: {cost}")
    say(f"connect: amux box ssh {box_id}" + ("   (Tailscale)" if ts else "   (IAP tunnel, OS Login)"))
    say(f"ends: TTL at {dt.datetime.fromtimestamp(now + ttl, dt.timezone.utc):%Y-%m-%d %H:%MZ}"
        + (", or when its check passes" if check else "") + f", or after {env('AMUX_BOX_IDLE_MIN', '30')} min idle")
    if a.bare:
        say("host: bare (no amux, no CLIs, no configuration); `amux box provision` makes it a host later")
        return 0
    return 0 if provision(g, st, a) else 5


def instance(g, st):
    return g.json(["compute", "instances", "describe", st["id"], f"--zone={st['zone']}"])


def cmd_reap(a):
    st = load(a.id)
    if st.get("state") in ("deleted", "failed"):
        say(f"verdict=box_already_gone id={st['id']}")
        return 0
    g = Gcloud()
    g.project, g.zone, g.account = st["project"], st["zone"], st.get("account", "")
    inst = instance(g, st)
    now = int(time.time())
    st["last_seen"] = {"at": now, "status": inst.get("status") if inst else "GONE"}
    save(st)
    why = None
    if inst is None:
        why = "ttl" if now >= st["expires"] - 60 else "preempted_or_deleted"
    elif inst.get("status") in ("TERMINATED", "STOPPED", "SUSPENDED"):
        why = "idle"
    elif st.get("check"):
        r = subprocess.run(["bash", "-c", st["check"]], cwd=st.get("cwd") or None, capture_output=True, text=True, timeout=540)
        st["last_check"] = {"at": now, "exit": r.returncode, "out": (r.stdout + r.stderr).strip()[-300:]}
        save(st)
        if r.returncode == 0:
            why = "goal_met"
    if not why:
        say(f"verdict=box_alive id={st['id']} status={inst.get('status')} left_min={(st['expires'] - now) // 60}")
        return 0
    return 0 if teardown(st, why, inst) else 1


def cmd_down(a):
    st = load(a.id)
    g = Gcloud()
    g.project, g.zone, g.account = st["project"], st["zone"], st.get("account", "")
    return 0 if teardown(st, a.why or "down", instance(g, st)) else 1


def teardown(st, why, inst=None) -> bool:
    g = Gcloud()
    g.project, g.zone, g.account = st["project"], st["zone"], st.get("account", "")
    errors = []
    started = st["created"]
    if inst and inst.get("lastStartTimestamp"):
        started = int(dt.datetime.fromisoformat(inst["lastStartTimestamp"]).timestamp())
    stopped = int(time.time())
    if inst and inst.get("status") == "TERMINATED" and inst.get("lastStopTimestamp"):
        stopped = int(dt.datetime.fromisoformat(inst["lastStopTimestamp"]).timestamp())
    elif inst is None and why == "ttl":
        stopped = min(stopped, st["expires"])
    if inst is not None:
        try:
            g.run(["compute", "instances", "delete", st["id"], f"--zone={st['zone']}"])
        except RuntimeError as e:
            errors.append(f"instance: {e}")
    member = f"serviceAccount:{st['service_account']}"
    for gr in st.get("grants", []):
        try:
            g.run(grant_args(gr, member, "remove", st["project"]))
        except RuntimeError as e:
            errors.append(f"grant {gr}: {e}")
    try:
        if not st.get("fixed_account"):
            g.run(["iam", "service-accounts", "delete", st["service_account"]])
    except RuntimeError as e:
        if "NOT_FOUND" not in str(e) and "does not exist" not in str(e):
            errors.append(f"service account: {e}")
    if st.get("reaper"):
        code, _ = amux_api("DELETE", f"/api/schedules/{st['reaper']}")
        if not 200 <= code < 300:
            errors.append(f"reaper schedule {st['reaper']}: http {code}")
    hours = max(0.0, (stopped - started) / 3600)
    q = st.get("quote") or {}
    usd = round(hours * q["usd_hour"], 2) if q.get("measured") else None
    receipt = {"id": st["id"], "owner": st["owner"], "goal": st["goal"], "why": why, "machine": st["machine"],
               "spot": st["spot"], "hours": round(hours, 2), "usd": usd, "usd_hour": q.get("usd_hour"),
               "price_source": q.get("source") or q.get("why_unmeasured"), "measured": bool(q.get("measured")),
               "started": started, "ended": stopped, "cleanup_errors": errors,
               "host": "bare" if st.get("bare") else {
                   "provisioned": (st.get("provision") or {}).get("ok"),
                   "failed_steps": (st.get("provision") or {}).get("failed", []),
                   "steps": {k: v.get("detail") for k, v in ((st.get("provision") or {}).get("steps") or {}).items()
                             if not v.get("ok")}}}
    with open(box_dir() / "receipts.jsonl", "a") as f:
        f.write(json.dumps(receipt) + "\n")
    st["state"], st["receipt"] = ("deleted" if not errors else "cleanup_incomplete"), receipt
    save(st)
    money = f"{usd:.2f} USD" if usd is not None else "USD unmeasured"
    line = f"amux box receipt: {st['id']} ended ({why}) after {hours:.2f} h, {money}, {st['machine']} {'spot' if st['spot'] else 'standard'}."
    if errors:
        line += f" Cleanup left {len(errors)} item(s): " + "; ".join(errors)[:400]
    if receipt["host"] != "bare" and receipt["host"]["failed_steps"]:
        line += f" Host provisioning failed at: {', '.join(receipt['host']['failed_steps'])}."
    say(("WARN verdict=box_cleanup_incomplete " if errors else "verdict=box_deleted ") + json.dumps(receipt))
    if st["owner"] != slug(env("AMUX_SESSION"), 50):
        r = subprocess.run(["amux", "send", st["owner"], "--stdin"], input=line, capture_output=True, text=True)
        if r.returncode != 0:
            say(f"WARN verdict=box_receipt_unsent owner={st['owner']}: {(r.stdout + r.stderr).strip()[-200:]}")
    say(line)
    return not errors


VERIFY_ON_BOX = (
    "test -x /usr/local/sbin/amux-box-idle && test -f /etc/cron.d/amux-box-idle && echo idle_watchdog=ok; "
    "curl -s -m 2 -H 'Metadata-Flavor: Google' "
    "http://metadata.google.internal/computeMetadata/v1/instance/network-interfaces/0/access-configs/ "
    "| grep -q . && echo external_ip=present || echo external_ip=none; "
    "test -z \"$(ls /home/*/.ssh/authorized_keys 2>/dev/null | xargs -r cat 2>/dev/null | grep -v google)\" && echo static_keys=none"
)


def cmd_verify(a):
    """Read the live box and check each promise: private, expiring, OS Login, its own narrow
    account, the idle watchdog. One JSON line with --json; a check that could not run says so."""
    st = load(a.id)
    g = Gcloud()
    g.project, g.zone, g.account = st["project"], st["zone"], st.get("account", "")
    checks = []

    def check(name, ok, detail=""):
        checks.append({"name": name, "ok": ok, "detail": detail})

    inst = instance(g, st)
    if inst is None:
        check("instance exists", False, "not found: it ended or was never made")
    else:
        sched = inst.get("scheduling", {})
        nics = inst.get("networkInterfaces", [])
        meta = {i["key"]: i.get("value", "") for i in inst.get("metadata", {}).get("items", [])}
        sas = [x.get("email") for x in inst.get("serviceAccounts", [])]
        check("running", inst.get("status") == "RUNNING", inst.get("status", ""))
        check("no public IP", not any(n.get("accessConfigs") for n in nics),
              ",".join(c.get("natIP", "?") for n in nics for c in n.get("accessConfigs", [])) or "none")
        mrd = int((sched.get("maxRunDuration") or {}).get("seconds") or 0)
        check("cloud ends it at the TTL", mrd == st["ttl_s"] and sched.get("instanceTerminationAction") == "DELETE",
              f"max-run-duration={mrd}s action={sched.get('instanceTerminationAction')}")
        check("spot" if st["spot"] else "on-demand",
              sched.get("provisioningModel") == ("SPOT" if st["spot"] else "STANDARD"), sched.get("provisioningModel", ""))
        check("OS Login, no project SSH keys", meta.get("enable-oslogin") == "TRUE" and meta.get("block-project-ssh-keys") == "TRUE",
              f"enable-oslogin={meta.get('enable-oslogin')} block-project-ssh-keys={meta.get('block-project-ssh-keys')}")
        check("its own service account", sas == [st["service_account"]], ",".join(filter(None, sas)))
        check("owner and cost labels", all(k in inst.get("labels", {}) for k in ("owner", "end-date", "amux-box")),
              ",".join(f"{k}={v}" for k, v in sorted(inst.get("labels", {}).items())))
        tags = sorted((inst.get("tags") or {}).get("items") or [])
        check("only the box's network tag", tags == [env("AMUX_BOX_TAG", "amux-box")], ",".join(tags) or "none")
        check("firewall: only IAP reaches tcp:22", *firewall_check(g, inst))
    member = f"serviceAccount:{st['service_account']}"
    for gr in st.get("grants", []):
        if gr["kind"] == "bucket":
            pol = g.json(["storage", "buckets", "get-iam-policy", f"gs://{gr['bucket']}"])
            label = f"grant {gr['role']} on gs://{gr['bucket']}"
        elif gr["kind"] == "registry":
            pol = g.json(["artifacts", "repositories", "get-iam-policy", gr["repo"], f"--location={gr['location']}"])
            label = f"grant {gr['role']} on {gr['location']}/{gr['repo']}"
        else:
            pol = g.json(["projects", "get-iam-policy", st["project"]])
            label = f"grant {gr['role']} on the project"
        if pol is None:
            check(label, False, "policy unreadable")
        else:
            check(label, any(b.get("role") == gr["role"] and member in b.get("members", []) for b in pol.get("bindings", [])))
    host = not st.get("bare", True)   # a box made before hosts existed has no "bare" field: it is bare
    providers = {"measured": False, "why_unmeasured": "a bare box has no amux host" if not host else "not checked"}
    if inst is not None and inst.get("status") == "RUNNING" and not a.no_ssh:
        # A host box gets the host report in the same session, on stdin (one IAP round trip).
        if host:
            rc, out, err = on_box(g, st, "bash -s", stdin=VERIFY_ON_BOX + "\n" + VERIFY_HOST, timeout=180)
        else:
            rc, out, err = on_box(g, st, VERIFY_ON_BOX, timeout=120)
        check(f"reachable over {st.get('transport', 'iap')}", rc == 0, (err.strip()[-200:] if rc else "ok"))
        if rc == 0:
            check("idle watchdog installed", "idle_watchdog=ok" in out)
            check("the box sees no public IP", "external_ip=none" in out)
            check("no static SSH keys on the box", "static_keys=none" in out)
            if host:
                providers = host_checks(out, st, check)
        elif host:
            providers = {"measured": False, "why_unmeasured": f"ssh failed: {err.strip()[-200:]}"}
    elif host:
        providers = {"measured": False, "why_unmeasured": "--no-ssh" if a.no_ssh else "the box is not running"}
    if host and st.get("provision"):
        failed = st["provision"].get("failed") or []
        check("host provisioning completed", not failed, ("failed: " + ",".join(failed)) if failed else
              ",".join(st["provision"].get("steps", {})))
    ok = bool(checks) and all(c["ok"] for c in checks)
    res = {"id": st["id"], "ok": ok, "measured": True, "n_considered": len(checks), "checks": checks,
           "host": host, "providers": providers, "at": int(time.time())}
    st["last_verify"] = res
    save(st)
    if a.json:
        say(json.dumps(res))
    else:
        for c in checks:
            say(f"{'PASS' if c['ok'] else 'FAIL'}  {c['name']}" + (f"  ({c['detail']})" if c["detail"] else ""))
        say(f"verdict=box_verified id={st['id']} ok={ok} checks={len(checks)}")
    return 0 if ok else 1


# ── Host provisioning: the box becomes this amux, without the workers ─────────────────────────
#
# What is copied is an explicit list. Anything not named below stays on this Mac.
#
# Copied (CONFIG_FILES, paths under the user's home):
#   .amux/amux.env           global scope layer (Scope tab, global), filtered by CONFIG_DENY
#   .amux/env/*.env          group scope layers, filtered by CONFIG_DENY
#   .amux/skills/**          skills the server seeds into workers
#   .claude/CLAUDE.md        Claude Code's global instructions
#   .claude/commands/**      Claude Code slash commands
#   .claude/skills/**        Claude Code skills
#   .claude/agents/**        Claude Code subagents
#   .gemini/settings.json    Gemini CLI settings (auth type, model); no credential in it
#   .gemini/GEMINI.md        Gemini CLI's global instructions
#   .codex/config.toml       only the CODEX_KEYS lines; the rest names paths and hooks on this Mac
# Plus server.env (filtered by CONFIG_DENY, merged into the box's own) and PREFS_ALLOW.
#
# Not copied, on purpose:
#   .amux/sessions/*.env     worker env files: the box starts with no workers
#   .amux/amux.db*, board.db the board, messages, history and schedules (a copied schedule
#                            would fire on the box as well as here)
#   .amux/rules, memory      per-worker rules and memories, written for workers that are not there
#   .amux/logs, uploads, browser profiles, gmail-tokens, gcal-token.json: this host's records
#                            and sessions
#   .claude/settings.json    its hooks name scripts on this Mac; bootstrap writes the box's own
#   .codex/auth.json, .grok, .claude credentials: OAuth sessions whose refresh tokens rotate on
#                            use, so a copy can sign this Mac out. The box signs in on its own
#                            (Claude: claude-accounts.sh; codex: OPENAI_API_KEY when set here).
CONFIG_FILES = [".amux/amux.env", ".amux/env", ".amux/skills", ".claude/CLAUDE.md", ".claude/commands",
                ".claude/skills", ".claude/agents", ".gemini/settings.json", ".gemini/GEMINI.md"]
CONFIG_SKIP_DIRS = {"node_modules", ".git", "__pycache__", ".venv", "venv"}
CONFIG_FILE_MAX = 2 * 1024 * 1024
CONFIG_TOTAL_MAX = 64 * 1024 * 1024
CODEX_KEYS = ("model", "model_reasoning_effort", "model_provider", "personality", "service_tier")

# server.env and scope-file keys that stay here, each with the reason. A key is copied unless it
# is named here, matches a pattern here, or its value is a path on this Mac. `--include-key` (or
# AMUX_BOX_CONFIG_INCLUDE) copies a denied key anyway.
CONFIG_DENY = {
    "AMUX_PUBLIC_URL": "this Mac's address: links made on the box would point here",
    "AMUX_OAUTH_ORIGIN": "this Mac's address for connector sign-in callbacks",
    "AMUX_APPS_URL": "this Mac's apps origin",
    "AMUX_RS_BIND": "the box binds 127.0.0.1 itself",
    "AMUX_RS_PORT": "the box serves on 8824",
    "AMUX_AUTH_TOKEN": "the box's server sets its own",
    "AMUX_REPO_DIR": "a checkout on this Mac",
    "DOCKER_CONTEXT": "a Docker context on this Mac",
    "AMUX_IOS_WEBDRIVER_PORT": "a device attached to this Mac",
    "AMUX_TUNNEL_TOKEN": "this Mac's tunnel: the box would take over its public name",
    "AMUX_TUNNEL_MCP": "this Mac's tunnel",
    "AMUX_OWNER_PHONE": "urgent owner alerts are sent from this Mac only",
    "AMUX_URGENT_SMS": "urgent owner alerts are sent from this Mac only",
    "AMUX_URGENT_PUSH": "urgent owner alerts are sent from this Mac only",
    "AMUX_CLOUD_WORKER_TOKEN": "this Mac's identity to amux Cloud",
    "AMUX_CLOUD_OBS_TOKEN": "this Mac's identity to amux Cloud",
    "AMUX_CLOUD_CF_TOKEN": "this Mac's identity to amux Cloud",
    "AMUX_S3_KEY": "the calendar feed has one writer (this Mac)",
    "AMUX_S3_BUCKET": "the calendar feed has one writer (this Mac)",
    "AMUX_S3_REGION": "the calendar feed has one writer (this Mac)",
    "AMUX_GCAL_ID": "calendar sync runs on this Mac only",
    "AMUX_TRUST_TAILNET_OWNER": "trusts this Mac's tailnet",
    "CLAUDE_CODE_OAUTH_TOKEN": "a fixed token pins every worker to one account; rotation owns the box's login",
}
CONFIG_DENY_PATTERNS = [
    (r"^AMUX_VAPID_", "web push identity of this Mac"),
    (r"REFRESH_TOKEN", "an OAuth session whose refresh token can rotate on use; a second holder can sign this Mac out"),
    (r"^(X|LINKEDIN)_ACCESS_TOKEN", "an OAuth session held by this Mac's social connectors"),
    (r"TOKEN_EXPIRES_AT", "bookkeeping for an OAuth session that stays here"),
    (r"(^|_)LIVE_SECRET", "a production money key stays on this Mac"),
    (r"VAULT", "keys of the amux store stay with it"),
    (r"GMAIL|^AMUX_EMAIL_", "email sending belongs to this Mac's connected inboxes"),
    (r"^WEXUS_AMUX_.*_PASS$", "passwords for another amux host's users"),
]
# Prefs are mostly state (nudge markers, dedupe fingerprints, window layouts). These are settings.
PREFS_ALLOW = ("helper_model", "auto_compact_enabled", "auto_compact_threshold", "rate_limit_action",
               "resume_mode_action", "yolo_default", "outcome_defaults", "ui_theme", "hotkeys",
               "tabs_display", "tabs_icons_only", "dictation_settings", "board_autotask",
               "auto_resume_summary", "peek_tab_layout", "ui_chips", "offline_cache_cap")
PROVIDERS = ("claude", "codex", "gemini", "grok")


def local_home() -> Path:
    return Path(env("AMUX_BOX_LOCAL_HOME") or Path.home())


def repo_dir() -> Path:
    for cand in (env("AMUX_BOX_REPO"), str(Path(__file__).resolve().parents[1]), env("AMUX_REPO_DIR"),
                 str(Path.home() / "Dev" / "amux")):
        if cand and (Path(cand) / "cloud" / "desktop" / "bootstrap.sh").exists():
            return Path(cand)
    raise RuntimeError("cloud/desktop/bootstrap.sh not found (set AMUX_BOX_REPO to an amux checkout)")


def repo_bytes(rel: str) -> bytes:
    """Committed bytes from origin/main when the checkout has them (a shared checkout's worktree can
    hold a peer's draft), else the file on disk."""
    root = repo_dir()
    r = subprocess.run(["git", "-C", str(root), "show", f"origin/main:{rel}"], capture_output=True)
    if r.returncode == 0 and r.stdout and not env("AMUX_BOX_REPO_WORKTREE"):
        return r.stdout
    return (root / rel).read_bytes()


ENV_LINE = re.compile(r"\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=(.*)$")


def parse_env_text(text: str):
    """[(key or None, raw line, value)] for a KEY=value file."""
    out = []
    for line in text.splitlines():
        m = ENV_LINE.match(line)
        out.append((m[1] if m else None, line, (m[2].strip().strip('"').strip("'") if m else "")))
    return out


def deny_reason(key: str, value: str, include: set):
    if key in include:
        return None
    if key in CONFIG_DENY:
        return CONFIG_DENY[key]
    for pat, why in CONFIG_DENY_PATTERNS:
        if re.search(pat, key):
            return why
    if value.startswith(("/Users/", "~/", str(local_home()) + "/")):
        return "a path on this Mac"
    return None


def filter_env_text(text: str, include: set, denied: dict, where: str) -> str:
    keep = []
    for key, line, value in parse_env_text(text):
        why = deny_reason(key, value, include) if key else None
        if why:
            denied.setdefault(key, f"{why} ({where})")
            continue
        keep.append(line)
    return "\n".join(keep) + "\n"


def collect_config(include: set) -> dict:
    """What the box gets from this server: {tar, server_env, prefs, denied, files, skipped}. Values
    stay in this process and leave it only on the SSH session's stdin."""
    home = local_home()
    denied, skipped = {}, []
    server_env = {}
    se = home / ".amux" / "server.env"
    if se.exists():
        for key, _, value in parse_env_text(se.read_text(errors="replace")):
            if key and value:
                why = deny_reason(key, value, include)
                if why:
                    denied.setdefault(key, f"{why} (server.env)")
                else:
                    server_env[key] = value
    buf, total, nfiles, made = io.BytesIO(), 0, 0, set()
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        def add_dir(rel):
            if rel in made:
                return
            made.add(rel)
            ti = tarfile.TarInfo(rel)
            ti.type, ti.mode, ti.mtime = tarfile.DIRTYPE, 0o700, int(time.time())
            tar.addfile(ti)

        def add_bytes(rel, data):
            for parent in reversed(Path(rel).parents[:-1]):
                add_dir(str(parent))
            ti = tarfile.TarInfo(rel)
            ti.size, ti.mode, ti.mtime = len(data), 0o600, int(time.time())
            tar.addfile(ti, io.BytesIO(data))

        for rel in CONFIG_FILES:
            src = home / rel
            paths = []
            if src.is_file():
                paths = [src]
            elif src.is_dir():
                for root, dirs, files in os.walk(src, followlinks=True):
                    dirs[:] = sorted(d for d in dirs if d not in CONFIG_SKIP_DIRS)
                    paths += [Path(root) / f for f in sorted(files)]
            for path in paths:
                if not path.is_file():
                    continue
                r = str(path.relative_to(home))
                size = path.stat().st_size
                if size > CONFIG_FILE_MAX or total + size > CONFIG_TOTAL_MAX:
                    skipped.append(f"{r} ({size} bytes)")
                    continue
                data = path.read_bytes()
                if r == ".amux/amux.env" or r.startswith(".amux/env/"):
                    data = filter_env_text(data.decode(errors="replace"), include, denied, r).encode()
                add_bytes(r, data)
                total += len(data)
                nfiles += 1
        cx = home / ".codex" / "config.toml"
        if cx.exists():
            lines = []
            for line in cx.read_text(errors="replace").splitlines():
                if line.lstrip().startswith("["):
                    break   # top-level keys only; the tables name projects and hooks on this Mac
                if re.match(rf"\s*({'|'.join(CODEX_KEYS)})\s*=", line):
                    lines.append(line)
            if lines:
                add_bytes(".codex/config.toml", ("\n".join(lines) + "\n").encode())
                nfiles += 1
    prefs = {}
    code, body = amux_api("GET", "/api/prefs")
    if 200 <= code < 300:
        try:
            allp = json.loads(body or "{}")
            prefs = {k: allp[k] for k in PREFS_ALLOW if allp.get(k) is not None}
        except ValueError:
            code = 0
    return {"tar": buf.getvalue(), "server_env": server_env, "prefs": prefs, "prefs_read": 200 <= code < 300,
            "denied": denied, "files": nfiles, "skipped": skipped}


def local_claude_pairs() -> list:
    """folder=email for every account the local rotation knows: this Mac's folder name when it has
    one, else a name made from the address."""
    home = local_home() / ".amux"
    folders = {}
    acc_dir = home / "claude-accounts"
    if acc_dir.is_dir():
        for d in sorted(acc_dir.iterdir()):
            try:
                email = (json.loads((d / ".claude.json").read_text()).get("oauthAccount") or {}).get("emailAddress", "")
            except (OSError, ValueError):
                continue
            if email:
                folders[email.lower()] = d.name
    emails = set(folders)
    try:
        emails |= {e.lower() for e in json.loads((home / "claude-usage" / "accounts.json").read_text()).get("accounts", {})}
    except (OSError, ValueError):
        pass
    used, out = set(folders.values()), []
    for email in sorted(emails):
        folder = folders.get(email)
        if not folder:
            local, _, domain = email.partition("@")
            base = slug(domain.split(".")[0] or local, 30)
            folder, i = base, 2
            while folder in used:
                folder, i = f"{base}-{i}", i + 1
            used.add(folder)
        out.append(f"{folder}={email}")
    return out


def local_logins() -> dict:
    """Whether each provider is signed in here, for verify's comparison. Reads presence only."""
    h = local_home()
    se = h / ".amux" / "server.env"
    keys = {k for k, _, v in parse_env_text(se.read_text(errors="replace")) if k and v} if se.exists() else set()
    return {
        "claude": bool(local_claude_pairs()) or "ANTHROPIC_API_KEY" in keys or (h / ".claude" / ".credentials.json").exists(),
        "codex": (h / ".codex" / "auth.json").exists() or "OPENAI_API_KEY" in keys,
        "gemini": (h / ".gemini" / "oauth_creds.json").exists() or bool(keys & {"GEMINI_API_KEY", "GOOGLE_API_KEY"}),
        "grok": (h / ".grok" / "auth.json").exists() or "XAI_API_KEY" in keys,
    }


def remote_argv(g: Gcloud, st: dict, command: str) -> list:
    """One remote command line over the box's transport (the same as `amux box ssh`)."""
    if st.get("transport") == "tailscale":
        return ["tailscale", "ssh", st["id"], command]
    return g.base() + ["compute", "ssh", st["id"], f"--zone={st['zone']}", "--tunnel-through-iap", "--command", command]


def on_box(g, st, command, stdin=b"", timeout=600):
    """Run `command` on the box. Anything secret goes in `stdin`, never in `command`."""
    data = stdin if isinstance(stdin, bytes) else stdin.encode()
    try:
        r = subprocess.run(remote_argv(g, st, command), input=data, capture_output=True, timeout=timeout)
        return r.returncode, r.stdout.decode(errors="replace"), r.stderr.decode(errors="replace")
    except subprocess.TimeoutExpired:
        return 124, "", f"timed out after {timeout} s"


# Runs on the box as the amux user. It is read from stdin with the payload line in front of it, so
# no value is ever on a command line.
APPLY_ON_BOX = r"""
import base64, json, os, re, ssl, subprocess, time, urllib.request
P = json.loads(base64.b64decode(PAYLOAD))
line_re = re.compile(r"\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)=")
envf = os.path.join(os.path.expanduser("~"), ".amux", "server.env")
os.makedirs(os.path.dirname(envf), mode=0o700, exist_ok=True)
lines = open(envf).read().splitlines() if os.path.exists(envf) else []
want = dict(P["server_env"]); want.update(P["forced"])
keep = [l for l in lines if not (line_re.match(l) and line_re.match(l)[1] in want)]
tmp = envf + ".tmp"
with os.fdopen(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as f:
    f.write("\n".join(keep + [f"{k}={v}" for k, v in want.items()]) + "\n")
os.chmod(tmp, 0o600); os.replace(tmp, envf)
out = {"server_env_keys": len(want)}
key = P["server_env"].get("OPENAI_API_KEY")
if key:
    r = subprocess.run(["codex", "login", "--with-api-key"], input=key, capture_output=True, text=True)
    out["codex_login"] = "ok" if r.returncode == 0 else "failed: " + (r.stderr or r.stdout).strip()[-200:]
uid = os.getuid()
e = dict(os.environ, XDG_RUNTIME_DIR=f"/run/user/{uid}", DBUS_SESSION_BUS_ADDRESS=f"unix:path=/run/user/{uid}/bus")
r = subprocess.run(["systemctl", "--user", "restart", "amux-server.service"], env=e, capture_output=True, text=True)
out["server_restart"] = "ok" if r.returncode == 0 else "failed: " + r.stderr.strip()[-200:]
ctx = ssl.create_default_context(); ctx.check_hostname = False; ctx.verify_mode = ssl.CERT_NONE
up = False
for _ in range(60):
    try:
        urllib.request.urlopen("https://127.0.0.1:8824/health", context=ctx, timeout=3); up = True; break
    except Exception:
        time.sleep(2)
out["health"] = "ok" if up else "unreachable"
n = 0
for k, v in P["prefs"].items():
    try:
        req = urllib.request.Request("https://127.0.0.1:8824/api/prefs", data=json.dumps({"key": k, "value": v}).encode(),
                                     headers={"Content-Type": "application/json"})
        urllib.request.urlopen(req, context=ctx, timeout=10); n += 1
    except Exception:
        pass
out["prefs_set"] = n; out["prefs_wanted"] = len(P["prefs"])
print("AMUX_BOX_APPLY " + json.dumps(out))
"""
APPLY_TAG = "AMUX_BOX_APPLY "


def provision(g: Gcloud, st: dict, a, only=None) -> bool:
    """Make the box an amux host like this one. Each step is recorded on the box (st['provision'])
    and printed as a verdict line; a failed step stops the steps after it."""
    st.setdefault("provision", {})
    steps = st["provision"].setdefault("steps", {})
    include = {k.strip() for k in list(getattr(a, "include_key", None) or []) + env("AMUX_BOX_CONFIG_INCLUDE").split(",")
               if k.strip()}

    def record(name, ok, detail):
        steps[name] = {"ok": ok, "detail": detail, "at": int(time.time())}
        say(("verdict=box_step_ok " if ok else "WARN verdict=box_step_failed ") + f"id={st['id']} step={name}: {detail}")
        save(st)
        return ok

    def finish():
        failed = [k for k, v in steps.items() if not v["ok"]]
        st["provision"].update({"ok": not failed, "failed": failed, "measured": True, "n_considered": len(steps)})
        save(st)
        if failed:
            say(f"WARN verdict=box_provision_failed id={st['id']} failed={','.join(failed)}: the box is up but is not "
                f"yet like this amux. Resume with: amux box provision {st['id']}")
        else:
            say(f"verdict=box_provisioned id={st['id']} steps={','.join(steps)}")
        return not failed

    wanted = ["reach", only] if only else ["reach", "bootstrap", "config", "accounts"]
    deadline = time.time() + int(env("AMUX_BOX_SSH_WAIT_S", "300"))
    while True:
        rc, _, err = on_box(g, st, "true", timeout=90)
        if rc == 0:
            record("reach", True, f"ssh over {st.get('transport', 'iap')} answers")
            break
        if time.time() >= deadline:
            record("reach", False, f"no ssh over {st.get('transport', 'iap')}: {err.strip()[-200:]}")
            return finish()
        time.sleep(10)
    if "bootstrap" in wanted:
        try:
            script = repo_bytes("cloud/desktop/bootstrap.sh")
        except (OSError, RuntimeError) as e:
            record("bootstrap", False, str(e))
            return finish()
        say(f"verdict=box_bootstrap_started id={st['id']} (several minutes: packages, amux server, CLIs)")
        cmd = ("sudo sh -c 'umask 077; cat > /root/amux-box-bootstrap.sh' && "
               "sudo env AMUX_BOX_MODE=1 AMUX_CLAUDE_ROTATE=1 AMUX_AUTO_UPDATE=0 bash /root/amux-box-bootstrap.sh "
               "</dev/null >/tmp/amux-box-bootstrap.out 2>&1; rc=$?; tail -n 25 /tmp/amux-box-bootstrap.out; exit $rc")
        rc, out, err = on_box(g, st, cmd, stdin=script, timeout=int(env("AMUX_BOX_BOOTSTRAP_TIMEOUT_S", "2700")))
        tail = (out + err).strip().splitlines()
        if not record("bootstrap", rc == 0, f"exit {rc}" + (f": {' | '.join(tail[-3:])[-400:]}" if tail else "")):
            return finish()
    if "config" in wanted:
        try:
            cfg = collect_config(include)
        except OSError as e:
            record("config", False, f"could not read this server's configuration: {e}")
            return finish()
        rc, out, err = on_box(g, st, "sudo -u amux -H sh -c 'umask 077; cd && tar -xzf - --no-same-owner'",
                              stdin=cfg["tar"], timeout=600)
        if rc != 0:
            record("config", False, f"files: exit {rc}: {(out + err).strip()[-300:]}")
            return finish()
        payload = base64.b64encode(json.dumps({"server_env": cfg["server_env"], "prefs": cfg["prefs"],
                                               "forced": {"AMUX_RS_BIND": "127.0.0.1"}}).encode()).decode()
        rc, out, err = on_box(g, st, "sudo -u amux -H python3 -", stdin=f"PAYLOAD = {payload!r}\n{APPLY_ON_BOX}",
                              timeout=600)
        res = next((json.loads(l[len(APPLY_TAG):]) for l in out.splitlines() if l.startswith(APPLY_TAG)), {})
        st["config"] = {"server_env_keys": sorted(cfg["server_env"]), "denied": cfg["denied"], "files": cfg["files"],
                        "skipped": cfg["skipped"], "prefs": sorted(cfg["prefs"]), "prefs_read": cfg["prefs_read"],
                        "applied": res}
        ok = rc == 0 and res.get("health") == "ok" and not str(res.get("codex_login", "ok")).startswith("failed")
        detail = (f"{len(cfg['server_env'])} server.env keys, {cfg['files']} files, {res.get('prefs_set', 0)}/"
                  f"{len(cfg['prefs'])} prefs" + ("" if cfg["prefs_read"] else " (local prefs unreadable)")
                  + f", {len(cfg['denied'])} keys kept here ({', '.join(sorted(cfg['denied']))[:300]})"
                  + (f", {len(cfg['skipped'])} files over the size cap" if cfg["skipped"] else "")
                  + f"; server restart {res.get('server_restart', '?')}, health {res.get('health', '?')}"
                  + (f", codex login {res['codex_login']}" if "codex_login" in res else "")
                  + ("" if res else f"; exit {rc}: {(out + err).strip()[-300:]}"))
        if not record("config", ok, detail):
            return finish()
    if "accounts" in wanted:
        if getattr(a, "no_accounts", False) or env("AMUX_BOX_CLAUDE_ACCOUNTS") == "0":
            record("accounts", True, f"skipped (--no-accounts); sign in later: amux box provision {st['id']} --only accounts")
        else:
            pairs = local_claude_pairs()
            if not pairs:
                record("accounts", True, "this server's rotation knows no Claude account")
            else:
                record("accounts", *run_claude_accounts(g, st, pairs))
    return finish()


def run_claude_accounts(g, st, pairs):
    """cloud/desktop/claude-accounts.sh against the box over its own transport. It signs each account
    in with the box's own token (never this Mac's) and skips a folder already signed in."""
    script = env("AMUX_BOX_ACCOUNTS_SCRIPT")
    with tempfile.TemporaryDirectory(prefix="amux-box-acct-") as tmp:
        if not script:
            for rel in ("cloud/desktop/claude-accounts.sh", "cloud/desktop/claude-signin.mjs"):
                (Path(tmp) / Path(rel).name).write_bytes(repo_bytes(rel))
            script = str(Path(tmp) / "claude-accounts.sh")
        ssh_cmd = shlex.join(remote_argv(g, st, "")[:-1])
        try:
            r = subprocess.run(["bash", script, st["id"], *pairs], env={**os.environ, "SSH_CMD": ssh_cmd, "BOX_USER": "amux"},
                               capture_output=True, text=True, timeout=int(env("AMUX_BOX_ACCOUNTS_TIMEOUT_S", "3600")))
        except subprocess.TimeoutExpired:
            return False, f"{len(pairs)} local account(s); claude-accounts.sh timed out"
    lines = (r.stdout + r.stderr).strip().splitlines()
    for line in lines:
        say(f"  claude-accounts: {line}")
    done = next((l for l in reversed(lines) if l.startswith("done:")), f"exit {r.returncode}")
    return r.returncode == 0, f"{len(pairs)} local account(s); {done}"


def cmd_provision(a):
    st = load(a.id)
    if st.get("state") in ("deleted", "failed"):
        raise SystemExit(f"amux box: {st['id']} is {st['state']}")
    g = Gcloud()
    g.project, g.zone, g.account = st["project"], st["zone"], st.get("account", "")
    st["bare"] = False
    return 0 if provision(g, st, a, only=a.only) else 5


VERIFY_HOST = r"""
echo amux_box_host_verify=1
curl -sk -m 5 -o /dev/null https://127.0.0.1:8824/health && echo amux_health=ok || echo amux_health=none
echo "listen_8824=$(ss -Htln | awk '$4 ~ /:8824$/ {print $4}' | paste -sd, -)"
echo "listen_public=$(ss -Htln | awk '{print $4}' | grep -vE '^(127\.|\[::1\]|\[::ffff:127\.)' | grep -vE ':22$' | paste -sd, -)"
sudo -u amux -i bash -s <<'AMUXEOF'
env_has() { grep -qE "^$1=." ~/.amux/server.env 2>/dev/null; }
for p in claude codex gemini grok; do command -v "$p" >/dev/null && echo "cli_$p=installed" || echo "cli_$p=missing"; done
n=0; for d in ~/.amux/claude-accounts/*/; do [ -d "$d" ] || continue
  CLAUDE_CONFIG_DIR="$d" timeout 20 claude auth status 2>/dev/null | grep -q '"loggedIn": true' && n=$((n+1)); done
echo "claude_accounts_signed=$n"
if timeout 20 claude auth status 2>/dev/null | grep -q '"loggedIn": true'; then echo login_claude=yes:oauth
elif env_has ANTHROPIC_API_KEY; then echo login_claude=yes:api_key_env; else echo login_claude=no; fi
if timeout 20 codex login status >/dev/null 2>&1; then echo login_codex=yes:codex_login
elif env_has OPENAI_API_KEY; then echo login_codex=yes:api_key_env; else echo login_codex=no; fi
if [ -s ~/.gemini/oauth_creds.json ]; then echo login_gemini=yes:oauth
elif env_has GEMINI_API_KEY || env_has GOOGLE_API_KEY; then echo login_gemini=yes:api_key_env
elif env_has GOOGLE_GENAI_USE_VERTEXAI; then echo login_gemini=yes:vertex; else echo login_gemini=no; fi
if [ -s ~/.grok/auth.json ]; then echo login_grok=yes:grok_login
elif env_has XAI_API_KEY; then echo login_grok=yes:api_key_env; else echo login_grok=no; fi
AMUXEOF
"""


def is_loopback(addr: str) -> bool:
    host = addr.rsplit(":", 1)[0].strip("[]").split("%")[0]
    try:
        ip = ipaddress.ip_address(host)
    except ValueError:
        return False
    return ip.is_loopback or (getattr(ip, "ipv4_mapped", None) is not None and ip.ipv4_mapped.is_loopback)


def firewall_check(g, inst):
    """Ingress rules that reach this instance: each must admit only the IAP range to tcp:22."""
    rules = g.json(["compute", "firewall-rules", "list"])
    if rules is None:
        return False, "firewall rules unreadable"
    nics = inst.get("networkInterfaces", [])
    net = (nics[0].get("network") or "").rsplit("/", 1)[-1] if nics else ""
    net = net or env("AMUX_BOX_NETWORK", "default")
    tags = set((inst.get("tags") or {}).get("items") or [])
    sas = {x.get("email") for x in inst.get("serviceAccounts", [])}
    iap = ipaddress.ip_network("35.235.240.0/20")
    bad, n = [], 0
    for r in rules:
        if r.get("direction", "INGRESS") != "INGRESS" or r.get("disabled") or not r.get("allowed"):
            continue
        if (r.get("network") or "").rsplit("/", 1)[-1] != net:
            continue
        tt, ts = set(r.get("targetTags") or []), set(r.get("targetServiceAccounts") or [])
        if (tt or ts) and not (tt & tags or ts & sas):
            continue
        n += 1
        srcs = [ipaddress.ip_network(s, strict=False) for s in (r.get("sourceRanges") or [])]
        srcs_ok = bool(srcs) and not r.get("sourceTags") and not r.get("sourceServiceAccounts") \
            and all(s.version == 4 and s.subnet_of(iap) for s in srcs)
        ports_ok = all(x.get("IPProtocol") == "tcp" and (x.get("ports") or []) == ["22"] for x in r["allowed"])
        if not (srcs_ok and ports_ok):
            bad.append(f"{r.get('name')} ({','.join(r.get('sourceRanges') or r.get('sourceTags') or ['?'])} to "
                       + ",".join(f"{x.get('IPProtocol')}:{'/'.join(x.get('ports') or ['all'])}" for x in r["allowed"]) + ")")
    if bad:
        return False, f"{len(bad)} of {n} ingress rule(s) admit more than IAP to tcp:22: " + "; ".join(bad)[:500]
    return True, f"{n} ingress rule(s) reach the box, each IAP 35.235.240.0/20 to tcp:22 only"


def host_checks(out: str, st: dict, check) -> dict:
    """Turn VERIFY_HOST's key=value lines into checks; returns the per-provider summary."""
    kv = dict(l.split("=", 1) for l in out.splitlines() if "=" in l)
    if kv.get("amux_box_host_verify") != "1":
        check("host report read", False, "the box printed no host report")
        return {"measured": False, "why_unmeasured": "no host report from the box"}
    check("amux answers on the box", kv.get("amux_health") == "ok", kv.get("amux_health", ""))
    l8824 = [x for x in kv.get("listen_8824", "").split(",") if x]
    check("amux listens on loopback only", bool(l8824) and all(is_loopback(x) for x in l8824), ",".join(l8824) or "not listening")
    pub = [x for x in kv.get("listen_public", "").split(",") if x]
    check("nothing but sshd listens off loopback", not pub, ",".join(pub) or "none")
    here = local_logins()
    providers = {"measured": True}
    for p in PROVIDERS:
        installed = kv.get(f"cli_{p}") == "installed"
        login = kv.get(f"login_{p}", "no")
        logged = login.startswith("yes")
        providers[p] = {"installed": installed, "logged_in": logged, "how": login.partition(":")[2] or None,
                        "logged_in_here": here[p]}
        check(f"{p} CLI installed", installed, kv.get(f"cli_{p}", "unreported"))
        check(f"{p} signed in as it is here", logged or not here[p],
              f"box: {login}; here: {'signed in' if here[p] else 'not signed in'}")
    local_n = len(local_claude_pairs())
    try:
        signed = int(kv.get("claude_accounts_signed", ""))
    except ValueError:
        signed = None
    providers["claude_accounts"] = {"signed_on_box": signed, "local": local_n, "measured": signed is not None}
    check("Claude accounts signed in", signed is not None and signed >= local_n,
          f"{signed if signed is not None else '?'} of {local_n} local account(s)")
    return providers


def cmd_ls(a):
    rows = sorted((json.loads(p.read_text()) for p in box_dir().glob("box-*.json")), key=lambda s: s["created"])
    if not rows:
        say("no boxes")
    for s in rows:
        if s.get("state") == "deleted" and not a.all:
            continue
        left = (s["expires"] - int(time.time())) // 60
        say(f"{s['id']:<34} {s.get('state', '?'):<18} {s['machine']:<16} owner={s['owner']} left={left}m goal={s['goal'][:60]!r}")


def cmd_ssh(a):
    st = load(a.id)
    g = Gcloud()
    g.project, g.zone, g.account = st["project"], st["zone"], st.get("account", "")
    if st.get("transport") == "tailscale":
        os.execvp("tailscale", ["tailscale", "ssh", st["id"]] + ([shlex.join(a.rest)] if a.rest else []))
    cmd = g.base() + ["compute", "ssh", st["id"], f"--zone={st['zone']}", "--tunnel-through-iap"]
    if a.rest:
        cmd += ["--command", shlex.join(a.rest)]
    os.execvp(cmd[0], cmd)


def cmd_receipts(a):
    p = box_dir() / "receipts.jsonl"
    if not p.exists():
        say("no receipts yet")
        return
    for line in p.read_text().splitlines():
        r = json.loads(line)
        money = f"{r['usd']:.2f} USD" if r.get("usd") is not None else "unmeasured"
        say(f"{r['id']:<34} {r['why']:<20} {r['hours']:>6.2f} h  {money:>12}  owner={r['owner']}")


def main(argv=None):
    p = argparse.ArgumentParser(prog="amux box", description=__doc__.split("\n\n")[0])
    sub = p.add_subparsers(dest="cmd", required=True)
    up = sub.add_parser("up")
    up.add_argument("--goal", required=True)
    up.add_argument("--check", default=None, help="shell command; exit 0 ends the box (default: $AMUX_GOAL_CHECK)")
    up.add_argument("--ttl", default="4h")
    up.add_argument("--size", default="m", help="xs, s, m, hm, l, or a GCP machine type")
    up.add_argument("--grant", action="append", default=[])
    up.add_argument("--owner", default="")
    up.add_argument("--standard", action="store_true", help="on-demand instead of spot")
    up.add_argument("--dry-run", action="store_true")
    up.add_argument("--bare", action="store_true", help="an empty machine: no amux, CLIs or configuration")
    up.add_argument("--no-accounts", action="store_true", help="skip the Claude account sign-ins")
    up.add_argument("--include-key", action="append", default=[], help="copy a key CONFIG_DENY keeps here")
    pv = sub.add_parser("provision")
    pv.add_argument("id")
    pv.add_argument("--only", choices=["bootstrap", "config", "accounts"])
    pv.add_argument("--no-accounts", action="store_true")
    pv.add_argument("--include-key", action="append", default=[])
    qp = sub.add_parser("quote")
    qp.add_argument("--size", default="m")
    qp.add_argument("--ttl", default="4h")
    qp.add_argument("--standard", action="store_true")
    for name in ("reap", "down"):
        sp = sub.add_parser(name)
        sp.add_argument("id")
        if name == "down":
            sp.add_argument("--why", default="")
    ls = sub.add_parser("ls")
    ls.add_argument("--all", action="store_true")
    ssh = sub.add_parser("ssh")
    ssh.add_argument("id")
    ssh.add_argument("rest", nargs=argparse.REMAINDER)
    sub.add_parser("receipts")
    vp = sub.add_parser("verify")
    vp.add_argument("id")
    vp.add_argument("--json", action="store_true")
    vp.add_argument("--no-ssh", action="store_true", help="check the cloud side only")
    a = p.parse_args(argv)
    if getattr(a, "rest", None) and a.rest[:1] == ["--"]:
        a.rest = a.rest[1:]
    return {"up": cmd_up, "quote": cmd_quote, "reap": cmd_reap, "down": cmd_down, "ls": cmd_ls,
            "ssh": cmd_ssh, "receipts": cmd_receipts, "verify": cmd_verify, "provision": cmd_provision}[a.cmd](a) or 0


if __name__ == "__main__":
    sys.exit(main())
