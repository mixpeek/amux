#!/usr/bin/env python3
"""Kubernetes (GKE) as a provider for `amux box` (owner, 2026-12-24: "add gcp as a provider for amux
box and do amux box in their cluster"). A GKE box is one Kubernetes Job with one pod, in a cluster
and namespace somebody else owns, so the data it works on stays in that cluster.

scripts/amux-box.py loads this module for every call that names `--provider gke` and for every verb
on a box whose record says provider gke. Everything goes through kubectl, with the context and
namespace named on every call.

    amux box up NAME --provider gke --context CTX --namespace NS --image IMAGE
                [--cpu N] [--memory NGi] [--gpu N] [--node-selector k=v ...]
                [--toleration key=value:Effect ...] [--service-account KSA]
                [--env-from-secret NAME ...] [--label k=v ...] [--ttl 4h] [--delete-after YYYY-MM-DD]
                [--script FILE] [--pull-allow /scratch/out ...] [--allow-pending] [--wait 300]
                [--config FILE] [--gate-ack] [--dry-run]
    amux box ls --provider gke --context CTX --namespace NS      (Jobs in the cluster, by label)
    amux box ssh ID [-- COMMAND]                                 (kubectl exec)
    amux box send ID [--stdin] -- COMMAND                        (kubectl exec, your stdin passed in)
    amux box send ID --file LOCAL --to /scratch/x | --dir LOCAL --to /scratch/d
    amux box pull ID PATH ... --allow PREFIX [--dest DIR] [--force]
    amux box logs ID [--tail N]
    amux box verify ID [--json]
    amux box down ID [--why TEXT] [--dry-run] [--gate-ack]       (server-side preview, then delete)
    amux box reap ID | amux box reap --provider gke --context CTX --namespace NS [--all-owners] [--dry-run]
    amux box quote --provider gke [--cpu N --memory NGi --gpu N --gpu-type T | --machine M] [--ttl 4h]

What it never does: make a namespace, a node pool, a service account or an IAM binding. Those belong
to the cluster's owner and are made through that cluster's own change path; `up` stops with the
missing piece named. Nothing secret goes on a command line: `--env-from-secret` names an existing
Secret, and file contents travel on kubectl's stdin. A Secret is only ever looked up with kubectl's
default table output, which carries no data. The box's logs are read only by `amux box logs`.

Config is a JSON file: `--config`, else AMUX_BOX_GKE_CONFIG, else ~/.amux/boxes/gke.json. Keys:
context, namespace, image, service_account, cpu, memory, gpu, gpu_resource, node_selector {k: v},
tolerations ["key=value:Effect"], labels {k: v}, env_from_secret [names], scratch_path, scratch_size,
pull_allow [paths], kubectl, prices {cpu_hour, memory_gib_hour, gpu_hour {type: usd}, machine_hour
{type: usd}}, mutation_gate_cmd, mutation_gate_namespaces [globs]. A flag wins over the file, the
file over AMUX_BOX_GKE_CONTEXT, _NAMESPACE, _IMAGE, _GATE_CMD and _GATE_NAMESPACES.
"""

from __future__ import annotations

import argparse
import datetime as dt
import fnmatch
import json
import os
import posixpath
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import time
from pathlib import Path

BOX_LABEL = "amux.io/box"
OWNER_LABEL = "amux.io/owner"
DELETE_AFTER_LABEL = "amux.io/delete-after"
CONTAINER = "box"
NAME_OK = re.compile(r"^[a-z0-9]([a-z0-9-]*[a-z0-9])?$")
LABEL_VALUE_OK = re.compile(r"^([A-Za-z0-9]([A-Za-z0-9_.-]{0,61}[A-Za-z0-9])?)?$")
LABEL_KEY_OK = re.compile(r"^([a-z0-9]([a-z0-9.-]{0,251}[a-z0-9])?/)?[A-Za-z0-9]([A-Za-z0-9_.-]{0,61}[A-Za-z0-9])?$")
QUANTITY_OK = re.compile(r"^\d+(\.\d+)?(m|[KMGT]i?)?$")
SCRIPT_MAX = 256 * 1024
GKE_CONTEXT = re.compile(r"^gke_([^_]+)_([^_]+)_(.+)$")
POOL_LABEL = "cloud.google.com/gke-nodepool"

B = None  # scripts/amux-box.py's module: env(), say(), box_dir(), load(), save(), slug(), parse_ttl()


def stop(msg: str, code: int = 2):
    print(f"amux box (gke): {msg}", file=sys.stderr)
    raise SystemExit(code)


def note(msg: str):
    print(msg, file=sys.stderr, flush=True)


# ── config ───────────────────────────────────────────────────────────────────

def config_path(a) -> Path | None:
    p = getattr(a, "config", "") or B.env("AMUX_BOX_GKE_CONFIG")
    if p:
        return Path(p).expanduser()
    d = B.box_dir() / "gke.json"
    return d if d.exists() else None


def load_config(a) -> dict:
    p = config_path(a)
    if p is None:
        return {}
    try:
        cfg = json.loads(p.read_text())
    except OSError as e:
        stop(f"config {p} cannot be read: {e}")
    except ValueError as e:
        stop(f"config {p} is not JSON: {e}")
    if not isinstance(cfg, dict):
        stop(f"config {p} must be a JSON object")
    cfg["_path"] = str(p)
    return cfg


def pick(a, cfg: dict, name: str, envname: str = "", default=""):
    v = getattr(a, name, None)
    if v not in (None, "", [], 0):
        return v
    if cfg.get(name) not in (None, "", [], {}):
        return cfg[name]
    return (B.env(envname) if envname else "") or default


def kv_pairs(items, what: str) -> dict:
    out = {}
    for x in items or []:
        k, sep, v = x.partition("=")
        if not sep or not k:
            stop(f"{what} {x!r} is not key=value")
        out[k] = v
    return out


def parse_toleration(s: str) -> dict:
    """key=value:Effect, key:Effect (any value), key=value or key (any effect)."""
    body, _, effect = s.partition(":")
    key, eq, value = body.partition("=")
    if not key:
        stop(f"--toleration {s!r} is not key=value:Effect")
    if effect and effect not in ("NoSchedule", "PreferNoSchedule", "NoExecute"):
        stop(f"--toleration {s!r}: effect must be NoSchedule, PreferNoSchedule or NoExecute")
    t = {"key": key, "operator": "Equal", "value": value} if eq else {"key": key, "operator": "Exists"}
    if effect:
        t["effect"] = effect
    return t


def quantity(v, what: str, unit: str = "") -> str:
    s = str(v).strip()
    if unit and re.fullmatch(r"\d+(\.\d+)?", s):
        s += unit
    if not QUANTITY_OK.match(s):
        stop(f"{what} {v!r} is not a Kubernetes quantity (like 4, 500m or 16Gi)")
    return s


def cores(q: str) -> float:
    return float(q[:-1]) / 1000 if q.endswith("m") else float(q)


def gib(q: str) -> float:
    m = re.fullmatch(r"(\d+(?:\.\d+)?)([KMGT]i?)?", q)
    mult = {"": 1 / 2**30, "K": 1e3 / 2**30, "M": 1e6 / 2**30, "G": 1e9 / 2**30, "T": 1e12 / 2**30,
            "Ki": 2**10 / 2**30, "Mi": 2**20 / 2**30, "Gi": 1.0, "Ti": 1024.0}[m[2] or ""]
    return float(m[1]) * mult


def box_id(name: str) -> str:
    if not NAME_OK.match(name or ""):
        stop(f"box name {name!r} must be lowercase letters, digits and dashes")
    bid = name if name.startswith("box-") else f"box-{name}"
    if len(bid) > 63:
        stop(f"box id {bid!r} is longer than 63 characters")
    return bid


def check_labels(labels: dict, what: str):
    for k, v in labels.items():
        if not LABEL_KEY_OK.match(k) or not LABEL_VALUE_OK.match(str(v)):
            stop(f"{what} {k}={v} is not a valid Kubernetes label")


# ── kubectl ──────────────────────────────────────────────────────────────────

class Kube:
    def __init__(self, context: str, namespace: str, binary: str = ""):
        self.context, self.namespace = context, namespace
        self.binary = binary or B.env("AMUX_BOX_KUBECTL") or "kubectl"

    def argv(self, args: list, ns: bool = True) -> list:
        return [self.binary, "--context", self.context] + (["-n", self.namespace] if ns else []) + list(args)

    def run(self, args: list, stdin: bytes | None = None, ns: bool = True, timeout: int = 120):
        try:
            r = subprocess.run(self.argv(args, ns), input=stdin, capture_output=True, timeout=timeout)
        except FileNotFoundError:
            stop(f"{self.binary} is not on PATH")
        except subprocess.TimeoutExpired:
            return 124, "", f"kubectl {' '.join(args[:3])} did not answer in {timeout} s"
        return r.returncode, r.stdout.decode(errors="replace"), r.stderr.decode(errors="replace")

    def json(self, args: list, ns: bool = True):
        rc, out, err = self.run(args + ["-o", "json"], ns=ns)
        if rc != 0:
            return None, err.strip()
        try:
            return json.loads(out), ""
        except ValueError as e:
            return None, f"kubectl answered something that is not JSON: {e}"


def missing(err: str) -> bool:
    return "NotFound" in err or "not found" in err


def forbidden(err: str) -> bool:
    return "Forbidden" in err or "forbidden" in err


# ── the Job ──────────────────────────────────────────────────────────────────

def render(o: dict) -> dict:
    """The Job for one box. Everything in it comes from `o`; nothing here knows any cluster."""
    labels = {**o.get("labels", {}), BOX_LABEL: o["id"], OWNER_LABEL: o["owner"], DELETE_AFTER_LABEL: o["delete_after"]}
    res = {"cpu": o["cpu"], "memory": o["memory"]}
    limits = dict(res)
    if o.get("gpu"):
        limits[o.get("gpu_resource") or "nvidia.com/gpu"] = str(int(o["gpu"]))
    scratch = o.get("scratch_path") or "/scratch"
    container = {
        "name": CONTAINER, "image": o["image"],
        "command": ([o.get("shell") or "/bin/sh", "-c", o["script"]] if o.get("script") else ["sleep", "infinity"]),
        "workingDir": scratch,
        "resources": {"requests": res, "limits": limits},
        "volumeMounts": [{"name": "scratch", "mountPath": scratch}],
    }
    if o.get("env_from_secret"):
        container["envFrom"] = [{"secretRef": {"name": n}} for n in o["env_from_secret"]]
    pod = {
        "restartPolicy": "Never",
        "containers": [container],
        "volumes": [{"name": "scratch", "emptyDir": ({"sizeLimit": o["scratch_size"]} if o.get("scratch_size") else {})}],
    }
    if o.get("service_account"):
        pod["serviceAccountName"] = o["service_account"]
    if o.get("node_selector"):
        pod["nodeSelector"] = o["node_selector"]
    if o.get("tolerations"):
        pod["tolerations"] = o["tolerations"]
    return {
        "apiVersion": "batch/v1", "kind": "Job",
        "metadata": {"name": o["id"], "namespace": o["namespace"], "labels": labels},
        "spec": {
            "backoffLimit": 0,
            "activeDeadlineSeconds": int(o["ttl_s"]),
            "ttlSecondsAfterFinished": int(o["keep_finished_s"]),
            "template": {"metadata": {"labels": labels}, "spec": pod},
        },
    }


def tolerated(taint: dict, tolerations: list) -> bool:
    for t in tolerations:
        if t.get("effect") and t["effect"] != taint.get("effect"):
            continue
        if t.get("operator") == "Exists":
            if not t.get("key") or t["key"] == taint.get("key"):
                return True
        elif t.get("key") == taint.get("key") and t.get("value", "") == taint.get("value", ""):
            return True
    return False


def node_fit(nodes: list, o: dict) -> tuple:
    """(usable node names, why each other node cannot take the pod)."""
    gpu_res = o.get("gpu_resource") or "nvidia.com/gpu"
    tolerations = list(o.get("tolerations") or [])
    if o.get("gpu"):
        # Kubernetes adds this toleration itself to a pod that asks for the resource.
        tolerations.append({"key": gpu_res, "operator": "Exists"})
    usable, why = [], []
    for n in nodes:
        name = n.get("metadata", {}).get("name", "?")
        bad = [t for t in n.get("spec", {}).get("taints") or []
               if t.get("effect") in ("NoSchedule", "NoExecute") and not tolerated(t, tolerations)]
        if bad:
            why.append(f"{name}: taint " + ", ".join(f"{t.get('key')}={t.get('value', '')}:{t.get('effect')}" for t in bad)
                       + " has no --toleration")
            continue
        if o.get("gpu"):
            have = n.get("status", {}).get("allocatable", {}).get(gpu_res, "0")
            if not str(have).isdigit() or int(have) < int(o["gpu"]):
                why.append(f"{name}: {have} {gpu_res} allocatable, {o['gpu']} asked")
                continue
        usable.append(name)
    return usable, why


def pool_can_scale(o: dict) -> tuple:
    """(True | False | None, why). None means it could not be read. Reads only."""
    pool = (o.get("node_selector") or {}).get(POOL_LABEL)
    m = GKE_CONTEXT.match(o["context"])
    if not pool:
        return None, f"the selector names no node pool ({POOL_LABEL}=<pool>)"
    if not m:
        return None, f"context {o['context']} is not a gke_<project>_<location>_<cluster> name"
    if not shutil.which("gcloud"):
        return None, "gcloud is not on PATH"
    project, location, cluster = m[1], m[2], m[3]
    argv = ["gcloud", "container", "node-pools", "describe", pool, f"--cluster={cluster}", f"--location={location}",
            f"--project={project}", "--format=json"]
    if B.env("AMUX_BOX_ACCOUNT"):
        argv.append(f"--account={B.env('AMUX_BOX_ACCOUNT')}")
    try:
        r = subprocess.run(argv, capture_output=True, text=True, timeout=90)
    except subprocess.TimeoutExpired:
        return None, "gcloud did not answer in 90 s"
    if r.returncode != 0:
        if "NOT_FOUND" in r.stderr or "not found" in r.stderr.lower():
            return False, f"node pool {pool} does not exist in cluster {cluster}"
        return None, "gcloud could not read the node pool: " + r.stderr.strip()[-200:]
    try:
        auto = (json.loads(r.stdout) or {}).get("autoscaling") or {}
    except ValueError:
        return None, "gcloud answered something that is not JSON"
    top = max(int(auto.get("maxNodeCount") or 0), int(auto.get("totalMaxNodeCount") or 0))
    if auto.get("enabled") and top > 0:
        return True, f"node pool {pool} autoscales up to {top} node(s)"
    return False, f"node pool {pool} has autoscaling off, so it cannot add a node"


def preflight(k: Kube, o: dict, allow_pending: bool):
    """Read-only checks before anything is made. Each stop names the missing piece and whose it is."""
    ns, ctx = o["namespace"], o["context"]
    rc, _, err = k.run(["get", "namespace", ns, "-o", "name"], ns=False)
    if rc != 0:
        if missing(err):
            stop(f"namespace {ns} does not exist in context {ctx}. amux box never creates a namespace: "
                 "ask the cluster's owner to make it through that cluster's change path.", 3)
        if not forbidden(err):
            stop(f"could not read namespace {ns} in context {ctx}: {err.strip()[-300:]}", 3)
        note(f"WARN verdict=box_gke_namespace_unread namespace={ns}: this identity may not read namespaces; going on")
    rc, out, err = k.run(["auth", "can-i", "create", "jobs.batch"])
    if out.strip() != "yes":
        stop(f"this identity may not create Jobs in namespace {ns} of {ctx} ({(out + err).strip()[-200:] or 'no'}). "
             "amux box never makes a role binding: ask the cluster's owner.", 3)
    if o.get("service_account"):
        rc, _, err = k.run(["get", "serviceaccount", o["service_account"], "-o", "name"])
        if rc != 0:
            stop((f"service account {o['service_account']} does not exist in namespace {ns}. amux box never creates "
                  "a service account or an IAM binding: ask the cluster's owner.") if missing(err)
                 else f"could not read service account {o['service_account']}: {err.strip()[-300:]}", 3)
    for name in o.get("env_from_secret") or []:
        # Default output only: a table of metadata, never the Secret's data.
        rc, _, err = k.run(["get", "secret", name])
        if rc != 0:
            stop((f"Secret {name} does not exist in namespace {ns}. amux box never creates a Secret.") if missing(err)
                 else f"could not look up Secret {name}: {err.strip()[-300:]}", 3)
    rc, _, err = k.run(["get", "job", o["id"], "-o", "name"])
    if rc == 0:
        stop(f"a Job named {o['id']} already exists in {ns}; pick another name or `amux box down {o['id']}`", 3)
    if not (o.get("node_selector") or o.get("gpu")):
        return
    sel = ",".join(f"{a}={b}" for a, b in sorted((o.get("node_selector") or {}).items()))
    nodes, err = k.json(["get", "nodes"] + (["-l", sel] if sel else []), ns=False)
    if nodes is None:
        note(f"WARN verdict=box_gke_nodes_unread: {err[-200:]}; whether a node fits was not checked")
        return
    items = nodes.get("items") or []
    usable, why = node_fit(items, o)
    if usable:
        B.say(f"verdict=box_gke_nodes_fit n={len(usable)} selector={sel or '(none)'}")
        return
    if items:
        stop(f"{len(items)} node(s) match {sel or 'the cluster'} and none can take this box: " + "; ".join(why[:4])
             + ". amux box never changes a node pool.", 3)
    can, reason = pool_can_scale(o)
    if can:
        B.say(f"verdict=box_gke_pool_will_scale selector={sel}: no node now, {reason}")
        return
    if can is False:
        stop(f"no node matches {sel}, and {reason}. amux box never makes or resizes a node pool: "
             "ask the cluster's owner.", 3)
    if allow_pending:
        note(f"WARN verdict=box_gke_no_node selector={sel}: no node matches now and {reason}; --allow-pending, "
             "so the Job is made and waits Pending until a node appears or its deadline ends it")
        return
    stop(f"no node matches {sel}, and whether a pool can scale up for it could not be read ({reason}). "
         "Pass --allow-pending to make the Job anyway; it then waits Pending until a node appears or its deadline ends it.", 3)


# ── the gate before a change in a guarded namespace ──────────────────────────

def gate_settings(cfg: dict, st: dict | None = None) -> tuple:
    cmd = cfg.get("mutation_gate_cmd") or B.env("AMUX_BOX_GKE_GATE_CMD") or (st or {}).get("mutation_gate_cmd") or ""
    pats = cfg.get("mutation_gate_namespaces")
    if pats is None:
        e = B.env("AMUX_BOX_GKE_GATE_NAMESPACES")
        pats = [x.strip() for x in e.split(",") if x.strip()] if e else (st or {}).get("mutation_gate_namespaces") or []
    return cmd, list(pats)


def gate(cfg: dict, k: Kube, what: str, ack: bool, st: dict | None = None):
    """Before a create or delete in a namespace the config guards: run the configured gate command
    here and refuse unless it exits 0. The caller cannot pass it by saying so: --gate-ack is accepted
    for old command lines and decides nothing. A gate that is configured but not on this machine is a
    refusal, never a pass (vision A14: a gate holds the mutation, and the gate can fail)."""
    cmd, pats = gate_settings(cfg, st)
    if not cmd or (pats and not any(fnmatch.fnmatch(k.namespace, p) for p in pats)):
        return
    try:
        parts = shlex.split(cmd)
        script = os.path.expanduser(parts[0])
    except (ValueError, IndexError):
        stop(f"mutation_gate_cmd {cmd!r} is not a command line")
    fill = {"{context}": k.context, "{namespace}": k.namespace, "{what}": what}
    argv = [script]
    for part in parts[1:]:
        for key, val in fill.items():
            part = part.replace(key, val)
        argv.append(part)
    line = " ".join(shlex.quote(x) for x in argv)
    if not (os.path.exists(script) or shutil.which(script)):
        stop(f"namespace {k.namespace} is guarded and its gate is not on this machine ({script}). "
             f"Nothing was changed.", 4)
    try:
        r = subprocess.run(argv, capture_output=True, text=True, timeout=120, stdin=subprocess.DEVNULL)
    except subprocess.TimeoutExpired:
        stop(f"namespace {k.namespace} is guarded and its gate did not finish in 120 s:\n\n    {line}\n\n"
             f"Nothing was changed.", 4)
    except OSError as e:
        stop(f"namespace {k.namespace} is guarded and its gate could not be run ({e}):\n\n    {line}\n\n"
             f"Nothing was changed.", 4)
    out = ((r.stdout or "") + (r.stderr or "")).strip()
    if out:
        note(out)
    if r.returncode != 0:
        stop(f"namespace {k.namespace} is guarded and its gate refused (exit {r.returncode}):\n\n    {line}\n\n"
             f"Nothing was changed.", 4)
    B.say(f"verdict=box_gke_gate_passed namespace={k.namespace} gate={line}")
    if ack:
        note("note: --gate-ack decides nothing now; the gate was run here and passed")


# ── price ────────────────────────────────────────────────────────────────────

def estimate(cfg: dict, cpu: str, memory: str, gpu: int, gpu_type: str = "", machine: str = "") -> dict:
    prices = cfg.get("prices") or {}
    src = f"estimate from the prices in {cfg.get('_path', 'the config')}"
    if not prices:
        return {"measured": False, "why_unmeasured": "no prices in the gke config (prices: cpu_hour, memory_gib_hour, "
                                                     "gpu_hour {type: usd}, machine_hour {type: usd})"}
    if machine:
        usd = (prices.get("machine_hour") or {}).get(machine)
        if usd is None:
            return {"measured": False, "why_unmeasured": f"no machine_hour price for {machine} in the gke config"}
        return {"measured": True, "estimate": True, "usd_hour": round(float(usd), 4), "source": src, "basis": f"one {machine} node"}
    if prices.get("cpu_hour") is None or prices.get("memory_gib_hour") is None:
        return {"measured": False, "why_unmeasured": "the gke config's prices lack cpu_hour or memory_gib_hour"}
    usd = cores(cpu) * float(prices["cpu_hour"]) + gib(memory) * float(prices["memory_gib_hour"])
    basis = f"{cpu} CPU, {memory}"
    if gpu:
        table = prices.get("gpu_hour") or {}
        rate = table.get(gpu_type) if gpu_type else None
        if rate is None:
            rate = table.get("default")
        if rate is None:
            return {"measured": False, "why_unmeasured": f"no gpu_hour price for {gpu_type or 'default'} in the gke config"}
        usd += gpu * float(rate)
        basis += f", {gpu} GPU ({gpu_type or 'default'})"
    return {"measured": True, "estimate": True, "usd_hour": round(usd, 4), "source": src, "basis": basis}


def price_line(q: dict, ttl_s: int) -> str:
    if not q.get("measured"):
        return f"cost: unmeasured ({q['why_unmeasured']})"
    return (f"cost: about {q['usd_hour']:.3f} USD/h, at most about {q['usd_hour'] * ttl_s / 3600:.2f} USD over "
            f"{ttl_s / 3600:g} h. This is an estimate ({q['basis']}; {q['source']}). The cluster's owner pays "
            "for the node, and a node shared with other pods costs them the same either way.")


# ── records ──────────────────────────────────────────────────────────────────

def record(box_arg: str) -> dict:
    for cand in (box_arg, f"box-{box_arg}"):
        p = B.state_path(cand)
        if p.exists():
            st = json.loads(p.read_text())
            if st.get("provider") != "gke":
                stop(f"{cand} is not a gke box")
            return st
    stop(f"no box {box_arg} (amux box ls)")


def kube_of(st: dict, cfg: dict) -> Kube:
    return Kube(st["context"], st["namespace"], st.get("kubectl") or cfg.get("kubectl") or "")


def ts(s: str | None) -> int | None:
    if not s:
        return None
    try:
        return int(dt.datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp())
    except ValueError:
        return None


def job_phase(job: dict) -> str:
    status = job.get("status") or {}
    for c in status.get("conditions") or []:
        if c.get("status") == "True" and c.get("type") == "Complete":
            return "succeeded"
        if c.get("status") == "True" and c.get("type") == "Failed":
            return f"failed ({c.get('reason') or '?'})"
    return "active" if status.get("active") else "pending"


def job_ended(job: dict) -> int | None:
    status = job.get("status") or {}
    if status.get("completionTime"):
        return ts(status["completionTime"])
    for c in status.get("conditions") or []:
        if c.get("status") == "True" and c.get("type") == "Failed":
            return ts(c.get("lastTransitionTime"))
    return None


def past_delete_after(date: str, today: dt.date | None = None) -> bool:
    try:
        d = dt.date.fromisoformat(date)
    except (TypeError, ValueError):
        return False
    return (today or dt.datetime.now(dt.timezone.utc).date()) > d


def write_receipt(st: dict, why: str, job: dict | None, errors: list):
    now = int(time.time())
    first = st.get("receipt") or {}
    if first.get("ended"):
        started, ended, why = first["started"], first["ended"], first["why"]
    else:
        started = (ts((job or {}).get("status", {}).get("startTime")) if job else None) or st["created"]
        ended = (job_ended(job) if job else None) or (min(now, st["expires"]) if job is None else now)
    hours = max(0.0, (ended - started) / 3600)
    q = st.get("quote") or {}
    usd = round(hours * q["usd_hour"], 2) if q.get("measured") else None
    receipt = {"id": st["id"], "owner": st["owner"], "goal": st.get("goal", ""), "why": why, "machine": st["machine"],
               "provider": "gke", "context": st["context"], "namespace": st["namespace"], "spot": False,
               "hours": round(hours, 2), "usd": usd, "usd_hour": q.get("usd_hour"), "estimate": True,
               "price_source": q.get("source") or q.get("why_unmeasured"), "measured": bool(q.get("measured")),
               "started": started, "ended": ended, "cleanup_errors": errors, "grants": [], "host": "bare"}
    with open(B.box_dir() / "receipts.jsonl", "a") as f:
        f.write(json.dumps(receipt) + "\n")
    st["state"], st["receipt"] = ("deleted" if not errors else "cleanup_incomplete"), receipt
    B.save(st)
    money = f"about {usd:.2f} USD (estimate)" if usd is not None else "USD unmeasured"
    B.say(("WARN verdict=box_cleanup_incomplete " if errors else "verdict=box_deleted ") + json.dumps(receipt))
    B.say(f"amux box receipt: {st['id']} ended ({why}) after {hours:.2f} h, {money}, {st['machine']} in "
          f"{st['namespace']} of {st['context']}.")


def delete_job(k: Kube, name: str, dry_run: bool) -> tuple:
    """The server's own preview of the delete, then the delete: two kubectl calls. Returns
    (state, detail) where state is deleted, previewed, gone or failed."""
    rc, out, err = k.run(["delete", "job", name, "--dry-run=server", "-o", "name"])
    if rc != 0:
        return ("gone", "") if missing(err) else ("failed", "preview: " + err.strip()[-300:])
    B.say(f"preview (server dry run, nothing deleted): {out.strip()} in {k.namespace} of {k.context}")
    if dry_run:
        return "previewed", out.strip()
    rc, out, err = k.run(["delete", "job", name, "--wait=false"], timeout=180)
    if rc != 0:
        return ("gone", "") if missing(err) else ("failed", "delete: " + err.strip()[-300:])
    return "deleted", out.strip()


# ── verbs ────────────────────────────────────────────────────────────────────

def cmd_up(a):
    cfg = load_config(a)
    owner = B.slug(a.owner or B.env("AMUX_SESSION"), 50)
    if owner == "unknown":
        stop("no owner (run it from a worker, or pass --owner)")
    context = pick(a, cfg, "context", "AMUX_BOX_GKE_CONTEXT")
    namespace = pick(a, cfg, "namespace", "AMUX_BOX_GKE_NAMESPACE")
    image = pick(a, cfg, "image", "AMUX_BOX_GKE_IMAGE")
    for what, v in (("--context", context), ("--namespace", namespace), ("--image", image)):
        if not v:
            stop(f"{what} is required (a flag, the config file, or AMUX_BOX_GKE_{what[2:].upper()})")
    ttl = B.parse_ttl(pick(a, cfg, "ttl", default="4h"))
    keep = B.parse_ttl(pick(a, cfg, "keep_finished", default="1h"))
    now = int(time.time())
    today = dt.datetime.now(dt.timezone.utc).date()
    delete_after = a.delete_after or dt.datetime.fromtimestamp(now + ttl, dt.timezone.utc).date().isoformat()
    try:
        if dt.date.fromisoformat(delete_after) < today:
            stop(f"--delete-after {delete_after} is already past")
    except ValueError:
        stop(f"--delete-after {delete_after!r} is not a date like 2026-12-31")
    labels = {**(cfg.get("labels") or {}), **kv_pairs(a.label, "--label")}
    reserved = [x for x in labels if x.startswith("amux.io/")]
    if reserved:
        stop(f"--label {reserved[0]} is set by amux box itself")
    check_labels(labels, "--label")
    selector = {**(cfg.get("node_selector") or {}), **kv_pairs(a.node_selector, "--node-selector")}
    check_labels(selector, "--node-selector")
    script = ""
    if a.script:
        data = Path(a.script).expanduser().read_bytes()
        if len(data) > SCRIPT_MAX:
            stop(f"--script {a.script} is {len(data)} bytes; the limit is {SCRIPT_MAX}. Send it with `amux box send --file`.")
        script = data.decode()
    gpu = int(pick(a, cfg, "gpu", default=0) or 0)
    o = {
        "id": box_id(a.name), "owner": owner, "context": context, "namespace": namespace, "image": image,
        "cpu": quantity(pick(a, cfg, "cpu", default="2"), "--cpu"),
        "memory": quantity(pick(a, cfg, "memory", default="8Gi"), "--memory", "Gi"),
        "gpu": gpu, "gpu_resource": cfg.get("gpu_resource") or "nvidia.com/gpu",
        "node_selector": selector,
        "tolerations": [parse_toleration(t) for t in (a.toleration or cfg.get("tolerations") or [])],
        "service_account": pick(a, cfg, "service_account"),
        "env_from_secret": list(a.env_from_secret or cfg.get("env_from_secret") or []),
        "labels": labels, "delete_after": delete_after, "ttl_s": ttl, "keep_finished_s": keep,
        "scratch_path": cfg.get("scratch_path") or "/scratch", "scratch_size": pick(a, cfg, "scratch_size"),
        "script": script, "shell": a.shell,
    }
    manifest = render(o)
    if a.dry_run:
        # The manifest alone on stdout, so it can be read or piped; no kubectl call is made.
        print(json.dumps(manifest, indent=2))
        note(f"dry-run: nothing was created. This Job would go to namespace {namespace} of context {context}.")
        return 0
    k = Kube(context, namespace, cfg.get("kubectl") or "")
    q = estimate(cfg, o["cpu"], o["memory"], gpu, a.gpu_type, a.machine)
    cap = B.env("AMUX_BOX_CAP_CHECK")
    if cap:
        r = subprocess.run(["bash", "-c", cap], capture_output=True, text=True, timeout=120,
                           env={**os.environ, "AMUX_BOX_OWNER": owner, "AMUX_BOX_PROVIDER": "gke",
                                "AMUX_BOX_USD_DAY": str(round(q["usd_hour"] * 24, 2)) if q.get("measured") else ""})
        if r.returncode != 0:
            B.say(f"verdict=box_refused_over_cap owner={owner} exit={r.returncode}")
            B.say((r.stdout + r.stderr).strip()[-800:])
            return 3
    if B.state_path(o["id"]).exists() and json.loads(B.state_path(o["id"]).read_text()).get("state") in ("running", "creating"):
        stop(f"a box named {o['id']} is already recorded as running here (amux box ls)", 3)
    preflight(k, o, a.allow_pending)
    gate(cfg, k, f"amux box up {o['id']}", a.gate_ack)
    gate_cmd, gate_ns = gate_settings(cfg)
    st = {"id": o["id"], "owner": owner, "goal": a.goal or "", "provider": "gke", "transport": "kubectl",
          "context": context, "namespace": namespace, "job": o["id"], "image": image, "kubectl": cfg.get("kubectl") or "",
          "machine": f"gke {o['cpu']} CPU / {o['memory']}" + (f" / {gpu} GPU" if gpu else ""),
          "spot": False, "ttl_s": ttl, "created": now, "expires": now + ttl, "delete_after": delete_after,
          "labels": manifest["metadata"]["labels"], "grants": [], "quote": q, "state": "creating", "bare": True,
          "pull_allow": list(a.pull_allow or cfg.get("pull_allow") or []), "scratch_path": o["scratch_path"],
          "mutation_gate_cmd": gate_cmd, "mutation_gate_namespaces": gate_ns,
          "project": "", "zone": namespace, "account": "", "cwd": os.getcwd()}
    B.save(st)
    # `create`, so a Job that already exists is an error and never an edit of somebody's Job.
    rc, out, err = k.run(["create", "-f", "-"], stdin=json.dumps(manifest).encode(), timeout=180)
    if rc != 0:
        st["state"], st["error"] = "failed", err.strip()[-2000:]
        B.save(st)
        B.say(f"WARN verdict=box_create_failed id={o['id']} provider=gke: {err.strip()[-400:]}")
        return 1
    st["state"] = "running"
    B.save(st)
    B.say(f"verdict=box_up id={o['id']} owner={owner} provider=gke context={context} namespace={namespace} "
          f"job={out.strip() or o['id']} ttl={ttl / 3600:g}h delete_after={delete_after}")
    B.say(price_line(q, ttl))
    B.say(f"ends: the cluster stops it {ttl / 3600:g} h after the Job starts (activeDeadlineSeconds) and removes the "
          f"finished Job {keep / 3600:g} h later (ttlSecondsAfterFinished); `amux box down {o['id']}` ends it sooner.")
    if a.wait:
        rc, out, err = k.run(["wait", "--for=condition=Ready", "pod", "-l", f"job-name={o['id']}", f"--timeout={int(a.wait)}s"],
                             timeout=int(a.wait) + 30)
        B.say(f"verdict=box_gke_ready id={o['id']}" if rc == 0 else
              f"WARN verdict=box_gke_not_ready id={o['id']} after={int(a.wait)}s: {(out + err).strip()[-300:]} "
              f"(amux box verify {o['id']} says why)")
        return 0 if rc == 0 else 5
    return 0


def cmd_ls(a):
    cfg = load_config(a)
    context = pick(a, cfg, "context", "AMUX_BOX_GKE_CONTEXT")
    namespace = pick(a, cfg, "namespace", "AMUX_BOX_GKE_NAMESPACE")
    if not context or not namespace:
        stop("ls --provider gke needs --context and --namespace (or the config file)")
    k = Kube(context, namespace, cfg.get("kubectl") or "")
    jobs, err = k.json(["get", "jobs", "-l", BOX_LABEL])
    if jobs is None:
        stop(f"could not list Jobs in {namespace} of {context}: {err[-300:]}", 1)
    items = jobs.get("items") or []
    if not items:
        B.say(f"no boxes in {namespace} of {context}")
    for j in sorted(items, key=lambda x: x["metadata"].get("creationTimestamp", "")):
        lab = j["metadata"].get("labels") or {}
        da = lab.get(DELETE_AFTER_LABEL, "?")
        B.say(f"{j['metadata']['name']:<34} {job_phase(j):<18} owner={lab.get(OWNER_LABEL, '?')} delete_after={da}"
              f"{' (past)' if past_delete_after(da) else ''} created={j['metadata'].get('creationTimestamp', '?')}")
    return 0


def exec_argv(k: Kube, st: dict, rest: list, stdin: bool, tty: bool = False) -> list:
    flags = (["-i"] if stdin else []) + (["-t"] if tty else [])
    return k.argv(["exec"] + flags + [f"job/{st['job']}", "-c", CONTAINER, "--"] + rest)


def cmd_ssh(a):
    st = record(a.id)
    k = kube_of(st, load_config(a))
    if not a.rest:
        argv = exec_argv(k, st, ["sh"], stdin=True, tty=sys.stdin.isatty())
    else:
        # One argument is a shell command line, as with ssh; several are a program and its arguments.
        argv = exec_argv(k, st, ["sh", "-c", a.rest[0]] if len(a.rest) == 1 else a.rest, stdin=not sys.stdin.isatty())
    os.execvp(argv[0], argv)


def cmd_send(a):
    st = record(a.id)
    k = kube_of(st, load_config(a))
    if a.file or a.dir:
        if not a.to or not a.to.startswith("/"):
            stop("--file and --dir need --to with an absolute path on the box")
        if a.file:
            with open(Path(a.file).expanduser(), "rb") as f:
                r = subprocess.run(exec_argv(k, st, ["sh", "-c", 'cat > "$1"', "sh", a.to], stdin=True), stdin=f,
                                   capture_output=True)
        else:
            root = Path(a.dir).expanduser()
            if not root.is_dir():
                stop(f"--dir {a.dir} is not a folder")
            tar = subprocess.Popen(["tar", "-C", str(root), "-cf", "-", "."], stdout=subprocess.PIPE)
            r = subprocess.run(exec_argv(k, st, ["sh", "-c", 'mkdir -p "$1" && tar -xf - -C "$1"', "sh", a.to], stdin=True),
                               stdin=tar.stdout, capture_output=True)
            tar.stdout.close()
            if tar.wait() != 0:
                stop(f"tar of {root} failed", 1)
        ok = r.returncode == 0
        B.say((f"verdict=box_sent id={st['id']} to={a.to}" if ok else
               f"WARN verdict=box_send_failed id={st['id']} to={a.to}: {r.stderr.decode(errors='replace').strip()[-300:]}"))
        return 0 if ok else 1
    if not a.rest:
        stop("send needs a command after `--`, or --file/--dir with --to. A GKE box runs no amux worker to message; "
             "the command's input comes from your stdin with --stdin, never from the command line.")
    argv = exec_argv(k, st, ["sh", "-c", a.rest[0]] if len(a.rest) == 1 else a.rest, stdin=a.stdin)
    return subprocess.run(argv, stdin=None if a.stdin else subprocess.DEVNULL).returncode


def allowed(path: str, allow: list) -> bool:
    return any(path == p or path.startswith(p.rstrip("/") + "/") for p in allow)


def clean_abs(path: str, what: str) -> str:
    if not path.startswith("/") or ".." in path.split("/") or "\0" in path:
        stop(f"{what} {path!r} must be an absolute path with no '..'")
    return posixpath.normpath(path)


def cmd_pull(a):
    """Bring named paths back from the box. Every path, and every file inside the archive, must sit
    under an allowlisted prefix; links and devices are left on the box."""
    st = record(a.id)
    allow = [clean_abs(p, "--allow") for p in (a.allow or []) + (st.get("pull_allow") or [])]
    if not allow:
        stop("pull needs an allowlist: --allow /path (repeatable), or --pull-allow at `up`. Nothing was read.")
    if "/" in allow:
        stop("--allow / allows everything; name the folders you mean")
    paths = [clean_abs(p, "path") for p in a.path]
    for p in paths:
        if not allowed(p, allow):
            stop(f"{p} is outside the allowlist ({', '.join(allow)}). Nothing was read.", 3)
    dest = Path(a.dest or Path.cwd() / st["id"]).expanduser().resolve()
    if dest.exists() and any(dest.iterdir()) and not a.force:
        stop(f"{dest} exists and is not empty; pass --force to write into it, or pick another --dest")
    dest.mkdir(parents=True, exist_ok=True)
    k = kube_of(st, load_config(a))
    argv = exec_argv(k, st, ["tar", "-cf", "-", "-C", "/", "--"] + [p.lstrip("/") for p in paths], stdin=False)
    t0 = time.time()
    proc = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    files = size = skipped = 0
    try:
        with tarfile.open(fileobj=proc.stdout, mode="r|") as tf:
            for m in tf:
                name = posixpath.normpath("/" + m.name)
                if ".." in m.name.split("/") or not allowed(name, allow):
                    skipped += 1
                    continue
                target = dest / name.lstrip("/")
                if m.isdir():
                    target.mkdir(parents=True, exist_ok=True)
                elif m.isfile():
                    target.parent.mkdir(parents=True, exist_ok=True)
                    with tf.extractfile(m) as src, open(target, "wb") as out:
                        shutil.copyfileobj(src, out)
                    files += 1
                    size += m.size
                else:
                    skipped += 1
    except tarfile.TarError as e:
        proc.kill()
        err = proc.stderr.read().decode(errors="replace").strip()
        B.say(f"WARN verdict=box_pull_failed id={st['id']}: {err[-300:] or e}")
        return 1
    err = proc.stderr.read().decode(errors="replace").strip()
    if proc.wait() != 0:
        B.say(f"WARN verdict=box_pull_failed id={st['id']}: {err[-300:]}")
        return 1
    B.say(f"verdict=box_pulled id={st['id']} paths={','.join(paths)} to={dest} files={files} mb={size / 1e6:.1f} "
          f"skipped={skipped} secs={time.time() - t0:.0f}")
    return 0


def cmd_logs(a):
    st = record(a.id)
    k = kube_of(st, load_config(a))
    argv = k.argv(["logs", f"job/{st['job']}", "-c", CONTAINER] + ([f"--tail={int(a.tail)}"] if a.tail else []))
    os.execvp(argv[0], argv)


def cmd_down(a):
    st = record(a.id)
    cfg = load_config(a)
    k = kube_of(st, cfg)
    if st.get("state") == "deleted":
        B.say(f"verdict=box_already_gone id={st['id']}")
        return 0
    job, err = k.json(["get", "job", st["job"]])
    if job is None and not missing(err):
        stop(f"could not read Job {st['job']} in {k.namespace} of {k.context}: {err[-300:]}", 1)
    if job is None:
        write_receipt(st, a.why or ("ttl" if time.time() >= st["expires"] else "gone_from_cluster"), None, [])
        return 0
    if not a.dry_run:
        gate(cfg, k, f"amux box down {st['id']}", a.gate_ack, st)
    state, detail = delete_job(k, st["job"], a.dry_run)
    if state == "previewed":
        return 0
    if state == "failed":
        B.say(f"WARN verdict=box_down_failed id={st['id']}: {detail}")
        return 1
    write_receipt(st, a.why or "down", job if state == "deleted" else None, [])
    return 0


def cmd_reap(a):
    cfg = load_config(a)
    if a.id:
        st = record(a.id)
        if st.get("state") in ("deleted", "failed"):
            B.say(f"verdict=box_already_gone id={st['id']}")
            return 0
        k = kube_of(st, cfg)
        job, err = k.json(["get", "job", st["job"]])
        if job is None and not missing(err):
            stop(f"could not read Job {st['job']}: {err[-300:]}", 1)
        if job is None:
            write_receipt(st, "ttl" if time.time() >= st["expires"] else "gone_from_cluster", None, [])
            return 0
        if not past_delete_after(st.get("delete_after", "")):
            B.say(f"verdict=box_alive id={st['id']} status={job_phase(job)} delete_after={st.get('delete_after')}")
            return 0
        if not a.dry_run:
            gate(cfg, k, f"amux box reap {st['id']}", a.gate_ack, st)
        state, detail = delete_job(k, st["job"], a.dry_run)
        if state == "failed":
            B.say(f"WARN verdict=box_reap_failed id={st['id']}: {detail}")
            return 1
        if state != "previewed":
            write_receipt(st, "delete_after", job if state == "deleted" else None, [])
        return 0
    context = pick(a, cfg, "context", "AMUX_BOX_GKE_CONTEXT")
    namespace = pick(a, cfg, "namespace", "AMUX_BOX_GKE_NAMESPACE")
    if not context or not namespace:
        stop("reap needs a box id, or --provider gke with --context and --namespace")
    k = Kube(context, namespace, cfg.get("kubectl") or "")
    me = B.slug(B.env("AMUX_SESSION"), 50)
    jobs, err = k.json(["get", "jobs", "-l", BOX_LABEL])
    if jobs is None:
        stop(f"could not list Jobs in {namespace} of {context}: {err[-300:]}", 1)
    due, others = [], 0
    for j in jobs.get("items") or []:
        lab = j["metadata"].get("labels") or {}
        if not past_delete_after(lab.get(DELETE_AFTER_LABEL, "")):
            continue
        if lab.get(OWNER_LABEL) != me and not a.all_owners:
            others += 1
            continue
        due.append(j)
    if others:
        B.say(f"{others} box(es) past their delete-after belong to other workers; --all-owners includes them")
    if due and not a.dry_run:
        gate(cfg, k, f"amux box reap in {namespace}", a.gate_ack)
    failed = 0
    for j in due:
        name = j["metadata"]["name"]
        state, detail = delete_job(k, name, a.dry_run)
        if state == "failed":
            failed += 1
            B.say(f"WARN verdict=box_reap_failed id={name}: {detail}")
        elif state != "previewed":
            p = B.state_path(name)
            if p.exists() and json.loads(p.read_text()).get("provider") == "gke":
                write_receipt(json.loads(p.read_text()), "delete_after", j if state == "deleted" else None, [])
            else:
                B.say(f"verdict=box_deleted id={name} why=delete_after (no record on this machine, so no receipt)")
    B.say(f"verdict=box_reaped namespace={namespace} due={len(due)} failed={failed} dry_run={bool(a.dry_run)}")
    return 1 if failed else 0


def cmd_verify(a):
    st = record(a.id)
    k = kube_of(st, load_config(a))
    checks = []

    def check(name, ok, detail=""):
        checks.append({"name": name, "ok": bool(ok), "detail": str(detail)})

    job, err = k.json(["get", "job", st["job"]])
    check("the Job exists", job is not None, err[-200:] if job is None else f"{k.namespace}/{st['job']}")
    phase = "gone"
    if job is not None:
        spec, lab = job.get("spec") or {}, job["metadata"].get("labels") or {}
        pod = (spec.get("template") or {}).get("spec") or {}
        phase = job_phase(job)
        check("labels name the box, its owner and its delete-after",
              lab.get(BOX_LABEL) == st["id"] and lab.get(OWNER_LABEL) == st["owner"] and bool(lab.get(DELETE_AFTER_LABEL)),
              json.dumps({x: lab.get(x) for x in (BOX_LABEL, OWNER_LABEL, DELETE_AFTER_LABEL)}))
        check("the cluster ends it (activeDeadlineSeconds)", bool(spec.get("activeDeadlineSeconds")), spec.get("activeDeadlineSeconds"))
        check("the cluster removes it when finished (ttlSecondsAfterFinished)", spec.get("ttlSecondsAfterFinished") is not None,
              spec.get("ttlSecondsAfterFinished"))
        check("it is never retried (backoffLimit 0, restartPolicy Never)",
              spec.get("backoffLimit") == 0 and pod.get("restartPolicy") == "Never",
              f"backoffLimit={spec.get('backoffLimit')} restartPolicy={pod.get('restartPolicy')}")
        pods, perr = k.json(["get", "pods", "-l", f"job-name={st['job']}"])
        items = (pods or {}).get("items") or []
        if pods is None:
            check("the pod is running", False, perr[-200:])
        elif not items:
            check("the pod is running", False, f"no pod; the Job is {phase}")
        else:
            p = items[0]
            pphase = (p.get("status") or {}).get("phase")
            why = "; ".join(f"{c.get('reason')}: {c.get('message', '')[:200]}" for c in (p.get("status") or {}).get("conditions") or []
                            if c.get("status") == "False" and c.get("reason"))
            check("the pod is running", pphase == "Running",
                  f"{pphase} on {(p.get('spec') or {}).get('nodeName') or 'no node'}" + (f" ({why})" if why and pphase != "Running" else ""))
    ok = all(c["ok"] for c in checks)
    rep = {"id": st["id"], "ok": ok, "checks": checks, "provider": "gke", "status": phase, "host": False,
           "providers": {"measured": False, "why_unmeasured": "a GKE box is a Job, not an amux host"}, "at": int(time.time())}
    st["last_verify"] = rep
    B.save(st)
    if a.json:
        print(json.dumps(rep))
    else:
        for c in checks:
            B.say(f"{'PASS' if c['ok'] else 'FAIL'}  {c['name']}" + (f"  [{c['detail']}]" if c["detail"] else ""))
        B.say(f"verdict={'box_verified' if ok else 'box_verify_failed'} id={st['id']} provider=gke status={phase}")
    return 0 if ok else 1


def cmd_quote(a):
    cfg = load_config(a)
    cpu = quantity(pick(a, cfg, "cpu", default="2"), "--cpu")
    memory = quantity(pick(a, cfg, "memory", default="8Gi"), "--memory", "Gi")
    ttl = B.parse_ttl(a.ttl)
    q = estimate(cfg, cpu, memory, int(a.gpu or 0), a.gpu_type, a.machine)
    B.say(price_line(q, ttl))
    return 0 if q.get("measured") else 1


def cmd_unsupported(a):
    B.say(f"amux box {a.cmd}: not supported for gke. A GKE box is a Job in somebody's cluster, with no amux host to "
          "set up; `amux box verify` checks the Job.")
    return 2


def parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(prog="amux box", description="amux box on Kubernetes (--provider gke)")
    sub = p.add_subparsers(dest="cmd", required=True)

    def common(sp, target=True):
        sp.add_argument("--provider", default="gke", choices=["gke"])
        sp.add_argument("--config", default="", help="JSON config (default AMUX_BOX_GKE_CONFIG, then ~/.amux/boxes/gke.json)")
        if target:
            sp.add_argument("--context", default="", help="kubectl context of the cluster")
            sp.add_argument("--namespace", default="", help="an existing namespace")
        return sp

    up = common(sub.add_parser("up"))
    up.add_argument("name")
    up.add_argument("--image", default="")
    up.add_argument("--cpu", default="")
    up.add_argument("--memory", default="", help="like 16Gi (a bare number is GiB)")
    up.add_argument("--gpu", type=int, default=0)
    up.add_argument("--gpu-type", default="", help="names the gpu_hour price to use; changes nothing in the Job")
    up.add_argument("--machine", default="", help="names the machine_hour price to use; changes nothing in the Job")
    up.add_argument("--node-selector", action="append", default=[], metavar="k=v")
    up.add_argument("--toleration", action="append", default=[], metavar="key=value:Effect")
    up.add_argument("--service-account", default="", help="an existing Kubernetes service account")
    up.add_argument("--env-from-secret", action="append", default=[], metavar="NAME", help="an existing Secret, by name only")
    up.add_argument("--label", action="append", default=[], metavar="k=v")
    up.add_argument("--ttl", default="", help="how long it may run (default 4h, 10m to 7d)")
    up.add_argument("--keep-finished", default="", help="how long the finished Job stays (default 1h)")
    up.add_argument("--delete-after", default="", help="YYYY-MM-DD; `reap` deletes it after this day (default: the day its TTL ends)")
    up.add_argument("--scratch-size", default="", help="size limit of the scratch volume, like 100Gi")
    up.add_argument("--script", default="", help="a local script the box runs instead of sleeping")
    up.add_argument("--shell", default="/bin/sh")
    up.add_argument("--pull-allow", action="append", default=[], metavar="PATH", help="a path `pull` may read later")
    up.add_argument("--goal", default="", help="what it is for; kept in the local record only")
    up.add_argument("--owner", default="")
    up.add_argument("--allow-pending", action="store_true", help="make the Job even when no node fits now")
    up.add_argument("--wait", type=int, default=0, help="wait this many seconds for the pod to be ready")
    up.add_argument("--gate-ack", action="store_true", help="accepted and ignored: the gate is run by this command")
    up.add_argument("--dry-run", action="store_true", help="print the Job and create nothing")

    ls = common(sub.add_parser("ls"))
    ls.add_argument("--all", action="store_true")

    for name in ("ssh", "logs", "verify", "provision"):
        sp = common(sub.add_parser(name), target=False)
        sp.add_argument("id")
        if name == "logs":
            sp.add_argument("--tail", type=int, default=0)
        if name == "verify":
            sp.add_argument("--json", action="store_true")
            sp.add_argument("--no-ssh", action="store_true")
        if name == "provision":
            sp.add_argument("--only", default="")

    send = common(sub.add_parser("send"), target=False)
    send.add_argument("id")
    send.add_argument("--stdin", action="store_true", help="pass your stdin to the command")
    send.add_argument("--file", default="")
    send.add_argument("--dir", default="")
    send.add_argument("--to", default="")

    pull = common(sub.add_parser("pull"), target=False)
    pull.add_argument("id")
    pull.add_argument("path", nargs="+", help="absolute path(s) on the box")
    pull.add_argument("--allow", action="append", default=[], metavar="PREFIX", help="a path prefix this pull may read")
    pull.add_argument("--dest", default="")
    pull.add_argument("--force", action="store_true")

    down = common(sub.add_parser("down"), target=False)
    down.add_argument("id")
    down.add_argument("--why", default="")
    down.add_argument("--dry-run", action="store_true", help="the server's preview only")
    down.add_argument("--gate-ack", action="store_true")

    reap = common(sub.add_parser("reap"))
    reap.add_argument("id", nargs="?", default="")
    reap.add_argument("--all-owners", action="store_true")
    reap.add_argument("--dry-run", action="store_true")
    reap.add_argument("--gate-ack", action="store_true")

    quote = common(sub.add_parser("quote"), target=False)
    quote.add_argument("--cpu", default="")
    quote.add_argument("--memory", default="")
    quote.add_argument("--gpu", type=int, default=0)
    quote.add_argument("--gpu-type", default="")
    quote.add_argument("--machine", default="")
    quote.add_argument("--ttl", default="4h")

    common(sub.add_parser("receipts"), target=False)
    return p


def main(argv: list, box) -> int:
    global B
    B = box
    # Everything after `--` is the command for the box, kept out of our own flags.
    rest = []
    if "--" in argv:
        i = argv.index("--")
        argv, rest = argv[:i], argv[i + 1:]
    a = parser().parse_args(argv)
    a.rest = rest
    if a.cmd == "receipts":
        return B.cmd_receipts(a) or 0
    return {"up": cmd_up, "ls": cmd_ls, "ssh": cmd_ssh, "send": cmd_send, "pull": cmd_pull, "logs": cmd_logs,
            "down": cmd_down, "reap": cmd_reap, "verify": cmd_verify, "quote": cmd_quote,
            "provision": cmd_unsupported}[a.cmd](a) or 0
