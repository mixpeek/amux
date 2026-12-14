#!/usr/bin/env python3
"""amux box: a narrowly scoped cloud machine for one goal, which expires.

    amux box up --goal "<one goal>" [--check "<cmd>"] [--ttl 4h] [--size m]
                [--grant bucket:<name>:read] [--grant registry:<loc>/<repo>:push]
                [--grant role:<role>] [--owner <worker>] [--standard] [--dry-run]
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
AMUX_BOX_IMAGE (projects/debian-cloud/global/images/family/debian-12) or
AMUX_BOX_SNAPSHOT, AMUX_BOX_DISK_GB (50), AMUX_BOX_LABELS, AMUX_BOX_CAP_CHECK,
AMUX_BOX_IDLE_MIN, AMUX_BOX_REAP_EVERY (5m), AMUX_BOX_DIR (~/.amux/boxes).
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import re
import secrets
import shlex
import subprocess
import sys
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
          "fixed_account": bool(fixed)}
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
            default_image = env("AMUX_BOX_GPU_IMAGE", GPU_IMAGE) if is_gpu(machine) else "projects/debian-cloud/global/images/family/debian-12"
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
    return 0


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
               "started": started, "ended": stopped, "cleanup_errors": errors}
    with open(box_dir() / "receipts.jsonl", "a") as f:
        f.write(json.dumps(receipt) + "\n")
    st["state"], st["receipt"] = ("deleted" if not errors else "cleanup_incomplete"), receipt
    save(st)
    money = f"{usd:.2f} USD" if usd is not None else "USD unmeasured"
    line = f"amux box receipt: {st['id']} ended ({why}) after {hours:.2f} h, {money}, {st['machine']} {'spot' if st['spot'] else 'standard'}."
    if errors:
        line += f" Cleanup left {len(errors)} item(s): " + "; ".join(errors)[:400]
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
    if inst is not None and inst.get("status") == "RUNNING" and not a.no_ssh:
        if st.get("transport") == "tailscale":
            cmd = ["tailscale", "ssh", st["id"], VERIFY_ON_BOX]
        else:
            cmd = g.base() + ["compute", "ssh", st["id"], f"--zone={st['zone']}", "--tunnel-through-iap", "--command", VERIFY_ON_BOX]
        try:
            r = subprocess.run(cmd, capture_output=True, text=True, timeout=120)
            out = r.stdout
            check(f"reachable over {st.get('transport', 'iap')}", r.returncode == 0, (r.stderr.strip()[-200:] if r.returncode else "ok"))
            if r.returncode == 0:
                check("idle watchdog installed", "idle_watchdog=ok" in out)
                check("the box sees no public IP", "external_ip=none" in out)
                check("no static SSH keys on the box", "static_keys=none" in out)
        except subprocess.TimeoutExpired:
            check(f"reachable over {st.get('transport', 'iap')}", False, "timed out after 120 s")
    ok = bool(checks) and all(c["ok"] for c in checks)
    res = {"id": st["id"], "ok": ok, "measured": True, "n_considered": len(checks), "checks": checks, "at": int(time.time())}
    st["last_verify"] = res
    save(st)
    if a.json:
        say(json.dumps(res))
    else:
        for c in checks:
            say(f"{'PASS' if c['ok'] else 'FAIL'}  {c['name']}" + (f"  ({c['detail']})" if c["detail"] else ""))
        say(f"verdict=box_verified id={st['id']} ok={ok} checks={len(checks)}")
    return 0 if ok else 1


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
            "ssh": cmd_ssh, "receipts": cmd_receipts, "verify": cmd_verify}[a.cmd](a) or 0


if __name__ == "__main__":
    sys.exit(main())
