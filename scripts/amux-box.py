#!/usr/bin/env python3
"""amux box: a narrowly scoped cloud machine for one goal, which expires.

    amux box up --goal "<one goal>" [--check "<cmd>"] [--ttl 4h] [--size m]
                [--grant bucket:<name>:read] [--grant registry:<loc>/<repo>:push]
                [--grant role:<role>] [--owner <worker>] [--standard] [--dry-run]
                [--bare] [--no-accounts] [--include-key KEY] [--with-data]
    amux box provision <id> [--only bootstrap|ready|import|config|accounts] [--no-accounts] [--include-key KEY]
    amux box verify <id> [--json] [--no-ssh]
    amux box ls
    amux box ssh <id> [-- <command>]
    amux box down <id> [--why <text>]
    amux box reap <id>          (run by the box's reaper schedule)
    amux box quote [--size m] [--ttl 4h] [--standard]
    amux box quote --all [--ttl 4h] [--standard]          (every named size, priced)
    amux box quote --cpus 8 --ram-gb 32 [--gpu l4] [--ttl 4h] [--standard]
                                (the machine types that fit, cheapest first, and the one to use)
    amux box receipts
    amux box up NAME --provider gke --context CTX --namespace NS --image IMAGE ...
    amux box up NAME --provider gke --target T | amux box targets | request | results | logs
                                (a Kubernetes Job in a cluster you name: scripts/amux-box-gke.py)

A box ends on whichever comes first:
  - its TTL, enforced by the cloud itself (GCP max-run-duration with termination action
    DELETE), so it ends even when amux is down;
  - its goal check passing (exit 0, the AMUX_GOAL_CHECK contract), run by the reaper;
  - AMUX_BOX_IDLE_MIN (30) minutes with no login session and a quiet CPU: the box powers
    itself off and the reaper deletes it.

A box is an amux server made the way amux.io/start makes one, in your own cloud (owner,
2026-12-14: "it should do the same thing as when creating an amux account via
http://amux.io/start ... Except amux box is BYO cloud"). cloud-init writes the same
/etc/amux/standalone.env (the owner login as a scrypt hash) and runs the same BOOT as
cloud/start/worker.mjs, with AMUX_PRIVATE=1 because a box has no public address. `up` then waits
until /_door/status reads ready (the start cron's check) over an SSH forward, imports this
server's move bundle without its workers (`amux export --no-workers`, `amux import --to`),
applies what the bundle does not carry (server.env provider keys, scope env files, settings prefs,
CLI settings, allowlisted keys only), and signs the box into every Claude account the local rotation
has, through a headed Chrome on the box's virtual display. The owner password lives only in
~/.amux/boxes/secrets/<id>.login (0600). `--bare` gives the old empty machine. A failed step says so,
stays on the box record and its receipt, and `amux box provision <id>` resumes it.

It has no public IP. You reach it through an IAP TCP tunnel with OS Login (no SSH keys in
instance metadata), or Tailscale when AMUX_BOX_TAILSCALE_CLIENT_ID/SECRET name an OAuth
client: then the box joins with a one-time, ephemeral, pre-authorised key tagged
AMUX_BOX_TAILSCALE_TAG that expires with the box, sent over the IAP SSH session's stdin (never
instance metadata). It runs as its own service account that holds only the --grant entries (a
project role only from ROLE_ALLOW), and that account is deleted with the box.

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
(300), AMUX_BOX_CONFIG_INCLUDE (env keys off the allowlist to copy anyway, comma-separated), AMUX_BOX_REPO (where
cloud/desktop is read from: this checkout, then AMUX_REPO_DIR, then ~/Dev/amux; origin/main's
bytes when the checkout has them), AMUX_BOX_CLAUDE_ACCOUNTS=0 (skip the Claude sign-ins).
"""

from __future__ import annotations

import argparse
import base64
import datetime as dt
import fcntl
import hashlib
import io
import ipaddress
import json
import os
import re
import secrets
import shlex
import shutil
import socket
import ssl
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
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
FAMILY_SKU = {"e2": "E2", "n2": "N2", "n2d": "N2D AMD", "c2d": "C2D AMD", "c3": "C3", "t2d": "T2D AMD", "g4": "G4", "g2": "G2", "a2": "A2", "a3": "A3"}
# Families whose GPU is billed inside the instance core/ram rates.
GPU_IN_RATES = {"g4"}
# machine-types describe's accelerator type -> the catalog's name for it ("Nvidia <name> GPU running in ...").
GPU_SKU = {"nvidia-l4": "L4", "nvidia-tesla-a100": "Tesla A100", "nvidia-a100-80gb": "Tesla A100 80GB",
           "nvidia-h100-80gb": "H100 80GB", "nvidia-h100-mega-80gb": "H100 Mega 80GB"}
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


# ── Places: the clouds a box can run in, by name (owner, 2026-12-25: "decide where it runs like if I have
# a customer tenant gcp / aws it can be deployed there"). `<box dir>/places.json` maps a name to a provider
# and that cloud's settings. `--place NAME` picks one; AMUX_BOX_PLACE (Scope tab) picks it for a worker, a
# group or everyone.
#
# A place is whole. Inside one, a setting that says where a box runs or as whom comes from the place alone:
# with AMUX_BOX_PROJECT set for everyone, a customer's place that left it out would have put their box in our
# own project. Limits (the cap check, idle minutes, labels) still come from the scopes. ──
WHERE = ("PROJECT", "ZONE", "ACCOUNT", "IMPERSONATE", "NETWORK", "SUBNET", "TAG", "RM_TAGS", "SERVICE_ACCOUNT", "IMAGE",
         "GPU_IMAGE", "SNAPSHOT", "DISK_TYPE", "TAILSCALE_CLIENT_ID", "TAILSCALE_CLIENT_SECRET", "TAILSCALE_TAG")
WHERE_PREFIX = ("AWS_", "MODAL_", "GKE_", "DOCKER_")
NEEDS = {"gcp": ("AMUX_BOX_PROJECT",), "modal": (), "gke": (), "docker": (), "here": (),
         "aws": ("AMUX_BOX_AWS_ACCOUNT", "AMUX_BOX_AWS_REGION", "AMUX_BOX_AWS_SUBNET", "AMUX_BOX_AWS_SECURITY_GROUP",
                 "AMUX_BOX_AWS_ENDPOINT", "AMUX_BOX_AWS_END_RULE")}
_PLACE: dict = {}


def places_file() -> Path:
    return box_dir() / "places.json"


def places() -> dict:
    try:
        d = json.loads(places_file().read_text())
    except FileNotFoundError:
        return {}
    except (OSError, ValueError) as e:
        raise SystemExit(f"amux box: {places_file()} is unreadable: {e}")
    if not isinstance(d, dict) or not all(isinstance(v, dict) and v.get("provider") in NEEDS for v in d.values()):
        raise SystemExit(f"amux box: {places_file()}: each place is an object with a provider ({', '.join(NEEDS)})")
    return d


def says_where(name: str) -> bool:
    key = name.removeprefix("AMUX_BOX_")
    return name.startswith("AMUX_BOX_") and (key == "PROVIDER" or key in WHERE or key.startswith(WHERE_PREFIX))


def use_place(name: str, kept=None) -> dict:
    """Everything after this reads its cloud from that place. `kept` is what a box's record saved, so a
    box can be ended after its place was changed or removed."""
    p = kept or places().get(name)
    if not p:
        raise SystemExit(f"amux box: no place named {name} in {places_file()} (places: {', '.join(sorted(places())) or 'none'})")
    settings = {k: str(v) for k, v in (p.get("settings") or {}).items()}
    odd = [k for k in settings if not says_where(k) or k == "AMUX_BOX_PROVIDER"]
    missing = [k for k in NEEDS[p["provider"]] if not settings.get(k, "").strip()]
    if odd or missing:
        raise SystemExit(f"amux box: place {name}: " + "; ".join(filter(None, [
            missing and "missing " + ", ".join(missing) + " (never taken from anywhere else)", odd and "not a place's to set: " + ", ".join(odd)])))
    _PLACE.clear()
    _PLACE.update(name=name, provider=p["provider"], settings=settings, title=p.get("title") or name,
                  ours=p.get("ours") is True, keys={k: str(v) for k, v in (p.get("keys") or {}).items()})
    if p["provider"] == "modal":   # which Modal workspace: a profile in ~/.modal.toml, never this shell's tokens
        for k in ("MODAL_TOKEN_ID", "MODAL_TOKEN_SECRET", "MODAL_PROFILE", "MODAL_ENVIRONMENT"):
            os.environ.pop(k, None)
        for k in ("PROFILE", "ENVIRONMENT"):
            if settings.get("AMUX_BOX_MODAL_" + k):
                os.environ["MODAL_" + k] = settings["AMUX_BOX_MODAL_" + k]
    return _PLACE


def bound_place(lane: str) -> str:
    """The place this worker's own settings, or its groups', name. That one is a rule: a customer's group
    sends every box to the customer's cloud. A place named for everyone is only the default."""
    home = Path(os.environ.get("AMUX_HOME") or Path.home() / ".amux")
    if not lane or "/" in lane:
        return ""
    worker = _env_file(home / "sessions" / f"{lane}.env")
    names = [worker.get("AMUX_BOX_PLACE", "")]
    for g in (x.strip().lower() for x in worker.get("CC_TAGS", "").split(",")):
        if g and "/" not in g and ".." not in g:
            names.append(_env_file(home / "env" / f"{g}.env").get("AMUX_BOX_PLACE", ""))
    names = list(dict.fromkeys(n for n in names if n))
    if len(names) > 1 and not worker.get("AMUX_BOX_PLACE"):
        raise SystemExit(f"amux box: {lane} is in groups that name different places ({', '.join(names)}); set AMUX_BOX_PLACE on the worker")
    return names[0] if names else ""


def choose_place(argv: list) -> list:
    """Takes --place out of the command line and applies it, or the worker's, group's or global one."""
    if argv[:1] in (["job"], ["image"], ["runner"], ["prove"], ["pool"]):
        return argv   # a step chooses for itself (scripts/amux-box-sandbox.py)
    own = argv.index("--") if "--" in argv else len(argv)
    want, owner, rest, i = "", "", [], 0
    while i < len(argv):
        x = argv[i]
        if i < own and x == "--place" and i + 1 < len(argv):
            want, i = argv[i + 1], i + 2
            continue
        if i < own and x.startswith("--place="):
            want, i = x.split("=", 1)[1], i + 1
            continue
        if i < own and x == "--owner" and i + 1 < len(argv):
            owner = argv[i + 1]
        rest.append(x)
        i += 1
    if not rest or rest[0] not in ("up", "quote", "places", "request"):
        return rest   # every other verb is about a box, whose record says where it is
    if rest[0] == "places":
        return rest + ([want] if want else [])
    bound = {b for b in (bound_place(owner), bound_place(os.environ.get("AMUX_SESSION", "").strip())) if b}
    flag = next((rest[i + 1] if x == "--provider" else x.split("=", 1)[1] for i, x in enumerate(rest)
                 if (x == "--provider" and i + 1 < len(rest)) or x.startswith("--provider=")), "")
    if len(bound) > 1 or (bound and want and want not in bound):
        say(f"WARN verdict=box_place_refused bound={','.join(sorted(bound))} asked={want or '-'}")
        raise SystemExit(f"amux box: this worker's boxes run in {' and '.join(sorted(bound))} (AMUX_BOX_PLACE on the worker or its group)")
    name = want or next(iter(bound), "") or ("" if flag else env("AMUX_BOX_PLACE"))
    if name:
        p = use_place(name)
        if flag and flag != p["provider"]:
            raise SystemExit(f"amux box: place {name} is {p['provider']}, not {flag}")
    return rest


def cmd_places(a):
    """The places, or one with what it is missing. --check asks that cloud who we are there."""
    if a.aws_stack:
        aws_helper().from_stack(sys.modules[__name__], a)
    have = places()
    rows = []
    for name in ([a.name] if a.name else sorted(have)):
        if name not in have:
            raise SystemExit(f"amux box: no place named {name} in {places_file()}")
        p = have[name]
        row = {"name": name, "title": p.get("title") or name, "provider": p["provider"], "ours": p.get("ours") is True, "ok": None, "detail": ""}
        try:
            use_place(name)
            row["where"] = where_line()
            if a.check:
                row["ok"], row["detail"] = check_place()
        except (SystemExit, RuntimeError) as e:
            row["ok"], row["detail"] = False, str(e)
        rows.append(row)
    if a.json:
        say(json.dumps({"measured": True, "n_considered": len(rows), "checked": bool(a.check), "file": str(places_file()), "places": rows}))
    for r in [] if a.json else rows:
        say(f"{r['name']:<24} {r['provider']:<6} {r.get('where', ''):<40} " + {None: "not checked (--check)", True: "ok", False: "FAIL"}[r["ok"]] + (f": {r['detail']}" if r["detail"] else ""))
    if not rows:
        say(f"no places yet: describe one in {places_file()} (docs/design/amux-box.md, Places)")
    return 0 if all(r["ok"] is not False for r in rows) else 1


def where_line() -> str:
    s = _PLACE["settings"]
    return {"gcp": f"{s.get('AMUX_BOX_PROJECT', '')} {env('AMUX_BOX_ZONE', 'us-east1-b')}", "modal": s.get("AMUX_BOX_MODAL_ENVIRONMENT") or "modal",
            "aws": f"{s.get('AMUX_BOX_AWS_ACCOUNT', '')} {s.get('AMUX_BOX_AWS_REGION', '')}", "gke": s.get("AMUX_BOX_GKE_TARGET", "")}[_PLACE["provider"]]


def check_place():
    kind = _PLACE["provider"]
    if kind == "aws":
        return aws_helper().check(sys.modules[__name__])
    if kind == "gcp":
        g = Gcloud()
        ok = g.json(["compute", "zones", "describe", g.zone]) is not None
        return ok, f"{g.project} {g.zone} answers" if ok else g.last_error
    if kind == "modal":
        r = subprocess.run(modal_python() + ["-c", "import modal; modal.App.lookup('amux-box', create_if_missing=True)"], capture_output=True, text=True, timeout=90)
        return r.returncode == 0, "signed in" if r.returncode == 0 else r.stderr.strip()[-200:]
    return None, "checked by `amux box targets` and each start"


def env(name, default=""):
    if _PLACE and says_where(name):
        v = _PLACE["provider"] if name == "AMUX_BOX_PROVIDER" else _PLACE["settings"].get(name, "")
        return v.strip() or (default.strip() if isinstance(default, str) else default)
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


def gcloud_error(stderr: str) -> str:
    """gcloud's error, without the chatter before it. Under impersonation stderr opens with a
    WARNING naming the account, so a clipped message read "... failed: WARNING" and hid the refusal
    (box-contosolabs-decomp-app-fba2da, 2026-12-22). A permission refusal also says what else can
    cause it: a deny policy beats every role, and gcloud words the two the same."""
    e = " ".join(stderr.strip().split())
    i = e.find("ERROR:")
    e = e[i:] if i >= 0 else e
    if re.search(r"Required '[^']+' permission|PERMISSION_DENIED", e):
        e = "(a role is missing, or an IAM deny policy blocks it; a deny policy beats any role) " + e
    return e


class Gcloud:
    """Every cloud call goes through here, so --dry-run and the tests see the exact commands."""

    def __init__(self, dry=False):
        self.dry = dry
        self.project = env("AMUX_BOX_PROJECT")
        self.zone = env("AMUX_BOX_ZONE", "us-east1-b")
        self.account = env("AMUX_BOX_ACCOUNT")
        # The last refusal of a read run with check=False. A caller that gets None names this,
        # never a guess: an impersonation refusal read as "machine type not found" (mxp-presales, 12-15).
        self.last_error = ""

    def base(self):
        out = ["gcloud", "--quiet", f"--project={self.project}"]
        if self.account:
            out.append(f"--account={self.account}")
        # Boxes are made by a dedicated provisioner account that a credential which never expires
        # acts as (owner, 2026-12-14): a person's gcloud login expires daily, which made every box
        # wait on a sign-in. AMUX_BOX_IMPERSONATE names the account gcloud acts as.
        if env("AMUX_BOX_IMPERSONATE"):
            out.append(f"--impersonate-service-account={env('AMUX_BOX_IMPERSONATE')}")
        return out

    def run(self, args, check=True, mutate=True):
        cmd = self.base() + args
        if self.dry and mutate:
            say("dry-run: " + shlex.join(cmd))
            return ""
        r = subprocess.run(cmd, capture_output=True, text=True)
        if r.returncode != 0:
            self.last_error = gcloud_error(r.stderr)[:900]
        if check and r.returncode != 0:
            # Keep the head and the tail: a multi-zone refusal puts its reason first, and a 600-character
            # tail showed mxp-presales only "... failed: t in another" (2026-12-14).
            e = gcloud_error(r.stderr)
            if e.startswith("(a role is missing"):
                e = self.identity() + " " + e
            raise RuntimeError(f"gcloud {shlex.join(args[:3])} failed: " + (e if len(e) <= 900 else e[:450] + " ... " + e[-450:]))
        return r.stdout if r.returncode == 0 else None

    def identity(self):
        """Who a refused call ran as, and where, so the refusal says which account needs the role
        (a worker's GCP box was refused with neither named, 2026-12-26)."""
        who = env("AMUX_BOX_IMPERSONATE")
        how = f"impersonating {who}" + (f" from {self.account}" if self.account else "")
        if not who:
            who = self.account
            if not who:
                r = subprocess.run(["gcloud", "config", "get-value", "account"], capture_output=True, text=True)
                who = (r.stdout or "").strip() or "gcloud's active account (unknown)"
            how = f"as {who}"
        return (f"[ran {how} in project {self.project or '(unset)'}; AMUX_BOX_IMPERSONATE, AMUX_BOX_ACCOUNT "
                f"and AMUX_BOX_PROJECT choose these, in the Scope tab]")

    def json(self, args):
        out = self.run(args + ["--format=json"], check=False, mutate=False)
        return json.loads(out) if out else None

    def token(self):
        return (self.run(["auth", "print-access-token"], mutate=False) or "").strip()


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
    g.last_error = ""
    d = g.json(["compute", "machine-types", "describe", machine, f"--zone={g.zone}"])
    if not d:
        if g.last_error:
            print(f"WARN verdict=box_quote_gcloud_refused machine={machine}: {g.last_error}", file=sys.stderr)
            return {"measured": False, "why_unmeasured": f"gcloud could not describe {machine} in {g.zone}: {g.last_error}"}
        return {"measured": False, "why_unmeasured": f"machine type {machine} not found in {g.zone}"}
    shape = (d["guestCpus"], d["memoryMb"] / 1024)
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
    # Attached GPUs bill on their own SKU (g2's L4, a2's A100, a3's H100): leaving them out quoted a
    # g2-standard-8 at 0.32 USD/h against a true 0.88 (mxp-presales, 12-15). G4's rates include its GPU.
    gpus = []
    for acc in ([] if fam in GPU_IN_RATES else d.get("accelerators") or []):
        kind, n = acc.get("guestAcceleratorType", ""), int(acc.get("guestAcceleratorCount") or 0)
        label = GPU_SKU.get(kind)
        each = label and (sku(f"Nvidia {label} GPU attached to Spot Preemptible VMs running in ") if spot
                          else sku(f"Nvidia {label} GPU running in "))
        if not each:
            return {"measured": False, "why_unmeasured": f"catalog has no {'spot ' if spot else ''}SKU for {n} x {kind or 'unknown GPU'} on {machine} in {region}",
                    "vcpus": vcpus, "ram_gb": ram_gb}
        usd_h += n * each
        gpus.append(f"{n} x {kind} at {each} USD/h")
    out = {"measured": True, "usd_hour": round(usd_h, 4), "vcpus": vcpus, "ram_gb": ram_gb,
           "source": f"Cloud Billing catalog, {region}, {'spot' if spot else 'on-demand'}"}
    if gpus:
        out["gpus"] = gpus
    return out


def box_records() -> list:
    """Every box record in box_dir(). A file that matches the glob but is not a record (unreadable,
    or missing the record keys) is skipped and named on stderr, never a crash for every caller."""
    out = []
    for p in sorted(box_dir().glob("box-*.json")):
        try:
            rec = json.loads(p.read_text())
        except (OSError, ValueError) as e:
            print(f"WARN verdict=box_record_unreadable file={p.name}: {e}", file=sys.stderr)
            continue
        if not isinstance(rec, dict) or not all(k in rec for k in ("id", "created", "expires", "machine", "owner")):
            print(f"WARN verdict=box_record_skipped file={p.name}: not a box record", file=sys.stderr)
            continue
        out.append(rec)
    return out


def state_path(box_id):
    return box_dir() / f"{box_id}.json"


def load(box_id) -> dict:
    p = state_path(box_id)
    if not p.exists():
        raise SystemExit(f"amux box: no box {box_id} (amux box ls)")
    st = json.loads(p.read_text())
    if st.get("place"):
        use_place(st["place"]["name"], st["place"])
    return st


def save(st):
    if _PLACE and "place" not in st:
        st["place"] = {k: _PLACE[k] for k in ("name", "provider", "settings", "title", "ours", "keys")}
    p = state_path(st["id"])
    tmp = p.with_suffix(".tmp")
    tmp.write_text(json.dumps(st, indent=1))
    os.replace(tmp, p)
    spend_unlock()   # it is counted from its record now


# Project roles a box may hold. Every process on the box can use them (the instance has the
# cloud-platform scope), so a project role is narrow by rule: these, plus AMUX_BOX_ROLE_ALLOW
# (comma-separated), and never a role ROLE_NEVER matches, whatever the allowlist says.
ROLE_ALLOW = (
    "roles/logging.logWriter", "roles/monitoring.metricWriter", "roles/cloudtrace.agent",
    "roles/storage.objectViewer", "roles/artifactregistry.reader", "roles/bigquery.jobUser",
    "roles/bigquery.dataViewer", "roles/pubsub.publisher", "roles/pubsub.subscriber", "roles/run.invoker",
    "roles/aiplatform.user", "roles/cloudsql.client",
)
ROLE_NEVER = re.compile(
    r"^roles/(owner|editor|viewer|browser)$"          # basic roles: the whole project
    r"|^roles/(iam|resourcemanager|orgpolicy|accesscontextmanager|securitycenter|cloudkms|secretmanager"
    r"|serviceusage|billing|privateca|binaryauthorization|osconfig|compute\.osAdminLogin)\b"
    r"|[Aa]dmin\b|[Aa]dmin$|Owner$|^roles/.*\.(setIamPolicy|impersonat)")


def role_refusal(role: str):
    if ROLE_NEVER.search(role):
        return "it reaches the whole project, its identities, its keys or its secrets"
    allowed = set(ROLE_ALLOW) | {r.strip() if r.strip().startswith("roles/") else "roles/" + r.strip()
                                 for r in env("AMUX_BOX_ROLE_ALLOW").split(",") if r.strip()}
    if role not in allowed:
        return "it is not on the box role allowlist (ROLE_ALLOW, or AMUX_BOX_ROLE_ALLOW)"
    return None


def parse_grant(s: str):
    kind, _, rest = s.partition(":")
    if kind == "role" and rest:
        role = rest if rest.startswith("roles/") else "roles/" + rest
        why = role_refusal(role)
        if why:
            raise SystemExit(f"amux box: --grant role:{role} refused: {why}. A bucket or registry grant is "
                             "scoped to that resource; allowed project roles: " + ", ".join(ROLE_ALLOW))
        return {"kind": "role", "role": role}
    if kind == "secret" and rest:
        # One Secret Manager secret, by name (owner via mxp-tailspin, 2026-12-14): the only other
        # route to a secret was a project role that reads every secret, which the role allowlist refuses.
        name, _, proj = rest.partition("@")
        if not re.fullmatch(r"[A-Za-z0-9_-]{1,255}", name) or (proj and not re.fullmatch(r"[a-z][a-z0-9-]{4,29}", proj)):
            raise SystemExit(f"amux box: --grant {s!r} is not secret:<name>[@<project>]")
        return {"kind": "secret", "secret": name, "secret_project": proj, "role": "roles/secretmanager.secretAccessor"}
    target, _, mode = rest.rpartition(":")
    if kind == "github" and REPO_OK.match(target) and mode in ("read", "push"):
        return {"kind": "github", "repo": target, "mode": mode}
    if kind == "bucket" and target and mode in ("read", "write"):
        return {"kind": "bucket", "bucket": target, "role": "roles/storage.objectViewer" if mode == "read" else "roles/storage.objectAdmin"}
    if kind == "registry" and "/" in target and mode in ("read", "push"):
        loc, repo = target.split("/", 1)
        return {"kind": "registry", "location": loc, "repo": repo,
                "role": "roles/artifactregistry.reader" if mode == "read" else "roles/artifactregistry.writer"}
    raise SystemExit(f"amux box: --grant {s!r} is not bucket:<name>:read|write, registry:<location>/<repo>:read|push, "
                     "secret:<name>[@<project>], github:<owner>/<repo>:read|push or role:<role>")


def grant_label(gr) -> str:
    """A grant as the receipt names it: never a token or a value, only what was granted."""
    k = gr["kind"]
    if k == "secret":
        return f"secret:{gr['secret']}" + (f"@{gr['secret_project']}" if gr.get("secret_project") else "")
    if k == "github":
        return f"github:{gr['repo']}:{gr['mode']}"
    if k == "bucket":
        return f"bucket:{gr['bucket']}:{gr['role'].rsplit('.', 1)[-1]}"
    if k == "registry":
        return f"registry:{gr['location']}/{gr['repo']}:{gr['role'].rsplit('.', 1)[-1]}"
    return f"role:{gr['role']}"


def secret_resource(gr, project):
    return f"projects/{gr.get('secret_project') or project}/secrets/{gr['secret']}"


def grant_args(gr, member, verb, project):
    if gr["kind"] == "secret":
        return ["secrets", f"{verb}-iam-policy-binding", secret_resource(gr, project), f"--member={member}", f"--role={gr['role']}"]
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


def box_task(st, task_id=""):
    """Every box names its responsible worker (st["owner"]) and a task (owner, 2026-12-15: "Every box
    should have a worker tagged so I know who is responsible as well as a task / goal"). The task is
    a card on that worker's board: the one `--task` names, else one filed now as `doing`. A worker
    with no board (isolated, or its board switched off) gets the reason recorded, and the goal
    stands as the task; nothing pretends a card exists."""
    if task_id:
        code, body = amux_api("GET", f"/api/board/{urllib.parse.quote(task_id)}")
        if code == 200:
            st["task"] = {"id": task_id, "linked": True}
        else:
            st["task"] = {"id": "", "error": f"--task {task_id}: the board answered {code}: {body.strip()[:160]}"}
    else:
        desc = (f"amux box {st['id']} ({st.get('provider') or 'gcp'}), responsible worker {st['owner']}.\n\n"
                f"Goal: {st['goal']}\n\nIt ends at {dt.datetime.fromtimestamp(st['expires']).strftime('%Y-%m-%d %H:%M')} "
                f"at the latest; its receipt is appended here when it ends.")
        code, body = amux_api("POST", "/api/board", {"title": f"Box {st['id']}: {st['goal']}"[:200], "status": "doing",
                                                      "desc": desc, "session": st["owner"]})
        try:
            card = json.loads(body).get("id", "") if code in (200, 201) else ""
        except ValueError:
            card = ""
        st["task"] = ({"id": card, "filed": code == 201} if card
                      else {"id": "", "error": f"no card filed: the board answered {code}: {body.strip()[:160]}"})
    t = st["task"]
    if t.get("id"):
        say(f"verdict=box_task id={st['id']} owner={st['owner']} task={t['id']}"
            + (" (filed)" if t.get("filed") else " (linked)" if t.get("linked") else " (an existing card)"))
    else:
        say(f"WARN verdict=box_task_missing id={st['id']} owner={st['owner']}: {t.get('error')}; the goal stands as its task")
    return t


def box_task_close(st, line, why):
    """The receipt goes onto the box's task card; a met goal moves it to done."""
    t = st.get("task") or {}
    if not t.get("id"):
        return
    body = {"desc_append": f"\n\n{line}"}
    if why == "goal_met":
        body.update({"status": "done", "evidence": line[:900]})
    elif why == "create_failed":
        # The box never ran, so its goal is not worked on: back to todo with the reason.
        body["status"] = "todo"
    code, out = amux_api("PATCH", f"/api/board/{urllib.parse.quote(t['id'])}", body)
    if code not in (200, 201) and "status" in body:
        # A done the board refuses (a gate on the card) still leaves the receipt on it.
        body.pop("status"); body.pop("evidence", None)
        code, out = amux_api("PATCH", f"/api/board/{urllib.parse.quote(t['id'])}", body)
    say(f"verdict=box_task_{'updated' if code in (200, 201) else 'update_failed'} id={st['id']} task={t['id']} code={code}")


def cmd_ui_relay(a):
    """`amux box ui-relay ID PORT`: the Box tab's way into a Modal box (owner, 2026-12-15: "I can
    open it as a new amux window"). A Google Cloud box is reached over an IAP SSH forward; a Modal
    box has one public HTTPS address with the door in front. This listens on 127.0.0.1:PORT only
    and joins each connection to a TLS connection to that address, with the certificate and name
    checked, passing the bytes through unchanged (HTTP and WebSocket alike). Modal routes on the TLS
    name, so the Host the Box tab sends does not matter. Ends when the box record ends."""
    import selectors
    import threading
    st = load(a.id)
    if is_aws(st):   # an SSH forward is all it takes; the Box tab stops this process when it is done
        argv = forward_argv(None, st, int(a.port), int(env("AMUX_BOX_UI_REMOTE_PORT", "443")))
        os.execvp(argv[0], argv)
    url = urllib.parse.urlparse(st.get("url") or "")
    if not url.hostname:
        raise SystemExit(f"amux box ui-relay: {a.id} has no Modal address")
    host, port = url.hostname, url.port or 443
    ctx = ssl.create_default_context()
    srv = socket.create_server(("127.0.0.1", int(a.port)))
    say(f"verdict=box_ui_relay_listening id={a.id} port={a.port} upstream={host}")

    def pipe(local):
        try:
            remote = ctx.wrap_socket(socket.create_connection((host, port), timeout=20), server_hostname=host)
        except OSError as e:
            say(f"WARN verdict=box_ui_relay_upstream_failed id={a.id}: {str(e)[:160]}")
            local.close()
            return
        sel = selectors.DefaultSelector()
        local.setblocking(False); remote.setblocking(False)
        sel.register(local, selectors.EVENT_READ, remote); sel.register(remote, selectors.EVENT_READ, local)
        try:
            while True:
                for key, _ in sel.select(timeout=300):
                    try:
                        data = key.fileobj.recv(65536)
                    except (ssl.SSLWantReadError, BlockingIOError):
                        continue
                    if not data:
                        return
                    key.data.setblocking(True); key.data.sendall(data); key.data.setblocking(False)
        except OSError:
            return
        finally:
            for so in (local, remote):
                try:
                    so.close()
                except OSError:
                    pass

    def watch():
        # The relay ends with its box (it was left running after a box stopped from the dashboard,
        # 2026-12-15): every 30 s, a record that is no longer running or creating ends it.
        while True:
            time.sleep(float(env("AMUX_BOX_RELAY_WATCH_S", "30")))
            try:
                state = load(a.id).get("state")
            except SystemExit:
                state = "gone"
            if state not in ("running", "creating"):
                say(f"verdict=box_ui_relay_ended id={a.id} state={state}")
                os._exit(0)

    threading.Thread(target=watch, daemon=True).start()
    while True:
        conn, _ = srv.accept()
        threading.Thread(target=pipe, args=(conn,), daemon=True).start()


# Machine types `quote --cpus/--ram-gb/--gpu` considers beside the named sizes. Each GPU entry names
# the GPU it carries, the key --gpu matches.
SIZE_CANDIDATES = [
    ("e2-standard-8", ""), ("e2-standard-16", ""), ("n2-standard-4", ""), ("n2-standard-32", ""),
    ("n2-highmem-4", ""), ("n2-highmem-16", ""), ("n2-highmem-32", ""),
    ("g2-standard-4", "l4"), ("g2-standard-8", "l4"), ("g2-standard-16", "l4"), ("g2-standard-32", "l4"),
    ("a2-highgpu-1g", "a100"), ("a2-ultragpu-1g", "a100-80gb"), ("a3-highgpu-1g", "h100"),
]
GPU_OF_FAMILY = {"g4": "rtx6000"}


def _quote_ttl(q: dict, ttl: str) -> dict:
    if q.get("measured"):
        q["usd_for_ttl"] = round(q["usd_hour"] * parse_ttl(ttl) / 3600, 2)
    return q


def cmd_quote(a):
    if env("AMUX_BOX_PROVIDER") in ("aws", "modal"):
        rows = []
        for size in (("xs", "s", "m", "hm", "l") if a.all else (a.size,)):
            if env("AMUX_BOX_PROVIDER") == "aws":
                m = aws_helper().SIZES.get(size, size)
                q = aws_helper().quote(sys.modules[__name__], m, not a.standard, int(env("AMUX_BOX_DISK_GB", "50")))
            else:
                cpu, mem = MODAL_SIZES.get(size, MODAL_SIZES["m"])
                m, q = f"modal {cpu} CPU / {mem // 1024} GiB", modal_quote(cpu, mem, "")
            rows.append({"machine": m, "size": size, "place": _PLACE.get("name", ""), **_quote_ttl(q, a.ttl)})
        say(json.dumps({"sizes": rows} if a.all else rows[0]))
        return
    g = Gcloud()
    if not g.project:
        raise SystemExit("amux box: set AMUX_BOX_PROJECT")
    spot, disk = not a.standard, int(env("AMUX_BOX_DISK_GB", "50"))
    sizing = a.cpus or a.ram_gb or a.gpu
    if not (a.all or sizing):
        machine = SIZES.get(a.size, a.size)
        say(json.dumps({"machine": machine, **_quote_ttl(quote(g, machine, spot, disk), a.ttl)}))
        return
    named = {m: n for n, m in SIZES.items()}
    pool = [(m, GPU_OF_FAMILY.get(family(m), "")) for m in SIZES.values()]
    if sizing:
        pool += [c for c in SIZE_CANDIDATES if c[0] not in named]
    want_gpu = (a.gpu or "").lower()
    rows, skipped = [], []
    for machine, gpu in pool:
        if sizing and want_gpu and gpu != want_gpu:
            continue
        if sizing and not want_gpu and gpu:
            continue  # a CPU job is never sized onto a GPU machine
        q = _quote_ttl(quote(g, machine, spot, disk), a.ttl)
        row = {"machine": machine, "size": named.get(machine, ""), "gpu": gpu, **q}
        if sizing and q.get("vcpus") is not None and (q["vcpus"] < (a.cpus or 0) or q["ram_gb"] < (a.ram_gb or 0)):
            continue
        (rows if q.get("measured") else skipped).append(row)
    rows.sort(key=lambda r: r["usd_hour"])
    out = {"spot": spot, "ttl": a.ttl, "quotes": rows, "unmeasured": skipped}
    if sizing:
        out["need"] = {"cpus": a.cpus, "ram_gb": a.ram_gb, "gpu": want_gpu}
        pick = rows[0] if rows else None
        out["recommended"] = pick and {"machine": pick["machine"], "size": pick["size"] or pick["machine"],
                                       "usd_hour": pick["usd_hour"], "usd_for_ttl": pick.get("usd_for_ttl")}
        # A sizing that finds nothing says why: no fit at all, or fits whose price could not be read.
        verdict = "box_quote_sized" if pick else ("box_quote_unpriced" if skipped else "box_quote_no_fit")
        print(f"verdict={verdict} need=cpus:{a.cpus or 0},ram_gb:{a.ram_gb or 0},gpu:{want_gpu or '-'} "
              f"priced={len(rows)} unmeasured={len(skipped)} pick={pick['machine'] if pick else '-'}", file=sys.stderr)
    say(json.dumps(out))


def cmd_up(a):
    provider = getattr(a, "provider", "") or env("AMUX_BOX_PROVIDER", "gcp")
    if provider == "modal":
        return cmd_up_modal(a)
    if provider == "aws":
        return aws_helper().up(a, sys.modules[__name__])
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
    # A named secret must exist before ANYTHING is made or recorded (review F1/F2: checked after the
    # box record was saved, a missing secret left a "creating" record that held a fixed account).
    for gr in grants:
        if gr["kind"] == "secret" and not a.dry_run and g.run(
                ["secrets", "describe", secret_resource(gr, g.project), "--format=value(name)"], check=False, mutate=False) is None:
            raise SystemExit(f"amux box: --grant secret:{gr['secret']} refused: no such secret in "
                             f"{gr.get('secret_project') or g.project} (or this account cannot see it); nothing was created")
    check = a.check if a.check is not None else env("AMUX_GOAL_CHECK")
    q = quote(g, machine, spot, disk_gb)
    usd_day = round(q["usd_hour"] * 24, 2) if q.get("measured") else None
    # The cap check runs before anything exists, so a refusal leaves nothing to clean up.
    if not cap_ok(owner, usd_day, "gcp") or not (a.dry_run or day_limit_ok(owner, q, ttl, "gcp")):
        return 3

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
        held = [x["id"] for x in box_records()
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
          "fixed_account": bool(fixed), "bare": bool(a.bare), "with_data": bool(a.with_data),
          "goal_agent": "" if (a.no_worker or a.bare) else (a.agent or env("AMUX_BOX_AGENT", "codex")),
          "check_on_box": a.check_on_box or "", "goal_workdir": a.workdir or ""}
    if not a.dry_run:
        box_task(st, getattr(a, "task", "") or "")
        if st["task"].get("id"):
            labels["task"] = slug(st["task"]["id"], 63)
        save(st)
    try:
        if not fixed:
            g.run(["iam", "service-accounts", "create", sa_name, f"--display-name=amux box {box_id}",
                   f"--description=goal: {a.goal[:200]}"])
        for gr in grants:
            if gr["kind"] != "github":   # a GitHub grant is a token the box gets after it is up
                g.run(grant_args(gr, f"serviceAccount:{sa}", "add", g.project))
        # The Tailscale key never rides in instance metadata (anyone who can read the project's
        # metadata, and every process on the box, could read it there). It goes to the box over
        # the IAP SSH session's stdin once the box answers (tailscale_join below).
        ts = None if a.dry_run else tailscale_key(ttl, box_id)
        st["transport"] = "iap"
        script = box_dir() / f"{box_id}.startup.sh"
        script.write_text(STARTUP)
        meta = {"enable-oslogin": "TRUE", "block-project-ssh-keys": "TRUE",
                "amux-box-idle-min": env("AMUX_BOX_IDLE_MIN", "30")}
        goal_file = box_dir() / f"{box_id}.goal.txt"
        goal_file.write_text(a.goal)
        from_file = f"startup-script={script},amux-box-goal={goal_file}"
        if not a.bare:
            # The amux.io/start path: cloud-init writes /etc/amux/standalone.env (the owner login as
            # a scrypt hash, never the password) and runs worker.mjs's BOOT. bootstrap.sh rides as
            # metadata because GCP has no amux golden image to carry it.
            login = write_login(box_id)
            ud = box_dir() / f"{box_id}.user-data"
            fd = os.open(ud, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            with os.fdopen(fd, "w") as f:
                f.write(user_data(scrypt_hash(login["password"]), login["email"]))
            bs = box_dir() / f"{box_id}.bootstrap.sh"
            bs.write_bytes(repo_bytes("cloud/desktop/bootstrap.sh"))
            from_file += f",user-data={ud},amux-bootstrap={bs}"
            st["owner_login"] = {"email": login["email"], "file": str(login_path(box_id))}
        rm_tags = ",".join(t.strip() for t in env("AMUX_BOX_RM_TAGS").split(",") if t.strip())
        create = ["compute", "instances", "create", box_id, f"--zone={g.zone}", f"--machine-type={machine}", "--no-address",
                  f"--network={env('AMUX_BOX_NETWORK', 'default')}", f"--tags={env('AMUX_BOX_TAG', 'amux-box')}",
                  "--labels=" + ",".join(f"{k}={v}" for k, v in labels.items()),
                  f"--service-account={sa}", "--scopes=cloud-platform",
                  "--metadata=" + ",".join(f"{k}={v}" for k, v in meta.items()),
                  f"--metadata-from-file={from_file}",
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
            st["error"] = str(e)[:2000]   # the box record keeps why it failed, for `amux box ls` and the next try
            save(st)
            teardown(st, "create_failed")
        return 1
    if a.dry_run:
        say("dry-run: " + ("a bare box: no host provisioning" if a.bare else
                           "then the amux.io/start boot (standalone.env, BOOT, AMUX_PRIVATE=1), the move bundle, "
                           f"{len(local_claude_pairs())} Claude account sign-in(s)"))
        return 0
    st["state"] = "running"
    every = env("AMUX_BOX_REAP_EVERY", "every 5m")
    every = every if every.startswith("every ") else "every " + every
    me = Path(__file__).resolve()
    code, body = amux_api("POST", "/api/schedules", {
        "title": f"amux box reaper: {box_id}", "session": owner, "kind": "shell",
        "command": reaper_command(box_id), "schedule_expr": every,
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
    if ts:
        tailscale_join(g, st, ts)
        ts = None
    say(f"connect: amux box ssh {box_id}" + ("   (Tailscale)" if st["transport"] == "tailscale" else "   (IAP tunnel, OS Login)"))
    say(f"ends: TTL at {dt.datetime.fromtimestamp(now + ttl, dt.timezone.utc):%Y-%m-%d %H:%MZ}"
        + (", or when its check passes" if check else "") + f", or after {env('AMUX_BOX_IDLE_MIN', '30')} min idle")
    if a.bare:
        say("host: bare (no amux, no CLIs, no configuration); `amux box provision` makes it a host later")
        return 0
    return 0 if provision(g, st, a) else 5


TAILSCALE_JOIN = (
    "sudo sh -c 'umask 077; k=$(mktemp); cat > $k; "
    "command -v tailscale >/dev/null || curl -fsSL https://tailscale.com/install.sh | sh >/dev/null 2>&1; "
    "tailscale up --auth-key=file:$k --hostname=$(hostname) --ssh; rc=$?; rm -f $k; "
    "[ $rc = 0 ] && logger -t amux-box verdict=box_tailscale_joined; exit $rc'"
)


def tailscale_join(g, st, key) -> bool:
    """Join the tailnet with a one-time key sent on the IAP SSH session's stdin, then switch the
    box's transport to Tailscale. Until it joins, the box stays on IAP and says so."""
    deadline = time.time() + int(env("AMUX_BOX_SSH_WAIT_S", "300"))
    while True:
        rc, _, err = on_box(g, st, "true", timeout=90)
        if rc == 0 or time.time() >= deadline:
            break
        time.sleep(10)
    if rc == 0:
        rc, out, err = on_box(g, st, TAILSCALE_JOIN, stdin=key + "\n", timeout=300)
    if rc == 0:
        st["transport"] = "tailscale"
        say(f"verdict=box_tailscale_joined id={st['id']} (key sent over IAP SSH stdin, never metadata)")
    else:
        say(f"WARN verdict=box_tailscale_join_failed id={st['id']}: staying on IAP: {err.strip()[-200:]}")
    save(st)
    return rc == 0


def instance(g, st):
    if is_modal(st):
        try:
            v = modal_call(["status", st["sandbox_id"]], timeout=120)
        except RuntimeError:
            return None
        return {"status": "RUNNING"} if v.get("running") else None
    if is_aws(st):
        return aws_helper().instance(st, sys.modules[__name__])
    return g.json(["compute", "instances", "describe", st["id"], f"--zone={st['zone']}"])


MODAL_SIZES = {"xs": (1, 2048), "s": (2, 4096), "m": (4, 16384), "hm": (4, 32768), "l": (8, 32768), "lm": (8, 65536), "xl": (16, 65536), "2xl": (32, 131072)}


# Modal's list prices, read from modal.com/pricing on 2026-12-26: Sandbox CPU and memory by the hour, and GPUs at
# the Functions price, since that page gives none for Sandboxes. Without them every Modal box was "unmeasured" and
# no limit saw it: 2026-12-21 came to about 176 USD under a limit of 50. AMUX_BOX_MODAL_RATES replaces them.
MODAL_LIST = {"cpu": 0.1419, "gib": 0.024, "gpu": {"T4": 0.54, "L4": 0.7416, "A10": 0.99, "A10G": 0.99, "A100": 2.1888,
                                                   "A100-40GB": 2.1888, "A100-80GB": 2.6892, "H100": 4.2912}}


def modal_quote(cpu, mem_mb, gpu):
    """Modal bills per second of CPU, memory and GPU. AMUX_BOX_MODAL_RATES gives the hourly rates
    (cpu_core_hour,mem_gib_hour[,gpu_hour]), else its list prices are used. A GPU with neither is unmeasured."""
    rates = [x.strip() for x in env("AMUX_BOX_MODAL_RATES").split(",") if x.strip()]
    source = "AMUX_BOX_MODAL_RATES"
    if len(rates) < 2:
        rates, source = [MODAL_LIST["cpu"], MODAL_LIST["gib"]], "Modal's list price, 2026-12-26"
    n, kind = 0, ""
    if gpu:
        kind, _, count = gpu.upper().partition(":")
        n = int(count) if count.isdigit() else 1
        if len(rates) < 3:
            if kind not in MODAL_LIST["gpu"]:
                return {"measured": False, "why_unmeasured": f"no price known for GPU {gpu}: set AMUX_BOX_MODAL_RATES="
                                                             "<cpu core-hour>,<GiB-hour>,<GPU-hour> from modal.com/pricing"}
            rates = rates[:2] + [MODAL_LIST["gpu"][kind]]
    usd = cpu * float(rates[0]) + mem_mb / 1024 * float(rates[1]) + (float(rates[2]) * n if gpu else 0)
    return {"measured": True, "usd_hour": round(usd, 4), "source": source, "cpu": cpu, "memory_mb": mem_mb, "gpu": gpu or ""}


def machine_price(rec) -> float | None:
    """USD an hour of a box from its record or receipt; a Modal one made before it had a price is priced by its size."""
    v = rec.get("usd_hour")
    if v is None:
        v = (rec.get("quote") or {}).get("usd_hour")
    m = re.match(r"modal (\d+) CPU / (\d+) GiB(?: / (\S+))?", rec.get("machine") or "")
    if v is None and m:
        v = modal_quote(int(m[1]), int(m[2]) * 1024, m[3] or "").get("usd_hour")
    return None if v is None else float(v)


def spent_today(now=None, only=None) -> dict:
    """What boxes cost today, in every cloud: what ended ones used since midnight here, what running ones have used,
    and what running ones may still use before midnight or their end, whichever is first. `only` picks records."""
    now = now or time.time()
    midnight = dt.datetime.fromtimestamp(now).replace(hour=0, minute=0, second=0, microsecond=0).timestamp()
    tomorrow = (dt.datetime.fromtimestamp(midnight) + dt.timedelta(days=1)).timestamp()
    out = {"used": 0.0, "committed": 0.0, "live": 0, "ended": 0, "unpriced": [], "resets": tomorrow}
    ended = set()
    try:
        lines = (box_dir() / "receipts.jsonl").read_text().splitlines()
    except OSError:
        lines = []
    for line in lines:
        try:
            r = json.loads(line)
            start, end = float(r["started"]), float(r["ended"])
        except (ValueError, KeyError, TypeError):
            continue
        ended.add(r.get("id"))
        if end <= midnight or (only and not only(r)):
            continue
        out["ended"] += 1
        price = machine_price(r)
        if price is None:
            out["unpriced"].append(r.get("id"))
        else:
            out["used"] += price * (min(end, now) - max(start, midnight)) / 3600
    for b in box_records():
        # A record whose time is up is over, whatever its state says: its cloud ended it then.
        if b["id"] in ended or b.get("state") not in ("running", "creating") or b["expires"] <= midnight or (only and not only(b)):
            continue
        price = machine_price(b)
        stop = min(b["expires"], tomorrow)
        out["live"] += stop > now
        if price is None:
            out["unpriced"].append(b["id"])
            continue
        out["used"] += price * max(0, min(now, stop) - max(b["created"], midnight)) / 3600
        out["committed"] += price * max(0, stop - now) / 3600
    out["used"], out["committed"] = round(out["used"], 2), round(out["committed"], 2)
    return out


_SPEND_LOCK = None


def spend_lock():
    """Held from the check until the new box has its record, so two starts at once cannot each fit in what is left."""
    global _SPEND_LOCK
    box_dir().mkdir(parents=True, exist_ok=True)
    f = open(box_dir() / ".spend.lock", "a")
    for _ in range(120):
        try:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            _SPEND_LOCK = f
            return True
        except OSError:
            time.sleep(0.5)
    f.close()
    return False


def spend_unlock():
    global _SPEND_LOCK
    if _SPEND_LOCK:
        _SPEND_LOCK.close()
        _SPEND_LOCK = None


def day_limit_ok(owner, q, ttl_s, provider) -> bool:
    """The day's limit over every cloud (AMUX_BOX_FLEET_USD_DAY_MAX). The box counts for all it could cost before
    midnight. One whose price nobody knows is refused, since no limit can hold it."""
    raw = env("AMUX_BOX_FLEET_USD_DAY_MAX")
    if not raw:
        say("verdict=box_day_limit_unset (AMUX_BOX_FLEET_USD_DAY_MAX is not set)")
        return True
    try:
        limit = float(raw)
    except ValueError:
        say(f"WARN verdict=box_refused_day_limit_unreadable value={raw[:40]!r}")
        return False
    if not q.get("measured"):
        say(f"WARN verdict=box_refused_unpriced owner={owner} provider={provider}: {q.get('why_unmeasured', 'its price could not be read')}")
        return False
    if not spend_lock():
        say("WARN verdict=box_refused_spend_busy: another box start held the spending record for 60 s; try again")
        return False
    now = time.time()
    t = spent_today(now)
    want = q["usd_hour"] * min(ttl_s, t["resets"] - now) / 3600
    total = t["used"] + t["committed"] + want
    line = (f"owner={owner} provider={provider} used={t['used']:.2f} running_may_use={t['committed']:.2f} this_box={want:.2f} "
            f"limit={limit:.2f} live={t['live']} unpriced={len(t['unpriced'])}")
    if total > limit:
        spend_unlock()
        say(f"WARN verdict=box_refused_day_limit {line}")
        say(f"Boxes may cost {limit:.2f} USD today and this one could take that to {total:.2f}. Use a shorter --ttl or a smaller "
            "--size, wait for midnight, or ask the owner to raise AMUX_BOX_FLEET_USD_DAY_MAX.")
        return False
    say(f"verdict=box_day_limit_ok {line}")
    return True


def cap_ok(owner, usd_day, provider) -> bool:
    cap = env("AMUX_BOX_CAP_CHECK")
    if not cap:
        say("verdict=box_cap_unchecked (AMUX_BOX_CAP_CHECK is not set)")
        return True
    r = subprocess.run(["bash", "-c", cap], capture_output=True, text=True, timeout=120,
                       env={**scope_env(), **os.environ, "AMUX_BOX_OWNER": owner, "AMUX_BOX_USD_DAY": str(usd_day or ""),
                            "AMUX_BOX_PROVIDER": provider})
    if r.returncode != 0:
        say(f"verdict=box_refused_over_cap owner={owner} exit={r.returncode}")
        say((r.stdout + r.stderr).strip()[-800:])
        return False
    say(f"verdict=box_cap_ok owner={owner}")
    return True


def cmd_up_modal(a):
    """A box on Modal: the same goal, TTL, idle stop, reaper, receipt, settings copy, files and
    GitHub grant as on Google Cloud. Google Cloud grants (bucket, registry, secret, role) do not
    apply and are refused."""
    owner = slug(a.owner or env("AMUX_SESSION"), 50)
    if owner == "unknown":
        raise SystemExit("amux box: no owner (run it from a worker, or pass --owner)")
    grants = [parse_grant(x) for x in a.grant]
    cloud = [x for x in grants if x["kind"] != "github"]
    if cloud:
        raise SystemExit("amux box: on Modal only github: grants apply (bucket, registry, secret and role are "
                         "Google Cloud grants); refused: " + ", ".join(grant_label(x) for x in cloud))
    if a.bare:
        raise SystemExit("amux box: a Modal box is always an amux host (--bare is Google Cloud only)")
    ttl = parse_ttl(a.ttl)
    cpu, mem = MODAL_SIZES.get(a.size, MODAL_SIZES["m"])
    gpu = env("AMUX_BOX_MODAL_GPU") if a.size in ("gpu",) else ""
    q = modal_quote(cpu, mem, gpu)
    usd_day = round(q["usd_hour"] * 24, 2) if q.get("measured") else None
    if not cap_ok(owner, usd_day, "modal") or not (a.dry_run or day_limit_ok(owner, q, ttl, "modal")):
        return 3
    check = a.check if a.check is not None else env("AMUX_GOAL_CHECK")
    box_id = f"box-{slug(owner, 30)}-{secrets.token_hex(3)}"
    now = int(time.time())
    idle_s = int(env("AMUX_BOX_IDLE_MIN", "30")) * 60
    st = {"id": box_id, "owner": owner, "goal": a.goal, "check": check or "", "cwd": os.getcwd(), "provider": "modal",
          "goal_agent": "" if a.no_worker else (a.agent or env("AMUX_BOX_AGENT", "codex")),
          "check_on_box": a.check_on_box or "", "goal_workdir": a.workdir or "",
          "transport": "modal", "machine": f"modal {cpu} CPU / {mem // 1024} GiB" + (f" / {gpu}" if gpu else ""),
          "spot": False, "ttl_s": ttl, "created": now, "expires": now + ttl, "grants": grants, "quote": q,
          "state": "creating", "bare": False, "with_data": bool(a.with_data), "project": "", "zone": "modal", "account": ""}
    if a.dry_run:
        say(f"dry-run: a Modal sandbox ({st['machine']}) for {ttl // 3600} h, idle stop {idle_s // 60} min")
        return 0
    box_task(st, getattr(a, "task", "") or "")
    save(st)
    login = write_login(box_id)
    st["owner_login"] = {"email": login["email"], "file": str(login_path(box_id))}
    try:
        v = modal_call(["create"], stdin=json.dumps({"id": box_id, "ttl_s": ttl, "idle_s": idle_s, "cpu": cpu, "memory_mb": mem,
                                                     "gpu": gpu, "owner_email": login["email"],
                                                     "owner_hash": scrypt_hash(login["password"]),
                                                     "tags": {"amux-box": box_id, "owner": st["owner"], "task": st["task"].get("id", ""),
                                                              "goal": st["goal"][:200]}}), timeout=1200)
    except RuntimeError as e:
        say(f"WARN verdict=box_create_failed id={box_id} error={e}")
        st["state"], st["error"] = "failed", str(e)[:2000]
        save(st)
        # The card filed for it goes back to todo with why, never left in doing (review F1).
        box_task_close(st, f"amux box {box_id} could not be created: {str(e)[:400]}", "create_failed")
        return 1
    st.update({"sandbox_id": v["sandbox_id"], "url": v["url"], "image_id": v["image_id"], "state": "running",
               # The Box tab reaches it through this relay (box_ui.rs runs `ui_tunnel`, {port} filled in).
               "ui_tunnel": f"exec python3 {shlex.quote(str(Path(__file__).resolve()))} ui-relay {box_id} {{port}}"})
    save(st)
    say(f"verdict=box_up id={box_id} owner={owner} provider=modal sandbox={v['sandbox_id']} image={v['image_id']}"
        f"{' (reused)' if v.get('image_reused') else ' (built)'} ttl={ttl / 3600:g}h")
    say("cost: " + (f"{q['usd_hour']:.3f} USD/h, at most {q['usd_hour'] * ttl / 3600:.2f} USD" if q.get("measured")
                    else f"price unmeasured ({q['why_unmeasured']})"))
    start_reaper(st, "Modal still ends it at its timeout")
    say(f"ends: Modal timeout in {ttl / 3600:g} h" + (", or when its check passes" if check else "")
        + f", or after {idle_s // 60} min idle")
    return 0 if provision(Gcloud(), st, a, only=None) else 5


def reaper_command(box_id):
    """The reaper's shell command. The scheduler runs it with the server's environment, not the
    caller's, so it names the folder this box's record is in and the Modal profile it was made
    with. A box made with AMUX_BOX_DIR set inline had a reaper that read the default folder, found
    no record and failed, paging its owner (2026-12-26, a Modal box: "amux box: no box ...")."""
    pin = [f"AMUX_BOX_DIR={shlex.quote(str(box_dir()))}"]
    if os.environ.get("MODAL_PROFILE", "").strip():
        pin.append(f"MODAL_PROFILE={shlex.quote(os.environ['MODAL_PROFILE'].strip())}")
    return f"env {' '.join(pin)} python3 {shlex.quote(str(Path(__file__).resolve()))} reap {box_id}"


def drop_reapers_of(box_id) -> list:
    """Delete every schedule whose command reaps this box; returns the ids deleted."""
    code, body = amux_api("GET", "/api/schedules")
    if not 200 <= code < 300:
        return []
    try:
        rows = json.loads(body)
    except ValueError:
        return []
    rows = rows.get("schedules", []) if isinstance(rows, dict) else rows
    gone = []
    for r in rows:
        if (r.get("command") or "").rstrip().endswith(f" reap {box_id}") and r.get("id"):
            c, _ = amux_api("DELETE", f"/api/schedules/{r['id']}")
            if 200 <= c < 300:
                gone.append(r["id"])
    return gone


def start_reaper(st, otherwise):
    every = env("AMUX_BOX_REAP_EVERY", "every 5m")
    every = every if every.startswith("every ") else "every " + every
    code, body = amux_api("POST", "/api/schedules", {
        "title": f"amux box reaper: {st['id']}", "session": st["owner"], "kind": "shell",
        "command": reaper_command(st["id"]), "schedule_expr": every,
        "until": dt.datetime.fromtimestamp(st["expires"] + 3600, dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")})
    if 200 <= code < 300:
        st["reaper"] = json.loads(body).get("id")
        say(f"verdict=box_reaper_scheduled schedule={st['reaper']} {every}")
    else:
        say(f"WARN verdict=box_reaper_unscheduled http={code}: {otherwise}. {body[:200]}")
    save(st)


def cmd_reap(a):
    if not state_path(a.id).exists():
        # Nothing left to reap: the record is gone, so is the box (`down` writes the record before
        # it ends). Failing here paged the owner every few minutes; the reaper removes itself.
        gone = drop_reapers_of(a.id)
        say(f"WARN verdict=box_record_missing id={a.id} dir={box_dir()}: no record, nothing to reap; "
            f"removed reaper schedule(s) {', '.join(gone) or 'none found'}")
        return 0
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
    elif st.get("check_on_box") or (st.get("goal_agent") and not st.get("check")):
        relay_outbox(g, st)
        # One call checks and reads the result (review F1): a dropped connection between a passing
        # check and a separate read must not end the box as goal_met with the result lost.
        probe = (f"{st['check_on_box']} && {{ cat ~/{DONE_FILE} 2>/dev/null; true; }}" if st.get("check_on_box")
                 else f"test -s ~/{DONE_FILE} && cat ~/{DONE_FILE}")
        rc, out, err = on_box(g, st, "sudo -u amux -H bash -lc " + shlex.quote(probe), timeout=300)
        st["last_check"] = {"at": now, "exit": rc, "out": (out + err).strip()[-300:], "on_box": True}
        save(st)
        if rc == 0 and (st.get("check_on_box") or out.strip()):
            st["result"] = out.strip() or None
            if st.get("pr_via_here"):
                prs = open_box_prs(g, st)
                if prs:
                    st["result"] = ((st["result"] or "") + "\n" + "\n".join(prs)).strip()
            relay_outbox(g, st)
            why = "goal_failed" if (st.get("result") or "").startswith("FAILED:") else "goal_met"
    elif st.get("check"):
        if st.get("goal_agent"):
            relay_outbox(g, st)
        r = subprocess.run(["bash", "-c", st["check"]], cwd=st.get("cwd") or None, capture_output=True, text=True, timeout=540)
        st["last_check"] = {"at": now, "exit": r.returncode, "out": (r.stdout + r.stderr).strip()[-300:]}
        save(st)
        if r.returncode == 0:
            why = "goal_met"
    if not why and inst.get("status") == "RUNNING" and any(x["kind"] == "github" for x in st.get("grants", [])):
        gok, gline = github_grant_push(g, st)
        if "token on the box" in gline or not gok:
            say(("verdict=box_github_renewed " if gok else "WARN verdict=box_github_renew_failed ") + f"id={st['id']} {gline}")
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
    # A second pass over a box whose cleanup did not finish: the machine is already gone, so it
    # ended when the first receipt says, for that reason. Taking "now" wrote 152.52 h for a box
    # that ran 0.22 h (2026-12-21, box-amux-cloud-46874b).
    first = st.get("receipt") or {}
    if inst is None and first.get("ended"):
        started, stopped, why = first["started"], first["ended"], first["why"]
    if st.get("goal_agent") and not st.get("worker_screen") and (is_modal(st) or inst is not None):
        try:
            rc_, out_, _ = on_box(g, st, "sudo -u amux -H bash -lc " + shlex.quote(
                f"tmux capture-pane -p -t amux-{GOAL_WORKER} -S -80 2>/dev/null | grep -v '^\\s*$' | tail -40"), timeout=60)
            st["worker_screen"] = out_[-4000:] if rc_ == 0 else None
        except Exception:  # noqa: BLE001 - evidence is best effort; teardown must go on
            st["worker_screen"] = None
    if is_modal(st):
        try:
            modal_call(["terminate", st["sandbox_id"]], timeout=180)
            # Terminating takes a few seconds; one immediate check read "still running" on a box that
            # stopped moments later (2026-12-15, box-amux-cloud-46874b).
            for _ in range(9):
                if not (modal_call(["status", st["sandbox_id"]], timeout=120) or {}).get("running"):
                    break
                time.sleep(10)
            else:
                errors.append("modal sandbox still running 90 s after terminate")
        except RuntimeError as e:
            errors.append(f"modal sandbox: {e}")
    elif is_aws(st):
        errors += aws_helper().end(st, inst, sys.modules[__name__])
    elif inst is not None:
        try:
            g.run(["compute", "instances", "delete", st["id"], f"--zone={st['zone']}"])
        except RuntimeError as e:
            errors.append(f"instance: {e}")
    left = drop_xfer_bucket(g, st)
    if left:
        errors.append(f"transfer bucket {st.get('xfer_bucket')}: {left}")
    member = f"serviceAccount:{st.get('service_account')}"
    for gr in st.get("grants", []) if is_gcp(st) else []:
        if gr["kind"] == "github":
            continue   # its token lived only on the box, which is gone, and expires within the hour
        try:
            g.run(grant_args(gr, member, "remove", st["project"]))
        except RuntimeError as e:
            errors.append(f"grant {gr}: {e}")
    try:
        if not st.get("fixed_account") and is_gcp(st):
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
               "grants": [grant_label(gr) for gr in st.get("grants", [])],
               **({"result": st["result"][:2000]} if st.get("result") else {}),
               **({"worker_screen": st["worker_screen"]} if st.get("worker_screen") else {}),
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
    if st.get("result"):
        line += " Result: " + st["result"][:600]
    box_task_close(st, line, why)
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
    # The access-configs listing reads "0/" on a box with no address too (seen on a real box,
    # 2026-12-14); the external-ip value is what is empty there.
    "curl -sf -m 2 -H 'Metadata-Flavor: Google' "
    "http://metadata.google.internal/computeMetadata/v1/instance/network-interfaces/0/access-configs/0/external-ip "
    "| grep -q . && echo external_ip=present || echo external_ip=none; "
    "test -z \"$(ls /home/*/.ssh/authorized_keys 2>/dev/null | xargs -r cat 2>/dev/null | grep -vE 'google| box-[a-z0-9-]+$')\" && echo static_keys=none"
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
    if is_modal(st):
        return verify_modal(a, g, st, inst, checks, check)
    if inst is None:
        check("instance exists", False, "not found: it ended or was never made")
    elif is_aws(st):
        aws_helper().cloud_checks(st, inst, check, sys.modules[__name__])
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
    member = f"serviceAccount:{st.get('service_account')}"
    for gr in st.get("grants", []) if is_gcp(st) else []:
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
            if is_gcp(st):   # it asks Google's metadata service, which would read "none" anywhere else
                check("the box sees no public IP", "external_ip=none" in out)
            check("no SSH key on the box but its own" if is_aws(st) else "no static SSH keys on the box", "static_keys=none" in out)
            if host:
                providers = host_checks(out, st, check)
                try:
                    with Forward(g, st, 443) as port:
                        stt = door_status(port)
                except RuntimeError as e:
                    stt = {"measured": False, "why_unmeasured": str(e)}
                st["door_status"] = stt
                check("door ready over the tunnel (/_door/status, the amux.io/start check)", door_ready(stt, is_modal(st)),
                      f"commit {stt.get('live_commit') or '-'}, dashboard {stt.get('dashboard')}, update verdict "
                      f"{stt.get('verdict') or '-'}" + (f" ({stt['why_unmeasured']})" if stt.get("why_unmeasured") else ""))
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
           "host": host, "providers": providers, "door_status": st.get("door_status") if host else None, "at": int(time.time())}
    st["last_verify"] = res
    save(st)
    if a.json:
        say(json.dumps(res))
    else:
        for c in checks:
            say(f"{'PASS' if c['ok'] else 'FAIL'}  {c['name']}" + (f"  ({c['detail']})" if c["detail"] else ""))
        say(f"verdict=box_verified id={st['id']} ok={ok} checks={len(checks)}")
    return 0 if ok else 1


def verify_modal(a, g, st, inst, checks, check):
    """`amux box verify` for a Modal box (land review F2: the Google Cloud checks read a service
    account and instance metadata a sandbox does not have). What a Modal box promises: it runs, its
    one address answers only through the door, and it is this amux with the providers signed in."""
    providers = {"measured": False, "why_unmeasured": "the box is not running"}
    check("sandbox running", inst is not None, st.get("sandbox_id", ""))
    if inst is not None:
        stt = door_status(st.get("url", ""))
        st["door_status"] = stt
        check("door ready (/_door/status)", door_ready(stt, True), f"commit {stt.get('live_commit') or '-'}, dashboard {stt.get('dashboard')}")
        try:
            ctx = ssl.create_default_context()
            with urllib.request.urlopen(st["url"].rstrip("/") + "/api/sessions", context=ctx, timeout=15) as r:
                code = r.status
        except urllib.error.HTTPError as e:
            code = e.code
        except Exception as e:  # noqa: BLE001 - said as the detail
            code = f"unreachable: {str(e)[:80]}"
        check("a request that has not signed in is refused", code in (401, 403), f"/api/sessions answered {code}")
        if not a.no_ssh:
            rc, out, err = on_box(g, st, "bash -s", stdin=VERIFY_HOST, timeout=180)
            check("reachable over modal exec", rc == 0, (err.strip()[-200:] if rc else "ok"))
            if rc == 0:
                providers = host_checks(out, st, check)
    if st.get("provision"):
        failed = st["provision"].get("failed") or []
        check("host provisioning completed", not failed, ("failed: " + ",".join(failed)) if failed else ",".join(st["provision"].get("steps", {})))
    ok = bool(checks) and all(c["ok"] for c in checks)
    res = {"id": st["id"], "ok": ok, "measured": True, "n_considered": len(checks), "checks": checks, "host": True,
           "provider": "modal", "providers": providers, "door_status": st.get("door_status"), "at": int(time.time())}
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
#   .amux/amux.env           global scope layer (Scope tab, global): allowlisted keys only
#   .amux/env/*.env          group scope layers: allowlisted keys only
#   .amux/skills/**          skills the server seeds into workers
#   .claude/CLAUDE.md        Claude Code's global instructions
#   .claude/commands/**      Claude Code slash commands
#   .claude/skills/**        Claude Code skills
#   .claude/agents/**        Claude Code subagents
#   .gemini/settings.json    Gemini CLI settings (auth type, model); no credential in it
#   .gemini/GEMINI.md        Gemini CLI's global instructions
#   .codex/config.toml       only the CODEX_KEYS lines; the rest names paths and hooks on this Mac
# Any of these files whose name or content looks like a credential stays here (file_secret_reason).
# Plus server.env (allowlisted keys only, copy_verdict, merged into the box's own) and PREFS_ALLOW.
#
# Not copied, on purpose:
#   .amux/sessions/*.env     worker env files: the box starts with no workers
#   .amux/amux.db*, board.db the database file itself. Rows move only through the move bundle,
#                            and for a box only the settings-type ones (`amux export --no-workers
#                            --settings-only`: skins, board columns, skills); CRM, calendar and
#                            journal go only with `amux box up --with-data`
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

# server.env and scope-file keys reach a box only through this ALLOWLIST (security review
# 2026-12-14: the earlier denylist let 64 of 96 real keys through, cloud and ops tokens among them).
# A key not allowed here stays on this machine unless `--include-key KEY` (or
# AMUX_BOX_CONFIG_INCLUDE) names it.
#
# 1. Model-provider credentials: the one kind of secret a box needs to be this amux.
PROVIDER_KEYS = ("ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY", "XAI_API_KEY")
# 2. Their non-secret settings, as the server reads them (session_verbs.rs, worker launch).
PROVIDER_SETTINGS = ("ANTHROPIC_API_BASE", "ANTHROPIC_BASE_URL", "GOOGLE_GENAI_USE_VERTEXAI", "GOOGLE_CLOUD_PROJECT",
                     "GOOGLE_CLOUD_LOCATION")
# 3. amux and agent behaviour settings by prefix, when the name is not secret-, identity- or
#    host-shaped (the rules below) and the value is not a path on this machine.
SETTING_PREFIXES = ("AMUX_", "CC_", "CLAUDE_CODE_")
SETTING_KEYS = ("RUST_LOG",)
# A setting-prefixed name that looks like a credential never qualifies by prefix.
SECRET_NAME = re.compile(r"TOKEN|SECRET|PASSW|PASS$|_PASS_|KEY|CREDENTIAL|AUTH|COOKIE|PRIVATE|SESSION_ID|BEARER", re.I)
# Nor one naming a person or an account.
IDENTITY_NAME = re.compile(r"EMAIL|PHONE|USER_ID|USERNAME|_LOGIN|ACCOUNT|HANDLE", re.I)
# Settings that describe THIS machine, so they would be wrong or harmful on a box.
HOST_ONLY = {
    "AMUX_PUBLIC_URL": "this machine's address: links made on the box would point here",
    "AMUX_OAUTH_ORIGIN": "this machine's address for connector sign-in callbacks",
    "AMUX_APPS_URL": "this machine's apps origin",
    "AMUX_RS_BIND": "the box binds 127.0.0.1 itself",
    "AMUX_RS_PORT": "the box serves on 8824",
    "AMUX_REPO_DIR": "a checkout on this machine",
    "AMUX_IOS_WEBDRIVER_PORT": "a device attached to this machine",
    "AMUX_TUNNEL_MCP": "this machine's tunnel",
    "AMUX_URGENT_SMS": "urgent owner alerts are sent from this machine only",
    "AMUX_URGENT_PUSH": "urgent owner alerts are sent from this machine only",
    "AMUX_S3_BUCKET": "the calendar feed has one writer (this machine)",
    "AMUX_S3_REGION": "the calendar feed has one writer (this machine)",
    "AMUX_GCAL_ID": "calendar sync runs on this machine only",
    "AMUX_TRUST_TAILNET_OWNER": "trusts this machine's tailnet",
    "CLAUDE_CODE_OAUTH_TOKEN": "a fixed token pins every worker to one account; rotation owns the box's login",
}
HOST_ONLY_PREFIXES = (("AMUX_BOX_", "box settings make boxes; a box does not make boxes"),
                      ("AMUX_VAPID_", "web push identity of this machine"),
                      ("AMUX_CLOUD_", "this machine's identity to amux Cloud"))


# Prefs are mostly state (nudge markers, dedupe fingerprints, window layouts). These are settings.
PREFS_ALLOW = ("helper_model", "auto_compact_enabled", "auto_compact_threshold", "rate_limit_action",
               "resume_mode_action", "yolo_default", "outcome_defaults", "ui_theme", "hotkeys",
               "dictation_settings", "board_autotask", "auto_resume_summary", "peek_tab_layout", "ui_chips")
# Grok is left off boxes (owner, 2026-12-14: "Forget grok in box"): its CLI signs in by browser
# OAuth and there is no key to copy, so a box would carry it installed and signed out.
PROVIDERS = ("claude", "codex", "gemini")
# gcloud's own chatter on stderr, which must never stand in for the box's error.
GCLOUD_NOISE = re.compile(r"NumPy|performance of the tunnel|using-tcp-forwarding|^WARNING:\s*$|^\s*$")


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


def copy_verdict(key: str, value: str, include: set):
    """(copied?, why) for one env key. Allowlist: anything not allowed here stays."""
    if key in include:
        return True, "named by --include-key"
    if key in PROVIDER_KEYS:
        return True, "model-provider key"
    if key in PROVIDER_SETTINGS:
        return True, "model-provider setting"
    if key in HOST_ONLY:
        return False, HOST_ONLY[key]
    for pre, why in HOST_ONLY_PREFIXES:
        if key.startswith(pre):
            return False, why
    if SECRET_NAME.search(key):
        return False, "credential-shaped name (not a model-provider key)"
    if IDENTITY_NAME.search(key):
        return False, "names a person or an account"
    if value.startswith(("/Users/", "~/", "/home/", str(local_home()) + "/")):
        return False, "a path on this machine"
    if key.startswith(SETTING_PREFIXES) or key in SETTING_KEYS:
        return True, "amux behaviour setting"
    return False, "not on the box allowlist (an integration or tool setting)"


def deny_reason(key: str, value: str, include: set):
    ok, why = copy_verdict(key, value, include)
    return None if ok else why


# Files copied by CONFIG_FILES are instructions and settings, but a skill or command folder can
# hold anything. A file is left here when its name or its content looks like a credential.
SECRET_FILE_NAME = re.compile(r"(^|/)(\.env[^/]*|.*\.(pem|key|p12|pfx|keystore)|.*(credential|secret|token|passw|auth\.json|cookies?)[^/]*)$", re.I)
SECRET_CONTENT = re.compile(
    rb"sk-ant-[A-Za-z0-9_\-]{20,}|sk-(proj-)?[A-Za-z0-9_\-]{20,}|AKIA[0-9A-Z]{16}|ASIA[0-9A-Z]{16}|AIza[0-9A-Za-z_\-]{35}"
    rb"|gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,}|xox[abprs]-[A-Za-z0-9\-]{10,}|xai-[A-Za-z0-9]{20,}"
    rb"|-----BEGIN [A-Z ]*PRIVATE KEY-----|\"private_key\"\s*:|(?i:[A-Za-z_]*(token|secret|passw(or)?d|key)\s*[=:]\s*['\"]?[A-Za-z0-9_\-+/=]{16,})")


def file_secret_reason(rel: str, data: bytes):
    if SECRET_FILE_NAME.search(rel):
        return "credential-shaped file name"
    if SECRET_CONTENT.search(data):
        return "content looks like a credential"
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


def guest_config(include: set) -> dict:
    """What a box in somebody else's cloud gets of this server's: nothing but the keys named for it, by the
    place (`keys`: their name on the box -> the name in server.env here) or --include-key. Our model keys,
    sign-ins, instructions and settings stay here."""
    have = {k: v for k, _, v in parse_env_text((local_home() / ".amux" / "server.env").read_text(errors="replace"))} \
        if (local_home() / ".amux" / "server.env").exists() else {}
    want = {**{k: k for k in include}, **_PLACE["keys"]}
    denied = {k: f"{src} is not in server.env" for k, src in want.items() if not have.get(src)}
    buf = io.BytesIO()
    tarfile.open(fileobj=buf, mode="w:gz").close()
    return {"tar": buf.getvalue(), "server_env": {k: have[src] for k, src in want.items() if have.get(src)}, "prefs": {}, "prefs_read": True,
            "denied": denied, "files": 0, "skipped": []}


def guest() -> bool:
    """A box in a cloud that is not ours (a place without "ours": true)."""
    return bool(_PLACE) and not _PLACE["ours"]


def collect_config(include: set) -> dict:
    if guest():
        return guest_config(include)
    return _collect_config(include)


def _collect_config(include: set) -> dict:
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
                else:
                    why = file_secret_reason(r, data)
                    if why:
                        skipped.append(f"{r} ({why})")
                        continue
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
    if is_modal(st):
        return modal_python() + [modal_helper(), "exec", st["sandbox_id"], "--", command]
    if is_aws(st):
        return aws_helper().ssh(st, sys.modules[__name__]) + [command]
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
if os.path.isdir("/run/systemd/system"):
    e = dict(os.environ, XDG_RUNTIME_DIR=f"/run/user/{uid}", DBUS_SESSION_BUS_ADDRESS=f"unix:path=/run/user/{uid}/bus")
    r = subprocess.run(["systemctl", "--user", "restart", "amux-server.service"], env=e, capture_output=True, text=True)
    out["server_restart"] = "ok" if r.returncode == 0 else "failed: " + r.stderr.strip()[-200:]
else:
    # A Modal box has no systemd (cloud/modal/box-entry.sh started amux): restart it the same way.
    subprocess.run(["pkill", "-f", "amux-server-rs"], capture_output=True)
    time.sleep(2)
    with open("/var/log/amux-server.log", "a") as lf:
        subprocess.Popen(["/usr/local/bin/amux-server-rs"], stdout=lf, stderr=lf, start_new_session=True,
                         env=dict(os.environ, AMUX_RS_BIND="127.0.0.1", AMUX_RS_PORT="8824"))
    out["server_restart"] = "ok (no systemd: restarted directly)"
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


def scrypt_hash(password: str) -> str:
    """cloud/desktop/door.py's password format (scrypt n=2^14 r=8 p=1, 32 bytes, 16-byte salt), the
    same hash amux.io/start's page makes in the browser."""
    salt = secrets.token_bytes(16)
    h = hashlib.scrypt(password.encode(), salt=salt, n=2 ** 14, r=8, p=1, dklen=32)
    return "scrypt$%s$%s" % (base64.b64encode(salt).decode(), base64.b64encode(h).decode())


def owner_email() -> str:
    """The box's owner login: AMUX_BOX_OWNER_EMAIL, else this server's AMUX_OWNER_EMAIL."""
    if env("AMUX_BOX_OWNER_EMAIL"):
        return env("AMUX_BOX_OWNER_EMAIL")
    se = local_home() / ".amux" / "server.env"
    if se.exists():
        for key, _, value in parse_env_text(se.read_text(errors="replace")):
            if key == "AMUX_OWNER_EMAIL" and "@" in value:
                return value
    return "owner@amux.box"


def login_path(box_id) -> Path:
    """~/.amux/boxes/secrets/<id>.login (dir 0700, file 0600). Its own directory and no .json
    suffix, so no box-record glob (box-*.json) can ever read it as a box."""
    d = box_dir() / "secrets"
    d.mkdir(mode=0o700, exist_ok=True)
    os.chmod(d, 0o700)
    return d / f"{box_id}.login"


def write_login(box_id) -> dict:
    """A new owner login for the box. The plaintext lives only in this file (0600, on this machine);
    the box gets the scrypt hash, exactly like a start server."""
    login = {"email": owner_email(), "password": secrets.token_urlsafe(24)}
    p = login_path(box_id)
    fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump(login, f)
    os.chmod(p, 0o600)
    return login


def read_login(box_id) -> dict:
    return json.loads(login_path(box_id).read_text())


# cloud/start/worker.mjs's BOOT, byte for byte (scripts/test-amux-box.sh compares the two): source
# /etc/amux/standalone.env, pull the checkout, run the root-owned clone's bootstrap.sh, else
# /opt/amux/bootstrap.sh.
BOOT = "; ".join([
    "set -a; . /etc/amux/standalone.env; set +a",
    "H=$(getent passwd amux | cut -d: -f6); S=/opt/amux/src; B=$S/cloud/desktop/bootstrap.sh; L=/var/log/amux-standalone.log",
    "runuser -u amux -- git -C $H/Dev/amux pull -q --ff-only >$L 2>&1 || echo CHECKOUT_PULL_FAILED >>$L",
    "[ ! -d $H/Dev/amux ] || [ -d $S/.git ] || { install -d -m 755 /opt/amux; rm -rf $S; git clone -q --depth 1 --branch main https://github.com/mixpeek/amux.git $S >>$L 2>&1; }",
    "[ ! -d $S/.git ] || { git -C $S fetch -q --depth 1 origin main && git -C $S reset -q --hard FETCH_HEAD; } >>$L 2>&1 || echo ROOT_CHECKOUT_STALE >>$L",
    "[ -f $B ] || B=/opt/amux/bootstrap.sh",
    "bash $B >>$L 2>&1 || echo BOOTSTRAP_FAILED >>$L",
])
# GCP has no amux golden image yet, so /opt/amux/bootstrap.sh is not baked in: it arrives as
# instance metadata (public code, no secret) and BOOT's own fallback runs it on the first boot.
FETCH_BOOTSTRAP = ("install -d -m 755 /opt/amux; [ -s /opt/amux/bootstrap.sh ] || curl -sf -H 'Metadata-Flavor: Google' "
                   "http://metadata.google.internal/computeMetadata/v1/instance/attributes/amux-bootstrap "
                   "-o /opt/amux/bootstrap.sh")


def standalone_env(login_hash: str, email: str) -> str:
    return (f"AMUX_DOMAIN='localhost'\nAMUX_WEB_USERS='{email}:{login_hash}:{email}:owner'\nAMUX_PRIVATE=1\nAMUX_SKIP_GROK=1\n")


def user_data(login_hash: str, email: str) -> str:
    """worker.mjs userData() for a BYO-cloud private server: the same standalone.env (the domain and
    the one owner login, hashed), minus what only amux Cloud has (billing link, app entry key,
    golden-image package skip), plus AMUX_PRIVATE=1 (no public address)."""
    env_file = standalone_env(login_hash, email).splitlines()
    return ("#cloud-config\nwrite_files:\n  - path: /etc/amux/standalone.env\n    permissions: '0600'\n"
            "    content: |\n" + "\n".join("      " + l for l in env_file) + "\n"
            f"runcmd:\n  - [bash, -c, \"{FETCH_BOOTSTRAP}; {BOOT}\"]\n")


def forward_argv(g, st, local, remote):
    """An SSH local forward of the box's 127.0.0.1:<remote> to this machine's 127.0.0.1:<local>."""
    spec = f"127.0.0.1:{local}:127.0.0.1:{remote}"
    if st.get("transport") == "tailscale":
        return ["ssh", "-N", "-o", "ExitOnForwardFailure=yes", "-L", spec, st["id"]]
    if is_aws(st):
        return aws_helper().ssh(st, sys.modules[__name__], "-N", "-o", "ExitOnForwardFailure=yes", "-L", spec)
    return g.base() + ["compute", "ssh", st["id"], f"--zone={st['zone']}", "--tunnel-through-iap", "--",
                       "-N", "-o", "ExitOnForwardFailure=yes", "-L", spec]


def free_port() -> int:
    with socket.socket() as so:
        so.bind(("127.0.0.1", 0))
        return so.getsockname()[1]


# ── Modal as a cloud for boxes (owner, 2026-12-14: "add modal as a provider for amux box").
# scripts/amux-box-modal.py does each Modal call; everything else (goal check, TTL, reaper,
# receipt, settings copy, files, grants) is this file's, the same as on Google Cloud. ──
def modal_python() -> list:
    """The Python that has the Modal SDK. AMUX_BOX_MODAL_PYTHON names it (words split on spaces);
    otherwise the `uv tool install modal` environment, run as x86_64 on a Mac whose wheels are."""
    v = env("AMUX_BOX_MODAL_PYTHON")
    if v:
        return shlex.split(v)
    tool = Path.home() / ".local" / "share" / "uv" / "tools" / "modal" / "bin" / "python"
    if tool.exists():
        return (["arch", "-x86_64", str(tool)] if sys.platform == "darwin" and os.uname().machine == "arm64" else [str(tool)])
    return [sys.executable]


MODAL_SOURCES = ("scripts/amux-box-modal.py", "cloud/modal/box-entry.sh", "cloud/desktop/door.py")


def modal_helper() -> str:
    """The Modal helper and the two files its image adds, as committed (repo_bytes), laid out as in
    the repo under ~/.amux/boxes/modal-src/<hash>. The installed CLI (make install-cli) ships only
    amux-box.py, and a shared checkout's worktree can hold a peer's draft, so neither the file beside
    this script nor the worktree is the one to run (2026-12-15: an installed CLI could not start a
    Modal box: "can't open file .../scripts/amux-box-modal.py")."""
    blobs = {rel: repo_bytes(rel) for rel in MODAL_SOURCES}
    digest = hashlib.sha256(b"".join(rel.encode() + b"\0" + blobs[rel] for rel in MODAL_SOURCES)).hexdigest()[:16]
    root = box_dir() / "modal-src" / digest
    if not (root / MODAL_SOURCES[0]).exists():
        root.parent.mkdir(parents=True, exist_ok=True)
        tmp = Path(tempfile.mkdtemp(prefix=f"{digest}.", dir=str(root.parent)))
        for rel, data in blobs.items():
            (tmp / rel).parent.mkdir(parents=True, exist_ok=True)
            (tmp / rel).write_bytes(data)
        try:
            tmp.rename(root)
        except OSError:  # another box got there first with the same bytes
            shutil.rmtree(tmp, ignore_errors=True)
            if not (root / MODAL_SOURCES[0]).exists():
                raise RuntimeError(f"could not place the Modal helper sources at {root}")
        say(f"verdict=box_modal_sources id={digest} from={repo_dir()}")
    return str(root / MODAL_SOURCES[0])


def modal_call(args: list, stdin: str = "", timeout: int = 900) -> dict:
    r = subprocess.run(modal_python() + [modal_helper()] + args, input=stdin, capture_output=True, text=True, timeout=timeout)
    last = next((l for l in reversed(r.stdout.strip().splitlines()) if l.startswith("{")), "")
    if r.returncode != 0 or not last:
        raise RuntimeError(f"modal {args[0]} failed (exit {r.returncode}): {(r.stderr or r.stdout).strip()[-400:]}")
    return json.loads(last)


def is_modal(st) -> bool:
    return st.get("provider") == "modal"


def is_aws(st) -> bool:
    return st.get("provider") == "aws"


def is_gcp(st) -> bool:
    return st.get("provider") in (None, "", "gcp")


class Forward:
    """`with Forward(g, st, 443) as port:` the box's 127.0.0.1:443 at this machine's 127.0.0.1:<port>,
    over the box's own transport (IAP or Tailscale), closed on exit."""

    def __init__(self, g, st, remote, local=None):
        self.local, self.remote = local or free_port(), remote
        self.url = st.get("url", "") if is_modal(st) else ""
        self.argv = None if is_modal(st) else forward_argv(g, st, self.local, remote)
        self.proc = None

    def __enter__(self):
        if self.argv is None:   # a Modal box: its tunnel URL is the door's address already
            return self.url
        self.proc = subprocess.Popen(self.argv, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        deadline = time.time() + 90
        while True:
            try:
                with socket.create_connection(("127.0.0.1", self.local), timeout=2):
                    return self.local
            except OSError:
                pass
            if self.proc.poll() is not None or time.time() >= deadline:
                why = (self.proc.stderr.read() or b"").decode(errors="replace").strip() if self.proc.poll() is not None else "timed out"
                self.close()
                raise RuntimeError(f"ssh forward to the box's port {self.remote} never opened: "
                                   + " | ".join(l for l in why.splitlines() if not GCLOUD_NOISE.search(l))[-300:])
            time.sleep(1)

    def close(self):
        if self.proc is not None and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.kill()

    def __exit__(self, *exc):
        self.close()
        return False

    @property
    def closed(self):
        return self.proc is None or self.proc.poll() is not None


def box_base(port) -> str:
    """The base URL a Forward gave: a local port for an SSH forward, or a Modal tunnel URL."""
    return port.rstrip("/") if isinstance(port, str) else f"https://localhost:{port}"


def door_status(port) -> dict:
    """GET /_door/status through the forward: the same public, secret-free status amux.io/start's
    cron reads (worker.mjs isUp)."""
    ctx = ssl.create_default_context()
    ctx.check_hostname, ctx.verify_mode = False, ssl.CERT_NONE   # Caddy's internal CA signs a private box
    try:
        with urllib.request.urlopen(f"{box_base(port)}/_door/status", context=ctx, timeout=10) as r:
            return json.loads(r.read() or b"{}")
    except Exception as e:  # noqa: BLE001 - reported as the reason, never as ready
        return {"measured": False, "why_unmeasured": str(e)[:200]}


def door_ready(stt: dict, modal: bool = False) -> bool:
    """worker.mjs isUp(): a commit, a dashboard that loads and an update verdict. A Modal box runs a
    fixed image and never self-updates, so it has no update verdict to wait for."""
    if modal:
        return bool(stt.get("dashboard") and stt.get("live_commit"))
    return bool(stt.get("live_commit") and stt.get("dashboard") and stt.get("verdict") and stt.get("verdict") != "unknown")


def amux_cli() -> str:
    return env("AMUX_BOX_CLI") or "amux"


def provision(g: Gcloud, st: dict, a, only=None) -> bool:
    """Bring the box to the state an amux.io/start server reaches, then this server's configuration.
    Each step is recorded on the box (st['provision']) and printed as a verdict line; a failed step
    stops the steps after it."""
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

    req = st.setdefault("files_req", {"dirs": [], "repos": []})
    for k, attr in (("dirs", "dir"), ("repos", "repo")):
        for v in getattr(a, attr, None) or []:
            if v not in req[k]:
                req[k].append(v)
    for d in req["dirs"]:
        dir_spec(d)   # refuse a bad --dir before anything runs on the box
    save(st)
    if only == "bootstrap":
        wanted = ["reach", "bootstrap", "ready"]
    elif only:
        wanted = ["reach", only]
    elif is_modal(st):
        # The image is already the host (amux, CLIs, door, Caddy), and the Claude sign-in drives a
        # browser over an SSH forward, which a Modal sandbox has no SSH for.
        wanted = ["reach", "ready", "import", "config", "files", "github", "worker"]
    elif is_aws(st):
        # Everything the host needs goes over SSH: EC2 user data holds 16 KB, and anyone who can describe the
        # machine can read it.
        wanted = ["reach", "bootstrap", "ready", "import", "config", "files", "github", "accounts", "worker"]
    else:
        wanted = ["reach", "ready", "import", "config", "files", "github", "accounts", "worker"]
    if guest() and not only:
        wanted = [w for w in wanted if w not in ("import", "accounts")]
        say(f"verdict=box_guest id={st['id']} place={_PLACE['name']}: our settings, sign-ins and model keys stay here; "
            f"keys it gets: {', '.join(sorted(_PLACE['keys'])) or 'none'}")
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
        # The first boot ran BOOT from cloud-init (user_data). A resume runs the same BOOT again,
        # with /opt/amux/bootstrap.sh refreshed from this checkout.
        try:
            script = repo_bytes("cloud/desktop/bootstrap.sh")
        except (OSError, RuntimeError) as e:
            record("bootstrap", False, str(e))
            return finish()
        if is_aws(st):
            login = read_login(st["id"]) if login_path(st["id"]).exists() else write_login(st["id"])
            st["owner_login"] = {"email": login["email"], "file": str(login_path(st["id"]))}
            rc, _, err = on_box(g, st, "sudo sh -c 'umask 077; install -d -m 755 /etc/amux; cat > /etc/amux/standalone.env'",
                                stdin=standalone_env(scrypt_hash(login["password"]), login["email"]), timeout=90)
            if rc != 0:
                record("bootstrap", False, f"the box's settings could not be written: {err.strip()[-200:]}")
                return finish()
        cmd = ("sudo sh -c 'install -d -m 755 /opt/amux; umask 022; cat > /opt/amux/bootstrap.sh' && "
               # Single quotes: in double ones the login shell emptied $H and $B first, so nothing ran
               # and this step still passed (found 2026-12-18).
               f"sudo bash -c '{BOOT}'; sudo grep -q BOOTSTRAP_FAILED /var/log/amux-standalone.log && "
               "{ sudo tail -n 5 /var/log/amux-standalone.log; exit 1; }; exit 0")
        rc, out, err = on_box(g, st, cmd, stdin=script, timeout=int(env("AMUX_BOX_BOOTSTRAP_TIMEOUT_S", "2700")))
        tail = [l for l in (out.strip().splitlines() + err.strip().splitlines()) if l.strip() and not GCLOUD_NOISE.search(l)]
        if not record("bootstrap", rc == 0, f"exit {rc}" + (f": {' | '.join(tail[-3:])[-400:]}" if tail else "")):
            return finish()
    if "ready" in wanted:
        # Ready the way amux.io/start's cron decides it, read over the tunnel.
        wait_s, poll_s = int(env("AMUX_BOX_READY_WAIT_S", "2700")), int(env("AMUX_BOX_POLL_S", "20"))
        say(f"verdict=box_waiting_ready id={st['id']} (first boot installs packages and amux; up to {wait_s // 60} min)")
        deadline, stt, failed_boot = time.time() + wait_s, {}, ""
        try:
            with Forward(g, st, 443) as port:
                while True:
                    stt = door_status(port)
                    if door_ready(stt, is_modal(st)):
                        break
                    rc, out, _ = on_box(g, st, "sudo grep -q BOOTSTRAP_FAILED /var/log/amux-standalone.log && "
                                               "sudo tail -n 4 /var/log/amux-standalone.log", timeout=90)
                    if rc == 0 and out.strip():
                        failed_boot = " | ".join(out.strip().splitlines())[-400:]
                        break
                    if time.time() >= deadline:
                        break
                    time.sleep(poll_s)
        except RuntimeError as e:
            stt = {"measured": False, "why_unmeasured": str(e)}
        st["door_status"] = stt
        ok = door_ready(stt, is_modal(st))
        detail = (f"/_door/status: commit {stt.get('live_commit') or '-'}, dashboard {stt.get('dashboard')}, "
                  f"update verdict {stt.get('verdict') or '-'}")
        if failed_boot:
            detail = f"bootstrap failed on the box: {failed_boot}; resume: amux box provision {st['id']} --only bootstrap"
        elif not ok and stt.get("why_unmeasured"):
            detail += f" ({stt['why_unmeasured']})"
        if not record("ready", ok, detail):
            return finish()
    if "import" in wanted:
        if not record("import", *move_import(g, st, bool(getattr(a, "with_data", False) or st.get("with_data")))):
            return finish()
    if "config" in wanted:
        if not record("config", *apply_config(g, st, include)):
            return finish()
    if "files" in wanted and (req["dirs"] or req["repos"]):
        if not record("files", *send_files(g, st)):
            return finish()
    if "github" in wanted and any(x["kind"] == "github" for x in st.get("grants", [])):
        if not record("github", *github_grant_push(g, st, force=True)):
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
    # Last, once the box is this amux and signed in: the switches and the worker on the goal.
    if "worker" in wanted and st.get("goal_agent"):
        if not record("switches", *box_scope_switches(g, st)):
            return finish()
        if not record("worker", *start_goal_worker(g, st, st["goal_agent"])):
            return finish()
    return finish()


# ── Your files and repos on a box (owner, 2026-12-14: "How does it work with a local disk? I have
# tons of files locally", then "Ok do that"). A box started with settings only, so local folders and
# repos reached it only by hand over `amux box ssh`. `--dir` sends folders, `--repo` clones repos with
# a token limited to those repos, and `amux box pull` brings results back. ──
DEST_OK = re.compile(r"^[A-Za-z0-9._-][A-Za-z0-9._/-]{0,200}$")
REPO_OK = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")


def box_rel(path: str, what: str) -> str:
    """A path under the box's amux home: relative, no '..', plain characters only."""
    p = path.strip().strip("/")
    if not DEST_OK.match(p) or ".." in p.split("/"):
        raise SystemExit(f"amux box: {what} {path!r} must be a plain path under the box's home (letters, digits, . _ - /)")
    return p


def dir_spec(spec: str):
    src, _, dest = spec.partition(":")
    root = Path(src).expanduser().resolve()
    if not root.is_dir():
        raise SystemExit(f"amux box: --dir {src}: not a folder here")
    return root, box_rel(dest or root.name, "--dir destination")


def dir_files(root: Path):
    """The files a folder sends: git's view (tracked plus untracked, minus ignored) in a repo, every
    file elsewhere minus .git. Anything credential-shaped stays here, by name or by content."""
    rels = None
    if subprocess.run(["git", "-C", str(root), "rev-parse", "--is-inside-work-tree"], capture_output=True).returncode == 0:
        r = subprocess.run(["git", "-C", str(root), "ls-files", "-co", "--exclude-standard", "-z", "--", "."],
                           capture_output=True)
        if r.returncode == 0:
            rels = [x.decode() for x in r.stdout.split(b"\0") if x]
    if rels is None:
        rels = []
        for d, dirs, files in os.walk(root):
            dirs[:] = [x for x in dirs if x != ".git"]
            rels += [os.path.relpath(os.path.join(d, f), root) for f in files]
    keep, skipped, size = [], {}, 0
    for rel in sorted(rels):
        fp = root / rel
        try:
            st_ = fp.lstat()
        except OSError:
            continue
        if not os.path.islink(fp) and fp.is_file():
            head = b""
            if st_.st_size <= 1_000_000:
                try:
                    head = fp.read_bytes()
                except OSError:
                    pass
            why = file_secret_reason(rel, head)
            if why:
                skipped[rel] = why
                continue
        keep.append(rel)
        size += st_.st_size
    return keep, skipped, size


def _tar_proc(root: Path, rels: list, tmp: str):
    lst = Path(tmp) / "files.lst"
    lst.write_bytes(b"\0".join(r.encode() for r in rels) + (b"\0" if rels else b""))
    # COPYFILE_DISABLE: macOS tar otherwise adds a ._<name> AppleDouble file beside every file it
    # sends (seen on the first Modal box: ._README.md next to README.md).
    return subprocess.Popen(["tar", "-C", str(root), "-czf", "-", "--null", "-T", str(lst)],
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, env={**os.environ, "COPYFILE_DISABLE": "1"})


def _pipe(src, argv, timeout):
    dst = subprocess.Popen(argv, stdin=src.stdout, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    src.stdout.close()
    try:
        out, err = dst.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        dst.kill()
        src.kill()
        return 124, "", f"timed out after {timeout} s"
    src.wait()
    if src.returncode:
        return src.returncode, "", "here: " + src.stderr.read().decode(errors="replace")[-300:]
    return dst.returncode, out.decode(errors="replace"), err.decode(errors="replace")


def unpack_on_box(dest: str, source: str = "-") -> str:
    """The box-side command that unpacks a tar stream into ~/<dest> as the amux user. `dest` passed
    box_rel, so it holds plain characters only."""
    fetch = "" if source == "-" else f"gcloud storage cp {shlex.quote(source)} - | "
    return "sudo -u amux -H sh -c " + shlex.quote(
        f'mkdir -p "$HOME/{dest}" && {fetch}tar -xzf - --no-same-owner -C "$HOME/{dest}"')


def send_dir(g, st, root: Path, dest: str, n: int):
    rels, skipped, size = dir_files(root)
    mb = size / 1e6
    limit = float(env("AMUX_BOX_TUNNEL_MAX_MB", "1024"))
    method = "tunnel" if mb <= limit else "bucket"
    say(f"verdict=box_files_planned id={st['id']} dir={root} to=~/{dest} files={len(rels)} mb={mb:.1f} "
        f"skipped_secret={len(skipped)} method={method}")
    timeout = int(env("AMUX_BOX_FILES_TIMEOUT_S", "21600"))
    t0 = time.time()
    with tempfile.TemporaryDirectory(prefix="amux-box-files-") as tmp:
        if method == "tunnel":
            rc, out, err = _pipe(_tar_proc(root, rels, tmp), remote_argv(g, st, unpack_on_box(dest)), timeout)
        else:
            # Bigger than the tunnel limit: through a bucket in the box's own project, readable only by
            # this box's service account, deleted when the transfer ends (and by teardown if it was not).
            bucket = st.setdefault("xfer_bucket", f"amux-box-xfer-{st['id']}"[:63].rstrip("-"))
            if not st.get("xfer_bucket_made"):
                g.run(["storage", "buckets", "create", f"gs://{bucket}", f"--location={st['zone'].rsplit('-', 1)[0]}",
                       "--uniform-bucket-level-access", "--public-access-prevention"])
                st["xfer_bucket_made"] = True
                save(st)
                g.run(["storage", "buckets", "add-iam-policy-binding", f"gs://{bucket}",
                       f"--member=serviceAccount:{st['service_account']}", "--role=roles/storage.objectViewer"])
            obj = f"gs://{bucket}/dir-{n}.tgz"
            rc, out, err = _pipe(_tar_proc(root, rels, tmp), g.base() + ["storage", "cp", "-", obj], timeout)
            if rc == 0:
                rc, out, err = on_box(g, st, unpack_on_box(dest, obj), timeout=timeout)
    secs = max(time.time() - t0, 0.001)
    res = {"dir": str(root), "dest": dest, "files": len(rels), "mb": round(mb, 1), "method": method,
           "skipped": skipped, "ok": rc == 0, "secs": round(secs), "mb_per_s": round(mb / secs, 2)}
    if rc != 0:
        res["error"] = (out + err).strip()[-300:]
    return res


def github_app():
    """The GitHub App this machine already mints tokens with (~/.amux/github-app/get-token.sh), or
    AMUX_BOX_GITHUB_APP_ID / _INSTALLATION_ID / _PEM."""
    conf = {"id": env("AMUX_BOX_GITHUB_APP_ID"), "inst": env("AMUX_BOX_GITHUB_INSTALLATION_ID"),
            "pem": env("AMUX_BOX_GITHUB_APP_PEM")}
    gt = Path.home() / ".amux" / "github-app" / "get-token.sh"
    if not all(conf.values()) and gt.exists():
        txt = gt.read_text()
        for k, var in (("id", "APP_ID"), ("inst", "INSTALLATION_ID"), ("pem", "PEM")):
            m = re.search(rf'^{var}="([^"]+)"', txt, re.M)
            if m and not conf[k]:
                conf[k] = m[1].replace("$HOME", str(Path.home()))
    return conf


def mint_repo_token(repos: list, perms=None):
    """An installation token limited to `repos` with contents:read, about an hour long, so a box
    never holds a credential that reaches other repositories or can write."""
    cmd = env("AMUX_BOX_GITHUB_TOKEN_CMD")   # another minting setup (and the tests): prints a token for the repos on argv
    if cmd:
        r = subprocess.run(shlex.split(cmd) + repos, capture_output=True, text=True, timeout=60)
        return (r.stdout.strip(), None) if r.returncode == 0 and r.stdout.strip() else (None, r.stderr.strip()[-200:] or "no token")
    conf = github_app()
    if not all(conf.values()):
        return None, "no GitHub App here (set AMUX_BOX_GITHUB_APP_ID, _INSTALLATION_ID and _PEM)"
    owners = {r.split("/", 1)[0].lower() for r in repos}
    if len(owners) != 1:
        return None, f"one installation token covers one owner; these repos span {', '.join(sorted(owners))}"

    def b64(b):
        return base64.urlsafe_b64encode(b).rstrip(b"=")
    now_ = int(time.time())
    signing = b64(json.dumps({"alg": "RS256", "typ": "JWT"}).encode()) + b"." + \
        b64(json.dumps({"iat": now_ - 60, "exp": now_ + 540, "iss": conf["id"]}).encode())
    sig = subprocess.run(["openssl", "dgst", "-sha256", "-sign", conf["pem"]], input=signing, capture_output=True)
    if sig.returncode != 0:
        return None, "could not sign the app's JWT: " + sig.stderr.decode(errors="replace")[-200:]
    jwt_ = (signing + b"." + b64(sig.stdout)).decode()
    body = json.dumps({"repositories": [r.split("/", 1)[1] for r in repos],
                       "permissions": perms or {"contents": "read", "metadata": "read"}}).encode()
    req = urllib.request.Request(f"https://api.github.com/app/installations/{conf['inst']}/access_tokens", data=body,
                                 method="POST", headers={"Authorization": f"Bearer {jwt_}", "Accept": "application/vnd.github+json"})
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return json.load(r)["token"], None
    except Exception as e:  # noqa: BLE001 - the reason goes to the caller's step line
        return None, f"GitHub refused a token for {', '.join(repos)}: {str(e)[:200]}"


CLONE_ON_BOX = r"""
import base64, json, os, subprocess
P = json.loads(base64.b64decode(PAYLOAD))
auth = base64.b64encode(("x-access-token:" + P["token"]).encode()).decode()
# The token rides in this process's environment as a git config header, never on a command line,
# and no clone keeps it: origin stays the plain https URL.
env = dict(os.environ, GIT_CONFIG_COUNT="1", GIT_CONFIG_KEY_0="http.https://github.com/.extraheader",
           GIT_CONFIG_VALUE_0="AUTHORIZATION: basic " + auth, GIT_TERMINAL_PROMPT="0")
out = []
for x in P["repos"]:
    dest = os.path.join(os.path.expanduser("~"), x["dest"])
    if os.path.isdir(os.path.join(dest, ".git")):
        r = subprocess.run(["git", "-C", dest, "fetch", "--quiet", "origin"], env=env, capture_output=True, text=True)
        out.append({"repo": x["repo"], "dest": x["dest"], "ok": r.returncode == 0, "did": "fetched", "err": r.stderr[-200:]})
        continue
    os.makedirs(os.path.dirname(dest) or ".", exist_ok=True)
    r = subprocess.run(["git", "clone", "--quiet", "https://github.com/" + x["repo"] + ".git", dest], env=env,
                       capture_output=True, text=True)
    out.append({"repo": x["repo"], "dest": x["dest"], "ok": r.returncode == 0, "did": "cloned", "err": r.stderr[-200:]})
print("AMUX_BOX_CLONE " + json.dumps(out))
"""


def clone_repos(g, st, specs: list):
    repos = []
    for spec in specs:
        repo, _, dest = spec.partition(":")
        if not REPO_OK.match(repo):
            return False, f"--repo {spec!r} is not owner/name"
        repos.append({"repo": repo, "dest": box_rel(dest or repo.split("/")[1], "--repo destination")})
    token, why = mint_repo_token([r["repo"] for r in repos])
    if not token:
        return False, why
    payload = base64.b64encode(json.dumps({"token": token, "repos": repos}).encode()).decode()
    rc, out, err = on_box(g, st, "sudo -u amux -H python3 -", stdin=f"PAYLOAD = {payload!r}\n{CLONE_ON_BOX}", timeout=3600)
    res = next((json.loads(line[len("AMUX_BOX_CLONE "):]) for line in out.splitlines() if line.startswith("AMUX_BOX_CLONE ")), None)
    if res is None:
        return False, f"clone exit {rc}: {(out + err).strip()[-300:]}"
    st.setdefault("files", {})["repos"] = res
    bad = [r for r in res if not r["ok"]]
    return not bad, "; ".join(f"{r['repo']} {r['did'] if r['ok'] else 'FAILED: ' + r['err'].strip()[-120:]} to ~/{r['dest']}" for r in res)


GITHUB_REFRESH_S = 40 * 60   # installation tokens last an hour; the reaper (every 5 min) renews at 40

GITHUB_ON_BOX = r"""
import base64, json, os, subprocess
P = json.loads(base64.b64decode(PAYLOAD))
d = os.path.join(os.path.expanduser("~"), ".config", "amux-box", "github")
os.makedirs(d, mode=0o700, exist_ok=True)
os.chmod(d, 0o700)
slug = P["repo"].replace("/", "__")
f = os.path.join(d, slug + ".token")
tmp = f + ".tmp"
with os.fdopen(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as h:
    h.write(P["token"])
os.replace(tmp, f)
# git asks this helper only for this one repository's URL; the helper reads the file, so a refresh
# needs no git change and the token is never in a git config or a command line.
url = "https://github.com/" + P["repo"] + ".git"
helper = "!f() { echo username=x-access-token; printf 'password='; cat " + f + "; echo; }; f"
for k, v in (("credential.useHttpPath", "true"), ("credential." + url + ".helper", helper)):
    subprocess.run(["git", "config", "--global", k, v], check=True)
print("AMUX_BOX_GITHUB " + json.dumps({"repo": P["repo"], "file": f}))
"""


def github_grant_push(g, st, force=False) -> tuple:
    """Mint and deliver each github: grant's token; returns (ok, summary). Skips a token younger than
    GITHUB_REFRESH_S unless forced."""
    lines, ok = [], True
    made = st.setdefault("github_minted", {})
    for gr in [x for x in st.get("grants", []) if x["kind"] == "github"]:
        if not force and time.time() - made.get(gr["repo"], 0) < GITHUB_REFRESH_S:
            continue
        perms = ({"contents": "read", "metadata": "read"} if gr["mode"] == "read"
                 else {"contents": "write", "pull_requests": "write", "metadata": "read"})
        token, why = mint_repo_token([gr["repo"]], perms)
        if not token and "pull_requests" in perms and "422" in (why or ""):
            # The App can push but was not granted pull requests (GitHub: "The permissions requested
            # are not granted to this installation"). The box pushes; this machine opens the PR it
            # asks for in ~/.amux-box-prs.json with its own gh login (open_box_prs), so the goal
            # still ends in a pull request with nobody in the loop (2026-12-15).
            token, why = mint_repo_token([gr["repo"]], {"contents": "write", "metadata": "read"})
            if token:
                st.setdefault("pr_via_here", [])
                if gr["repo"] not in st["pr_via_here"]:
                    st["pr_via_here"].append(gr["repo"])
                say(f"verdict=box_github_pr_via_here id={st['id']} repo={gr['repo']}: the App cannot open pull "
                    f"requests, so the box pushes and this machine opens them")
        if not token:
            ok = False
            lines.append(f"{gr['repo']}: {why}")
            continue
        payload = base64.b64encode(json.dumps({"repo": gr["repo"], "token": token}).encode()).decode()
        rc, out, err = on_box(g, st, "sudo -u amux -H python3 -", stdin=f"PAYLOAD = {payload!r}\n{GITHUB_ON_BOX}", timeout=120)
        if rc != 0 or "AMUX_BOX_GITHUB " not in out:
            ok = False
            lines.append(f"{gr['repo']}: delivery exit {rc}: {(out + err).strip()[-200:]}")
            continue
        made[gr["repo"]] = int(time.time())
        lines.append(f"{gr['repo']} {gr['mode']} token on the box (renewed by the reaper every {GITHUB_REFRESH_S // 60} min)")
    save(st)
    return ok, "; ".join(lines) or "no github grant"


def drop_xfer_bucket(g, st) -> str:
    if not st.get("xfer_bucket_made"):
        return ""
    try:
        g.run(["storage", "rm", "-r", f"gs://{st['xfer_bucket']}"])
    except RuntimeError as e:
        return str(e)
    st["xfer_bucket_made"] = False
    save(st)
    return ""


def send_files(g, st) -> tuple:
    req = st.get("files_req") or {}
    results, lines = [], []
    for n, spec in enumerate(req.get("dirs", [])):
        root, dest = dir_spec(spec)
        r = send_dir(g, st, root, dest, n)
        results.append(r)
        lines.append(f"{root.name} -> ~/{dest}: {r['files']} files, {r['mb']} MB by {r['method']}, {r['mb_per_s']} MB/s"
                     + (f", {len(r['skipped'])} credential-shaped left here" if r["skipped"] else "")
                     + ("" if r["ok"] else f", FAILED: {r.get('error', '')}"))
    left = drop_xfer_bucket(g, st)
    if left:
        lines.append(f"transfer bucket not deleted ({left[:160]}); teardown retries")
    st.setdefault("files", {})["dirs"] = results
    ok = all(r["ok"] for r in results) and not left
    if req.get("repos"):
        rok, rline = clone_repos(g, st, req["repos"])
        ok, lines = ok and rok, lines + [rline]
    save(st)
    return ok, " | ".join(lines) or "nothing asked for"


def cmd_pull(a):
    """Bring a path from the box's amux home back here, never over an existing folder unless --force."""
    st = load(a.id)
    rel = box_rel(a.path, "path")
    dest = Path(a.dest or Path.cwd() / st["id"]).expanduser().resolve()
    target = dest / Path(rel).name
    if target.exists() and (not target.is_dir() or any(target.iterdir())) and not a.force:
        raise SystemExit(f"amux box: {target} exists; pass --force to write into it, or pick another --dest")
    dest.mkdir(parents=True, exist_ok=True)
    g = Gcloud()
    g.project, g.zone, g.account = st["project"], st["zone"], st.get("account", "")
    t0 = time.time()
    src = subprocess.Popen(remote_argv(g, st, "sudo -u amux -H sh -c " + shlex.quote(f'cd "$HOME" && tar -czf - -- {rel}')),
                           stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    rc, out, err = _pipe(src, ["tar", "-xzf", "-", "-C", str(dest)], int(env("AMUX_BOX_FILES_TIMEOUT_S", "21600")))
    if rc != 0:
        say(f"WARN verdict=box_pull_failed id={st['id']} path={rel}: {(out + err).strip()[-300:]}")
        return 1
    files = [target] if target.is_file() else [f for f in target.rglob("*") if f.is_file()]
    size = sum(f.stat().st_size for f in files)
    say(f"verdict=box_pulled id={st['id']} path={rel} to={target} files={len(files)} mb={size / 1e6:.1f} secs={time.time() - t0:.0f}")
    return 0


# ── The box works on its goal by itself (owner, 2026-12-14: "can I issue amux box and then forget
# about it forever and it does all the work, commits/pushes/pr whatever then shuts down when its
# done", with "no needs:you" and "no amux guards"). ──
DONE_FILE = ".amux-box-done"      # under the box's amux home: the goal worker writes its result here
OUTBOX_DIR = ".amux-box-outbox"   # notes the box's worker leaves for the worker that started the box
GOAL_WORKER = "goal"
PR_FILE = ".amux-box-prs.json"   # pull requests the box asks this machine to open (open_box_prs)

GOAL_BRIEF = """You are the only worker on an amux box: a private cloud machine started for one goal. Nobody is
watching and nobody will answer a question, so decide and proceed. Needs-you is off and the amux
guards are off on this box.

The goal: {goal}

Done when: {done}

Work in {workdir}. When the goal needs it, commit, push and open a pull request with git and gh
(a GitHub token for the granted repository is already set up for git; for gh run
`GH_TOKEN=$(cat ~/.config/amux-box/github/*.token) gh ...`).

To tell the worker that started this box something (a question you went ahead on, a result, a
link), write a short markdown file into ~/{outbox}/; it is carried back within 5 minutes.

{pr_note}When the goal is met, write ~/{done_file} with one line per result (for example the pull request
URL). The box then ends itself. If the goal cannot be met, write ~/{done_file} starting with
"FAILED:" and why, so the box still ends and the reason reaches its owner."""


def box_scope_switches(g, st) -> tuple:
    """AMUX_NEEDS_YOU=0 and AMUX_GUARDS=0 in the box's own global scope (~/.amux/amux.env)."""
    script = ("cd && touch .amux/amux.env && chmod 600 .amux/amux.env && "
              "for kv in AMUX_NEEDS_YOU=0 AMUX_GUARDS=0; do k=${kv%%=*}; "
              "grep -v \"^$k=\" .amux/amux.env > .amux/amux.env.tmp; echo $kv >> .amux/amux.env.tmp; "
              "mv .amux/amux.env.tmp .amux/amux.env; done; mkdir -p " + OUTBOX_DIR + " && cat .amux/amux.env | grep -c AMUX_")
    rc, out, err = on_box(g, st, "sudo -u amux -H sh -c " + shlex.quote(script), timeout=120)
    return rc == 0, "AMUX_NEEDS_YOU=0 and AMUX_GUARDS=0 in the box's global scope" if rc == 0 else f"exit {rc}: {(out + err).strip()[-200:]}"


# A Claude worker with no sign-in opens on the login screen: the brief is typed into it and the step
# reads as started. A Modal box has no Claude sign-in step at all (2026-12-21).
CLAUDE_SIGNED_IN = (
    "claude_in() { CLAUDE_CONFIG_DIR=\"$1\" timeout 20 claude auth status 2>/dev/null | grep -q '\"loggedIn\": true'; }; "
    "in=no; timeout 20 claude auth status 2>/dev/null | grep -q '\"loggedIn\": true' && in=yes; "
    "grep -qE '^ANTHROPIC_API_KEY=.' ~/.amux/server.env 2>/dev/null && in=yes; "
    "for d in ~/.amux/claude-accounts/*/; do [ $in = yes ] && break; [ -d \"$d\" ] && claude_in \"$d\" && in=yes; done; "
    "[ $in = yes ] || { echo CLAUDE_SIGNED_OUT; exit 5; }; ")


def start_goal_worker(g, st, agent: str) -> tuple:
    """Register and start one worker in the box's own amux on the goal, and hand it the brief."""
    workdir = st.get("goal_workdir") or "~"
    done = st.get("check_on_box") and f"`{st['check_on_box']}` exits 0 on the box" or f"you have written ~/{DONE_FILE}"
    via = st.get("pr_via_here") or []
    pr_note = ("" if not via else
               f"This box can push to {', '.join(via)} but cannot open pull requests there. Push your branch, "
               f"then instead of `gh pr create` add the pull request you want to ~/{PR_FILE}, a JSON list of "
               '{"repo": "owner/name", "head": "<your branch>", "base": "main", "title": "...", "body": "..."}. '
               "It is opened for you when the box ends, and its URL goes in the result; write the done file "
               "after you have pushed and listed it.\n\n")
    brief = GOAL_BRIEF.format(goal=st["goal"], done=done, workdir=workdir, outbox=OUTBOX_DIR, done_file=DONE_FILE,
                              pr_note=pr_note)
    flags = "--yolo" + ("" if agent == "claude" else f" --provider {shlex.quote(agent)}")
    # A fresh box has a tmux socket folder and no tmux server, which amux reads as a fleet it cannot
    # see and refuses to replace ("tmux server is unreachable; refusing to replace its socket"); a
    # held server makes the start safe. The start is then checked, not assumed (2026-12-15: the step
    # said "started" while the box's server logged "/start spawned nothing").
    # Quoted, with a leading ~ kept expandable (review F3).
    qdir = ('"$HOME"' + ("/" + shlex.quote(workdir[2:]) if workdir[2:] else "")) if workdir in ("~",) or workdir.startswith("~/") \
        else shlex.quote(workdir)
    pane = f"amux-{GOAL_WORKER}"
    one_line = " ".join(brief.split())
    cmd = ((CLAUDE_SIGNED_IN if agent == "claude" else "") + f"cd && (tmux has-server 2>/dev/null || tmux new-session -d -s amux-keep) && "
           f"(amux register {GOAL_WORKER} --dir {qdir} {flags} >/dev/null 2>&1 || true) && "
           f"amux start {GOAL_WORKER} --detach >/dev/null 2>&1; "
           f"for i in $(seq 1 60); do tmux has-session -t {pane} 2>/dev/null && break; sleep 2; done; "
           f"tmux has-session -t {pane} 2>/dev/null || {{ echo 'NO_WORKER'; tail -5 ~/.amux/logs/server-rs.log | grep -a session_start; exit 3; }}; "
           # The first message to a new worker waits for amux to see it ready, and a Codex worker's
           # screen reads as busy at its prompt, so it never arrived (2026-12-15). The brief is typed
           # at the composer once it shows; later messages go through amux send as usual.
           f"for i in $(seq 1 90); do tmux capture-pane -p -t {pane} | grep -qE '^[›❯>] |Ask Codex|Type your message' && break; sleep 2; done; "
           f"tmux send-keys -t {pane} -l \"$(cat)\" && sleep 1 && tmux send-keys -t {pane} Enter && echo BRIEF_TYPED")
    rc, out, err = on_box(g, st, "sudo -u amux -H bash -lc " + shlex.quote(cmd), stdin=one_line, timeout=420)
    if rc == 0 and "BRIEF_TYPED" not in out:
        rc = 4
    st["goal_worker"] = {"agent": agent, "workdir": workdir, "started": int(time.time()), "rc": rc}
    save(st)
    if "CLAUDE_SIGNED_OUT" in out:
        say(f"WARN verdict=box_claude_signed_out id={st['id']} provider={st.get('provider')}")
        how = ("A Modal box has no Claude sign-in step: use --agent codex, or sign in on the box"
               if is_modal(st) else f"Run: amux box provision {st['id']} --only accounts")
        return False, f"Claude is not signed in on the box, so its worker was not started. {how}, then: amux box provision {st['id']} --only worker"
    return rc == 0, (f"{agent} worker '{GOAL_WORKER}' started on the goal in {workdir}" if rc == 0
                     else f"exit {rc}: {(out + err).strip()[-300:]}")


def relay_outbox(g, st) -> int:
    """Carry notes the box's worker left for its starter (~/.amux-box-outbox/*.md) back to the owner
    worker, then remove them. Returns how many were sent."""
    rc, out, _ = on_box(g, st, "sudo -u amux -H sh -c " + shlex.quote(
        f"cd ~/{OUTBOX_DIR} 2>/dev/null && for f in *.md; do [ -f \"$f\" ] || continue; "
        f"echo '=== '\"$f\"; cat \"$f\"; echo; done"), timeout=120)
    if rc != 0 or not out.strip():
        return 0
    notes = [n.strip() for n in out.split("=== ") if n.strip()]
    sent, done = 0, []
    keep = box_dir() / f"{st['id']}.outbox"
    for n in notes:
        name, _, body = n.partition("\n")
        name = name.strip()
        text = f"[from box {st['id']}, worker {GOAL_WORKER}, {name}]\n{body.strip()}"
        r = subprocess.run(["amux", "send", st["owner"], "--stdin"], input=text, capture_output=True, text=True)
        if r.returncode == 0:
            sent += 1
        else:
            # Kept here, where the box ending cannot take it (review F2), and named in the WARN.
            keep.mkdir(parents=True, exist_ok=True)
            (keep / os.path.basename(name)).write_text(text)
            say(f"WARN verdict=box_outbox_unsent id={st['id']} owner={st['owner']} kept={keep / os.path.basename(name)}: "
                f"{(r.stdout + r.stderr).strip()[-200:]}")
        done.append(name)
    # Removed from the box only once delivered or kept here.
    if done:
        on_box(g, st, "sudo -u amux -H sh -c " + shlex.quote(
            f"cd ~/{OUTBOX_DIR} && rm -f -- " + " ".join(shlex.quote(os.path.basename(x)) for x in done)), timeout=120)
    say(f"verdict=box_outbox_relayed id={st['id']} notes={len(notes)} sent={sent}")
    return sent


def box_done_result(g, st):
    """The goal worker's result file, or None when it has not written one."""
    rc, out, _ = on_box(g, st, f"sudo -u amux -H sh -c 'cat ~/{DONE_FILE} 2>/dev/null'", timeout=120)
    return out.strip() if rc == 0 and out.strip() else None


def open_box_prs(g, st) -> list:
    """Open the pull requests the box listed in ~/.amux-box-prs.json, with this machine's gh login,
    for repos the box holds a push grant on. Returns one line per request (URL or why not)."""
    rc, out, _ = on_box(g, st, f"sudo -u amux -H sh -c 'cat ~/{PR_FILE} 2>/dev/null'", timeout=120)
    if rc != 0 or not out.strip():
        return []
    try:
        reqs = json.loads(out)
        reqs = reqs if isinstance(reqs, list) else [reqs]
    except ValueError as e:
        return [f"{PR_FILE} is not JSON: {e}"]
    allowed = {x["repo"].lower() for x in st.get("grants", []) if x["kind"] == "github" and x["mode"] != "read"}
    lines = []
    for q in reqs[:10]:
        repo, head = str(q.get("repo", "")), str(q.get("head", ""))
        if repo.lower() not in allowed or not head:
            lines.append(f"skipped {repo or '?'}:{head or '?'}: not a repo this box may push to")
            continue
        env_ = {k: v for k, v in os.environ.items() if k not in ("GH_TOKEN", "GITHUB_TOKEN")}
        try:
            r = subprocess.run(["gh", "pr", "create", "--repo", repo, "--head", head, "--base", str(q.get("base") or "main"),
                                "--title", str(q.get("title") or f"amux box {st['id']}")[:200],
                                "--body", (str(q.get("body") or "") + f"\n\nOpened for amux box {st['id']}.")[:20000]],
                               capture_output=True, text=True, timeout=120, env=env_)
        except (subprocess.TimeoutExpired, OSError) as e:
            # One slow or missing gh must not lose the others' URLs or the notes relay (review F1).
            lines.append(f"{repo}:{head}: gh pr create did not finish: {str(e)[:160]}")
            say(f"WARN verdict=box_pr_open_failed id={st['id']} repo={repo} head={head}: {str(e)[:160]}")
            continue
        url = next((w for w in r.stdout.split() if w.startswith("https://github.com/")), "")
        lines.append(url if r.returncode == 0 and url else f"{repo}:{head}: gh pr create failed: {(r.stdout + r.stderr).strip()[-200:]}")
        say(f"verdict=box_pr_opened_here id={st['id']} repo={repo} head={head} ok={r.returncode == 0} {url}")
    return lines


def cmd_send(a):
    """`amux box send ID [WORKER] --stdin`: a message from a worker here to a worker on the box."""
    st = load(a.id)
    g = Gcloud()
    g.project, g.zone, g.account = st.get("project", ""), st.get("zone", ""), st.get("account", "")
    text = sys.stdin.read() if a.stdin or not a.text else " ".join(a.text)
    if not text.strip():
        raise SystemExit("amux box send: nothing to send (pass text or --stdin)")
    origin = env("AMUX_SESSION") or "owner"
    body = f"[from {origin}, on the machine that started this box]\n{text.strip()}"
    rc, out, err = on_box(g, st, "sudo -u amux -H bash -lc " + shlex.quote(f"amux send {shlex.quote(a.worker)} --stdin"),
                          stdin=body, timeout=120)
    say(("verdict=box_message_sent " if rc == 0 else "WARN verdict=box_message_failed ")
        + f"id={st['id']} to={a.worker}" + ("" if rc == 0 else f": {(out + err).strip()[-200:]}"))
    return 0 if rc == 0 else 1


def move_import(g, st, with_data=False):
    """This server's move bundle without its workers (`amux export --no-workers`), imported into the
    box through its door as the owner (`amux import --to <door over the tunnel> --user`), the path
    a local amux takes into amux Cloud."""
    try:
        login = read_login(st["id"])
    except (OSError, ValueError):
        return False, f"no owner login for this box at {login_path(st['id'])}"
    cli = amux_cli()
    with tempfile.TemporaryDirectory(prefix="amux-box-move-") as tmp:
        bundle = str(Path(tmp) / "box.amuxmove.json")
        # Settings-type rows only, unless the owner asked for the data (--with-data): the CRM,
        # calendar and journal are the owner's records, and a box is a work machine.
        flags = ["--no-workers"] + ([] if with_data else ["--settings-only"])
        r = subprocess.run([cli, "export", bundle, *flags], capture_output=True, text=True, timeout=900)
        if r.returncode != 0:
            return False, f"amux export {' '.join(flags)} failed: {(r.stdout + r.stderr).strip()[-300:]}"
        exported = " ".join(l.strip() for l in r.stdout.splitlines() if l.strip().startswith(("exported", "config", "left out")))
        # The box is not this lane's server: no lane identity rides to it, only the owner login.
        child = {k: v for k, v in os.environ.items() if k not in ("AMUX_WORKER_TOKEN", "AMUX_SESSION", "AMUX_WORKER",
                                                                   "AMUX_STEP_UP", "AMUX_API")}
        child["AMUX_IMPORT_PASSWORD"] = login["password"]
        try:
            with Forward(g, st, 443) as port:
                r = subprocess.run([cli, "import", bundle, "--to", box_base(port), "--user", login["email"], "--yes"],
                                   env=child, capture_output=True, text=True, timeout=1800)
        except RuntimeError as e:
            return False, str(e)
    out = (r.stdout + r.stderr).strip()
    st["import"] = {"exported": exported, "result": out[-1500:], "exit": r.returncode}
    return r.returncode == 0, f"{exported}; import exit {r.returncode}: {' | '.join(out.splitlines()[-3:])[-400:]}"


def apply_config(g, st, include):
    """What the move bundle does not carry (server.env, the scope env files, settings prefs, CLI
    settings), over the SSH session's stdin."""
    try:
        cfg = collect_config(include)
    except OSError as e:
        return False, f"could not read this server's configuration: {e}"
    rc, out, err = on_box(g, st, "sudo -u amux -H sh -c 'umask 077; cd && tar -xzf - --no-same-owner'",
                          stdin=cfg["tar"], timeout=600)
    if rc != 0:
        return False, f"files: exit {rc}: {(out + err).strip()[-300:]}"
    payload = base64.b64encode(json.dumps({"server_env": cfg["server_env"], "prefs": cfg["prefs"],
                                           "forced": {"AMUX_RS_BIND": "127.0.0.1"}}).encode()).decode()
    rc, out, err = on_box(g, st, "sudo -u amux -H python3 -", stdin=f"PAYLOAD = {payload!r}\n{APPLY_ON_BOX}", timeout=600)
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
    return ok, detail


# The sign-in browser runs ON THE BOX: claude.ai turns headless Chrome away, and this server never
# opens a visible window on the owner's screen (browser_window_not_opened). Xvfb gives the box's Chrome
# a display; its DevTools port binds the box's 127.0.0.1 and reaches this machine only through an
# SSH forward. The same port number on both ends, because Chrome writes the Host it was asked on
# into every webSocketDebuggerUrl. The browser runs in its own session (setsid), so stopping it
# kills that process group by the pid file; a pkill -f pattern would also match the remote shell
# whose own command line carries the same words.
SIGNIN_KILL = "P=$HOME/.cache/amux-signin.pid; [ -f $P ] && kill -TERM -- -$(cat $P) 2>/dev/null; rm -f $P; "
SIGNIN_BROWSER_START = (
    "sudo sh -c 'command -v xvfb-run >/dev/null || DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "
    "--no-install-recommends xvfb xauth >/dev/null'; command -v google-chrome >/dev/null || "
    "{{ echo 'google-chrome is not installed on the box' >&2; exit 3; }}; "
    "sudo -u amux -H sh -c 'mkdir -p $HOME/.cache; " + SIGNIN_KILL + "rm -rf $HOME/.cache/amux-signin-chrome; "
    "setsid nohup xvfb-run -a -s \"-screen 0 1280x900x24\" google-chrome --user-data-dir=$HOME/.cache/amux-signin-chrome "
    "--remote-debugging-address=127.0.0.1 --remote-debugging-port={port} --remote-allow-origins=* "
    "--no-first-run --no-default-browser-check --disable-dev-shm-usage about:blank "
    ">/tmp/amux-signin-chrome.log 2>&1 </dev/null & echo $! > $HOME/.cache/amux-signin.pid'; "
    "for i in $(seq 30); do curl -s -m 2 -o /dev/null http://127.0.0.1:{port}/json/version && "
    "echo signin_browser=up && exit 0; sleep 1; done; tail -5 /tmp/amux-signin-chrome.log >&2; exit 4"
)
SIGNIN_BROWSER_STOP = ("sudo -u amux -H sh -c '" + SIGNIN_KILL + "rm -rf $HOME/.cache/amux-signin-chrome'; "
                       "echo signin_browser=stopped")


def run_claude_accounts(g, st, pairs):
    """cloud/desktop/claude-accounts.sh against the box. It signs each account in with the box's own
    token (never this Mac's) and skips a folder already signed in. The browser it drives is a headed
    Chrome on the box's virtual display, reached through an SSH forward; the emailed sign-in links
    are read through this machine's amux email."""
    script = env("AMUX_BOX_ACCOUNTS_SCRIPT")
    port = free_port()
    fwd = None
    r = None
    try:
        rc, out, err = on_box(g, st, SIGNIN_BROWSER_START.format(port=port), timeout=300)
        if rc != 0 or "signin_browser=up" not in out:
            return False, f"the box's sign-in browser did not start (exit {rc}): {(out + err).strip()[-300:]}"
        say(f"verdict=box_signin_browser_up id={st['id']} cdp=box:127.0.0.1:{port} forward=127.0.0.1:{port}")
        fwd = Forward(g, st, port, local=port)
        try:
            fwd.__enter__()
        except RuntimeError as e:
            return False, str(e)
        with tempfile.TemporaryDirectory(prefix="amux-box-acct-") as tmp:
            if not script:
                for rel in ("cloud/desktop/claude-accounts.sh", "cloud/desktop/claude-signin.mjs"):
                    (Path(tmp) / Path(rel).name).write_bytes(repo_bytes(rel))
                script = str(Path(tmp) / "claude-accounts.sh")
            ssh_cmd = shlex.join(remote_argv(g, st, "")[:-1])
            try:
                r = subprocess.run(["bash", script, st["id"], *pairs],
                                   env={**os.environ, "SSH_CMD": ssh_cmd, "BOX_USER": "amux", "CDP_PORT": str(port)},
                                   capture_output=True, text=True, timeout=int(env("AMUX_BOX_ACCOUNTS_TIMEOUT_S", "3600")))
            except subprocess.TimeoutExpired:
                return False, f"{len(pairs)} local account(s); claude-accounts.sh timed out"
    finally:
        if fwd is not None:
            fwd.close()
        _, out_stop, _ = on_box(g, st, SIGNIN_BROWSER_STOP, timeout=120)
        say(f"verdict=box_signin_browser_{'stopped' if 'signin_browser=stopped' in out_stop else 'stop_failed'} "
            f"id={st['id']} forward={'closed' if fwd is None or fwd.closed else 'open'}")
    lines = (r.stdout + r.stderr).strip().splitlines()
    for line in lines:
        say(f"  claude-accounts: {line}")
    done = next((l for l in reversed(lines) if l.startswith("done:")), f"exit {r.returncode}")
    return r.returncode == 0, f"{len(pairs)} local account(s), browser on the box; {done}"


def cmd_provision(a):
    st = load(a.id)
    if st.get("state") in ("deleted", "failed"):
        raise SystemExit(f"amux box: {st['id']} is {st['state']}")
    if st.get("bare", True):
        raise SystemExit(f"amux box: {st['id']} is bare (made with --bare or before boxes were hosts); "
                         "a host box is made by `amux box up`")
    g = Gcloud()
    g.project, g.zone, g.account = st["project"], st["zone"], st.get("account", "")
    return 0 if provision(g, st, a, only=a.only) else 5


VERIFY_HOST = r"""
echo amux_box_host_verify=1
curl -sk -m 5 -o /dev/null https://127.0.0.1:8824/health && echo amux_health=ok || echo amux_health=none
echo "listen_8824=$(ss -Htln | awk '$4 ~ /:8824$/ {print $4}' | paste -sd, -)"
echo "listen_public=$(ss -Htln | awk '{print $4}' | grep -vE '^(127\.|\[::1\]|\[::ffff:127\.)' | grep -vE ':22$' | paste -sd, -)"
sudo -u amux -i bash -s <<'AMUXEOF'
env_has() { grep -qE "^$1=." ~/.amux/server.env 2>/dev/null; }
for p in claude codex gemini; do command -v "$p" >/dev/null && echo "cli_$p=installed" || echo "cli_$p=missing"; done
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
        if guest():   # somebody else's cloud: signed in only with a key its place names for it
            check(f"{p}: none of our sign-ins is on it", not logged or bool(_PLACE["keys"]), f"box: {login}")
            continue
        check(f"{p} signed in as it is here", logged or not here[p],
              f"box: {login}; here: {'signed in' if here[p] else 'not signed in'}")
    local_n = len(local_claude_pairs())
    try:
        signed = int(kv.get("claude_accounts_signed", ""))
    except ValueError:
        signed = None
    providers["claude_accounts"] = {"signed_on_box": signed, "local": local_n, "measured": signed is not None}
    if guest():
        check("none of our Claude accounts is on it", not signed, f"{signed or 0} on the box")
        return providers
    check("Claude accounts signed in", signed is not None and signed >= local_n,
          f"{signed if signed is not None else '?'} of {local_n} local account(s)")
    return providers


def cmd_ls(a):
    rows = sorted(box_records(), key=lambda s: s["created"])
    if not rows:
        say("no boxes")
    for s in rows:
        if s.get("state") == "deleted" and not a.all:
            continue
        left = (s["expires"] - int(time.time())) // 60
        state, extra = s.get("state", "?"), ""
        if s.get("provider") == "gke" and state in ("running", "creating"):
            # A Job's state is the cluster's to say: Pending, Running, Succeeded or Failed, and its age.
            try:
                state, age = gke_helper().cluster_state_of(s, sys.modules[__name__])
                extra = f" age={age}"
            except Exception as e:  # noqa: BLE001 - a listing never dies on one unreadable cluster
                extra = f" (cluster unread: {str(e)[:80]})"
        where = f" in={s['place']['name']}" if s.get("place") else ""
        say(f"{s['id']:<34} {state:<18} {s['machine']:<16}{where} owner={s['owner']} left={left}m{extra} goal={s['goal'][:60]!r}")


def remote_cmd(rest: list) -> str:
    """One argument is a command line for the remote shell, as with ssh: `amux box ssh ID -- 'a; b'`
    runs both (shlex.join had quoted it into one program name, mxp-presales and mxp-tailspin,
    2026-12-14). Several arguments keep each one whole, so `-- sh -c 'a; b'` and the dashboard's
    `bash -lc '<cmd>'` reach the box with their script as one argument."""
    return rest[0] if len(rest) == 1 else shlex.join(rest)


def cmd_ssh(a):
    st = load(a.id)
    g = Gcloud()
    g.project, g.zone, g.account = st["project"], st["zone"], st.get("account", "")
    if is_modal(st):
        # No SSH into a Modal sandbox: a command runs through Modal's exec; without one, a shell.
        argv = remote_argv(g, st, remote_cmd(a.rest) if a.rest else "bash -l")
        os.execvp(argv[0], argv)
    if is_aws(st):
        argv = aws_helper().ssh(st, sys.modules[__name__]) + ([remote_cmd(a.rest)] if a.rest else [])
        os.execvp(argv[0], argv)
    if st.get("transport") == "tailscale":
        os.execvp("tailscale", ["tailscale", "ssh", st["id"]] + ([remote_cmd(a.rest)] if a.rest else []))
    cmd = g.base() + ["compute", "ssh", st["id"], f"--zone={st['zone']}", "--tunnel-through-iap"]
    if a.rest:
        cmd += ["--command", remote_cmd(a.rest)]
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


# ── Kubernetes (GKE) as a cloud for boxes (owner, 2026-12-24: "add gcp as a provider for amux box
# and do amux box in their cluster"). A GKE box is a Job in a cluster somebody else owns, so it has
# its own verbs' flags; scripts/amux-box-gke.py holds all of it and this file only routes to it.
GKE_VERBS = ("down", "reap", "ssh", "send", "pull", "verify", "provision", "logs", "results")
GKE_ONLY = ("targets", "request", "results", "logs")   # verbs no other provider has


def gke_route(argv: list) -> bool:
    """Whether this call is for a GKE box: `--provider gke`, AMUX_BOX_PROVIDER=gke on `up`, or a verb
    on a box whose record says gke. A named target (`--target`, `ls --targets`) and the verbs only
    this provider has are GKE's too."""
    if not argv or argv[0] in ("ui-relay", "_api"):
        return False
    own = argv[:argv.index("--")] if "--" in argv else argv
    if argv[0] in GKE_ONLY or any(x in ("--target", "--targets", "--from-request") or x.startswith(("--target=", "--from-request="))
                                  for x in own[1:]):
        return True
    for i, x in enumerate(own):
        if x == "--provider" and i + 1 < len(own):
            return own[i + 1] == "gke"
        if x.startswith("--provider="):
            return x.split("=", 1)[1] == "gke"
    if argv[0] == "up":
        return env("AMUX_BOX_PROVIDER") == "gke"
    if argv[0] in GKE_VERBS and len(own) > 1:
        for cand in (own[1], "box-" + own[1]):
            if re.fullmatch(r"[a-z0-9-]{1,64}", cand) and state_path(cand).exists():
                try:
                    return json.loads(state_path(cand).read_text()).get("provider") == "gke"
                except (OSError, ValueError):
                    return False
    return False


def gke_helper():
    return helper("gke")


def aws_helper():
    return helper("aws")


def job_helper():
    return helper("job")


_HELPERS: dict = {}


def helper(kind):
    """scripts/amux-box-<kind>.py as a module: the file beside this one, else the committed one from the
    amux checkout (the installed CLI ships amux-box.py alone, as modal_helper's note says)."""
    import importlib.util
    if kind in _HELPERS:
        return _HELPERS[kind]
    path = Path(__file__).resolve().parent / f"amux-box-{kind}.py"
    if not path.exists():
        data = repo_bytes(f"scripts/amux-box-{kind}.py")
        path = box_dir() / f"{kind}-src" / hashlib.sha256(data).hexdigest()[:16] / f"amux-box-{kind}.py"
        if not path.exists():
            path.parent.mkdir(parents=True, exist_ok=True)
            tmp = path.with_suffix(f".{os.getpid()}.tmp")
            tmp.write_bytes(data)
            os.replace(tmp, path)
    spec = importlib.util.spec_from_file_location(f"amux_box_{kind}", path)
    mod = _HELPERS[kind] = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def main(argv=None):
    argv = sys.argv[1:] if argv is None else list(argv)
    argv = choose_place(argv)
    if gke_route(argv):
        return gke_helper().main(argv, sys.modules[__name__])
    if argv[:1] in (["job"], ["image"], ["runner"], ["prove"], ["pool"]):
        return job_helper().main(argv, sys.modules[__name__])
    p = argparse.ArgumentParser(prog="amux box", description=__doc__.split("\n\n")[0])
    sub = p.add_subparsers(dest="cmd", required=True)
    up = sub.add_parser("up")
    up.add_argument("--goal", required=True)
    up.add_argument("--check", default=None, help="shell command; exit 0 ends the box (default: $AMUX_GOAL_CHECK)")
    up.add_argument("--ttl", default="4h")
    up.add_argument("--size", default="m", help="xs, s, m, hm, l, or that cloud's machine type")
    up.add_argument("--grant", action="append", default=[])
    up.add_argument("--owner", default="")
    up.add_argument("--standard", action="store_true", help="on-demand instead of spot")
    up.add_argument("--dry-run", action="store_true")
    up.add_argument("--bare", action="store_true", help="an empty machine: no amux, CLIs or configuration")
    up.add_argument("--no-accounts", action="store_true", help="skip the Claude account sign-ins")
    up.add_argument("--include-key", action="append", default=[], help="copy an env key the box allowlist keeps here")
    up.add_argument("--with-data", action="store_true", help="also move CRM, calendar and journal rows (default: settings only)")
    up.add_argument("--provider", default="", choices=["", "gcp", "modal", "aws"],
                    help="gcp (default, or AMUX_BOX_PROVIDER), modal or aws (--place NAME picks a named cloud account); gke has its own flags and verbs "
                         "(targets, request, results, logs: docs/design/amux-box.md, GKE)")
    up.add_argument("--agent", default="", choices=["", "codex", "claude", "gemini"],
                    help="the worker the box starts on its goal (default AMUX_BOX_AGENT, else codex)")
    up.add_argument("--no-worker", action="store_true", help="start no worker on the goal; you drive the box")
    up.add_argument("--task", default="", help="the board card this box works (default: a card filed on the owner's board)")
    up.add_argument("--check-on-box", default="", help="a done check run ON the box (default: the goal worker's result file)")
    up.add_argument("--workdir", default="", help="where the goal worker starts, under the box's home (e.g. ~/labeler)")
    up.add_argument("--dir", action="append", default=[], help="send a local folder: PATH[:DEST under the box's home]")
    up.add_argument("--repo", action="append", default=[], help="clone owner/name[:DEST] with a read-only token for it")
    pv = sub.add_parser("provision")
    pv.add_argument("id")
    pv.add_argument("--only", choices=["bootstrap", "ready", "import", "config", "files", "github", "accounts", "worker"])
    pv.add_argument("--dir", action="append", default=[])
    pv.add_argument("--repo", action="append", default=[])
    pv.add_argument("--no-accounts", action="store_true")
    pv.add_argument("--include-key", action="append", default=[])
    pv.add_argument("--with-data", action="store_true")
    qp = sub.add_parser("quote")
    qp.add_argument("--size", default="m")
    qp.add_argument("--ttl", default="4h")
    qp.add_argument("--standard", action="store_true")
    qp.add_argument("--all", action="store_true", help="quote every named size")
    qp.add_argument("--cpus", type=int, default=0, help="size a box: at least this many vCPUs")
    qp.add_argument("--ram-gb", type=float, default=0, help="size a box: at least this much memory")
    qp.add_argument("--gpu", default="", help="size a box: l4, a100, a100-80gb, h100 or rtx6000")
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
    sp_send = sub.add_parser("send")
    sp_send.add_argument("id")
    sp_send.add_argument("worker", nargs="?", default=GOAL_WORKER)
    sp_send.add_argument("text", nargs="*")
    sp_send.add_argument("--stdin", action="store_true")
    ur = sub.add_parser("ui-relay")
    ur.add_argument("id")
    ur.add_argument("port")
    pl = sub.add_parser("pull")
    pl.add_argument("id")
    pl.add_argument("path", help="a path under the box's amux home")
    pl.add_argument("--dest", default="", help="local folder (default ./<box id>)")
    pl.add_argument("--force", action="store_true")
    sub.add_parser("receipts")
    pc = sub.add_parser("places", help="the clouds a box can run in, by name")
    pc.add_argument("name", nargs="?", default="")
    pc.add_argument("--check", action="store_true", help="ask each cloud who we are there")
    pc.add_argument("--json", action="store_true")
    pc.add_argument("--aws-stack", default="", help="save NAME as the place this CloudFormation stack made (cloud/aws/boxes.yaml)")
    pc.add_argument("--aws-region", default="us-east-1")
    pc.add_argument("--aws-profile", default="", help="the AWS profile that may use the role the stack made")
    pc.add_argument("--aws-external-id-file", default="", help="a file holding the stack's ExternalId, so it is on no command line")
    pc.add_argument("--ours", action="store_true", help="our own cloud: its boxes get this server's settings, sign-ins and model keys")
    pc.add_argument("--title", default="", help="what people see, e.g. 'Acme (their AWS)'")
    vp = sub.add_parser("verify")
    vp.add_argument("id")
    vp.add_argument("--json", action="store_true")
    vp.add_argument("--no-ssh", action="store_true", help="check the cloud side only")
    a = p.parse_args(argv)
    if getattr(a, "rest", None) and a.rest[:1] == ["--"]:
        a.rest = a.rest[1:]
    return {"up": cmd_up, "quote": cmd_quote, "reap": cmd_reap, "down": cmd_down, "ls": cmd_ls,
            "ssh": cmd_ssh, "pull": cmd_pull, "send": cmd_send, "ui-relay": cmd_ui_relay, "receipts": cmd_receipts, "places": cmd_places, "verify": cmd_verify, "provision": cmd_provision}[a.cmd](a) or 0


if __name__ == "__main__":
    sys.exit(main())
