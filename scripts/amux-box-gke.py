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
                [--command ARG ... --args ARG ...] [--env KEY=VALUE ...] [--working-dir DIR|image]
                [--host-alias IP=name[,name] ...] [--automount-token true|false] [--pod-label k=v ...]
                [--run-as-user UID] [--image-pull-policy P] [--shm-size 2Gi] [--scratch-size 10Gi]
                [--annotation k=v ...] [--pod-annotation k=v ...]
                [--cpu-limit N] [--memory-limit NGi] [--ephemeral-storage 5Gi] [--completions 1]
    amux box up NAME --provider gke --target T [any flag above]  (a named target from the config file)
    amux box up --provider gke --from-request DIR                (start exactly what a request folder holds)
    amux box targets [--json]                                    (the named targets in the config file)
    amux box request NAME --target T [up's flags] --out DIR [--input-list FILE] [--expect-output URI ...] [--check]
                                                                 (the Job and its start command, for the identity
                                                                  that may start it; creates nothing)
    amux box results NAME --from gs://bucket/prefix --dest DIR [--target T] [--list]
    amux box ls --provider gke --context CTX --namespace NS      (Jobs in the cluster, by label)
    amux box ssh ID [-- COMMAND]                                 (kubectl exec)
    amux box send ID [--stdin] -- COMMAND                        (kubectl exec, your stdin passed in)
    amux box send ID --file LOCAL --to /scratch/x | --dir LOCAL --to /scratch/d
    amux box pull ID PATH ... --allow PREFIX [--dest DIR] [--force]
    amux box logs ID [--tail N] [--follow] [--target T]
    amux box verify ID [--json] [--pool] [--target T]            (--pool: only whether the node pool is at zero)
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
{type: usd}, node_hour}, mutation_gate_cmd, mutation_gate_namespaces [globs], host_aliases {ip: [names]},
automount_token, pod_labels {k: v}, annotations {k: v}, pod_annotations {k: v}, ttl_annotation (an
annotation this provider fills with the box's end time, RFC 3339 UTC), max_ttl (like 168h),
required_labels [keys a Job must carry, from a flag or the target], run_as_user, image_pull_policy, command [argv], args [argv],
working_dir, env {KEY: value}, shm_size, cpu_limit, memory_limit, ephemeral_storage,
ephemeral_storage_limit, enable_service_links, grace_s, dns_options {name: value}, security_context
{container securityContext}, require_digest, result_allow [gs:// prefixes], impersonate (the Kubernetes
user to act as: kubectl --as), starters [amux workers that may act as it]. A flag wins over the file,
the file over AMUX_BOX_GKE_CONTEXT, _NAMESPACE, _IMAGE, _GATE_CMD and _GATE_NAMESPACES.

Named targets: the file's `targets` object maps a name to the same keys, laid over the file's top
level. `--target T` (or AMUX_BOX_GKE_TARGET) picks one, so nobody retypes a cluster's settings, and a
flag still wins. A box's record keeps the target's name and what its later verbs need.

Who may start it: when a target names `impersonate` and the calling worker is in `starters`, every
kubectl call carries `--as`. Any other caller acts as itself, and `up`, `down` and `reap` stop before
anything changes unless the cluster says the caller already is that user. This is a guard on this
machine against starting somebody else's work by accident; the boundary is the cluster's own
admission rule and its audit log.
"""

from __future__ import annotations

import argparse
import datetime as dt
import fnmatch
import hashlib
import ipaddress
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
ENV_NAME_OK = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
SECRET_NAME = re.compile(r"(TOKEN|SECRET|PASSWORD|PASSWD|CREDENTIAL|API_?KEY|PRIVATE_?KEY)", re.I)
PULL_POLICIES = ("Always", "IfNotPresent", "Never")
DIGEST = re.compile(r"@(sha256:[0-9a-f]{64})$")
SHA256 = re.compile(r"^[0-9a-f]{64}$")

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


def load_config(a, target: str | None = None, soft: bool = False) -> dict:
    """The config file with one named target laid over its top level. `target` overrides --target and
    AMUX_BOX_GKE_TARGET (a box's record names its own). With `soft`, a target that is no longer in the
    file is passed over: the record holds what a later verb needs."""
    p = config_path(a)
    name = target if target is not None else (getattr(a, "target", "") or B.env("AMUX_BOX_GKE_TARGET"))
    if p is None:
        if name and not soft:
            stop(f"--target {name}: no config file (--config, AMUX_BOX_GKE_CONFIG, or {B.box_dir() / 'gke.json'})")
        return {"_targets": {}}
    try:
        cfg = json.loads(p.read_text())
    except OSError as e:
        stop(f"config {p} cannot be read: {e}")
    except ValueError as e:
        stop(f"config {p} is not JSON: {e}")
    if not isinstance(cfg, dict):
        stop(f"config {p} must be a JSON object")
    targets = cfg.pop("targets", None) or {}
    if not isinstance(targets, dict) or not all(isinstance(t, dict) for t in targets.values()):
        stop(f"config {p}: `targets` must be an object of objects")
    if name:
        if name in targets:
            cfg = {**cfg, **targets[name], "_target": name}
        elif not soft:
            stop(f"no target {name} in {p} (targets: {', '.join(sorted(targets)) or 'none'})")
    cfg["_path"], cfg["_targets"] = str(p), targets
    return cfg


def public(cfg: dict) -> dict:
    """The config as a request folder or a record may carry it: no bookkeeping keys."""
    return {k: v for k, v in cfg.items() if not k.startswith("_")}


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


def parse_host_aliases(items, what: str) -> list:
    """IP=name[,name] strings, or {ip: [names]} from the config, as hostAliases entries."""
    pairs = []
    if isinstance(items, dict):
        pairs = [(ip, names if isinstance(names, list) else [names]) for ip, names in items.items()]
    else:
        for x in items or []:
            if isinstance(x, dict):
                pairs.append((x.get("ip", ""), list(x.get("hostnames") or [])))
                continue
            ip, sep, names = str(x).partition("=")
            if not sep:
                stop(f"{what} {x!r} is not IP=name[,name]")
            pairs.append((ip, [n for n in names.split(",") if n]))
    out = []
    for ip, names in pairs:
        try:
            ipaddress.ip_address(ip)
        except ValueError:
            stop(f"{what}: {ip!r} is not an IP address")
        if not names or not all(re.fullmatch(r"[A-Za-z0-9]([A-Za-z0-9.-]{0,251}[A-Za-z0-9])?", n) for n in names):
            stop(f"{what}: {ip} needs at least one host name")
        out.append({"ip": ip, "hostnames": names})
    return out


def parse_bool(v, what: str):
    if v in (None, ""):
        return None
    if isinstance(v, bool):
        return v
    if str(v).lower() in ("true", "false"):
        return str(v).lower() == "true"
    stop(f"{what} {v!r} must be true or false")


def argv_list(flag_items, cfg_value, what: str) -> list:
    """An explicit argv: each --flag occurrence is one argument, or one occurrence holds a JSON list."""
    items = list(flag_items or [])
    if len(items) == 1 and items[0].lstrip().startswith("["):
        try:
            items = json.loads(items[0])
        except ValueError as e:
            stop(f"{what} {items[0]!r} starts like a JSON list and is not one: {e}")
    if not items:
        items = cfg_value or []
    if not isinstance(items, list) or not all(isinstance(x, str) for x in items):
        stop(f"{what} must be a list of strings")
    return items


def plain_env(cfg_env, flag_items, fill: dict) -> list:
    """Non-secret environment values. They are written into the Job, the record and a request folder
    in the clear, so a name that reads like a credential is refused: that is --env-from-secret's job."""
    if cfg_env is not None and not isinstance(cfg_env, dict):
        stop("config `env` must be an object of KEY: value")
    merged = {**{k: str(v) for k, v in (cfg_env or {}).items()}, **kv_pairs(flag_items, "--env")}
    out = []
    for k, v in merged.items():
        if not ENV_NAME_OK.match(k):
            stop(f"--env {k!r} is not an environment variable name")
        if SECRET_NAME.search(k):
            stop(f"--env {k} reads like a credential. --env is for values anyone may read; name an existing "
                 "Secret with --env-from-secret.")
        for key, val in fill.items():
            v = v.replace(key, val)
        out.append({"name": k, "value": v})
    return out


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
    def __init__(self, context: str, namespace: str, binary: str = "", as_user: str = ""):
        self.context, self.namespace, self.as_user = context, namespace, as_user
        self.binary = binary or B.env("AMUX_BOX_KUBECTL") or "kubectl"

    def argv(self, args: list, ns: bool = True) -> list:
        return ([self.binary, "--context", self.context] + (["--as", self.as_user] if self.as_user else [])
                + (["-n", self.namespace] if ns else []) + list(args))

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


# ── who is acting ────────────────────────────────────────────────────────────

def acting(src: dict) -> str:
    """The Kubernetes user this caller acts as (kubectl --as) for a config or a record, or "" for its
    own identity. Only a worker the target lists under `starters` takes the name; no list means any
    caller does."""
    user = src.get("impersonate") or ""
    starters = src.get("starters") or []
    if not user or (starters and B.env("AMUX_SESSION") not in starters):
        return ""
    return user


def whoami(k: Kube) -> str:
    rc, out, _ = k.run(["auth", "whoami", "-o", "jsonpath={.status.userInfo.username}"], ns=False, timeout=30)
    return out.strip() if rc == 0 else ""


def identity_check(k: Kube, src: dict, verb: str = "create") -> dict:
    """Whether this caller may `verb` Jobs here, from reads alone: kubectl auth can-i, and for a
    target that names one identity, whether the caller is it. Returns the facts; decides nothing."""
    expect = src.get("impersonate") or ""
    rc, out, err = k.run(["auth", "can-i", verb, "jobs.batch"], timeout=30)
    answer = (out.strip() or err.strip()[-200:] or "no answer")
    # The caller's name is read only when it decides or explains something.
    me = k.as_user or (whoami(k) if expect or answer != "yes" else "")
    ok = answer == "yes" and (not expect or me == expect)
    return {"ok": ok, "can_i": answer, "verb": verb, "caller": me, "acting_as": k.as_user, "expects": expect,
            "worker": B.env("AMUX_SESSION"), "starters": list(src.get("starters") or []),
            "target": src.get("_target") or src.get("target") or ""}


def identity_text(k: Kube, c: dict, changed: str) -> str:
    lines = [f"this caller may not {c['verb']} Jobs in namespace {k.namespace} of {k.context}.",
             f"  you are:            {c['caller'] or 'unread (kubectl auth whoami gave no name)'}"
             + (f" (amux worker {c['worker']})" if c["worker"] else "")
             + (" through kubectl --as" if c["acting_as"] else ""),
             f"  the target expects: {c['expects'] or 'no one identity (it names no `impersonate`)'}"
             + (f" (target {c['target']})" if c["target"] else "")
             + (f"; workers that may act as it: {', '.join(c['starters'])}" if c["starters"] else ""),
             f"  kubectl auth can-i {c['verb']} jobs.batch: {c['can_i']}"]
    if c["expects"]:
        lines.append(f"The run must be started by {c['expects']}. {changed} Write it up for that identity with "
                     "`amux box request NAME --target T ...`: a folder holding the Job and its start command.")
    else:
        lines.append(f"{changed} amux box never makes a role binding: ask the cluster's owner.")
    return "\n".join(lines)


def must_be_starter(k: Kube, src: dict, verb: str, changed: str = "Nothing was created."):
    c = identity_check(k, src, verb)
    if not c["ok"]:
        B.say(f"WARN verdict=box_gke_identity_refused namespace={k.namespace} verb={verb} caller={c['caller'] or 'unread'} "
              f"expects={c['expects'] or '-'} can_i={c['can_i']!r}")
        stop(identity_text(k, c, changed), 3)
    return c


# ── the Job ──────────────────────────────────────────────────────────────────

def render(o: dict) -> dict:
    """The Job for one box. Everything in it comes from `o`; nothing here knows any cluster."""
    labels = {**o.get("labels", {}), BOX_LABEL: o["id"], OWNER_LABEL: o["owner"], DELETE_AFTER_LABEL: o["delete_after"]}
    res = {"cpu": o["cpu"], "memory": o["memory"]}
    limits = {"cpu": o.get("cpu_limit") or o["cpu"], "memory": o.get("memory_limit") or o["memory"]}
    if o.get("ephemeral_storage"):
        res["ephemeral-storage"] = o["ephemeral_storage"]
        limits["ephemeral-storage"] = o.get("ephemeral_storage_limit") or o["ephemeral_storage"]
    elif o.get("ephemeral_storage_limit"):
        limits["ephemeral-storage"] = o["ephemeral_storage_limit"]
    if o.get("gpu"):
        limits[o.get("gpu_resource") or "nvidia.com/gpu"] = str(int(o["gpu"]))
    scratch = o.get("scratch_path") or "/scratch"
    container = {"name": CONTAINER, "image": o["image"]}
    if o.get("image_pull_policy"):
        container["imagePullPolicy"] = o["image_pull_policy"]
    # What runs: --command and --args as given (args alone leaves the image's own entry point), else
    # the script through a shell, else a sleep the caller sends commands into.
    if o.get("command") or o.get("args"):
        if o.get("command"):
            container["command"] = list(o["command"])
        if o.get("args"):
            container["args"] = list(o["args"])
    else:
        container["command"] = [o.get("shell") or "/bin/sh", "-c", o["script"]] if o.get("script") else ["sleep", "infinity"]
    if o.get("working_dir") != "image":
        container["workingDir"] = o.get("working_dir") or scratch
    if o.get("env"):
        container["env"] = list(o["env"])
    if o.get("env_from_secret"):
        container["envFrom"] = [{"secretRef": {"name": n}} for n in o["env_from_secret"]]
    if o.get("security_context"):
        container["securityContext"] = o["security_context"]
    container["resources"] = {"requests": res, "limits": limits}
    container["volumeMounts"] = [{"name": "scratch", "mountPath": scratch}]
    volumes = [{"name": "scratch", "emptyDir": ({"sizeLimit": o["scratch_size"]} if o.get("scratch_size") else {})}]
    if o.get("shm_size"):
        # Memory-backed, so it counts against the container's memory limit.
        container["volumeMounts"].append({"name": "shm", "mountPath": "/dev/shm"})
        volumes.append({"name": "shm", "emptyDir": {"medium": "Memory", "sizeLimit": o["shm_size"]}})
    pod = {"restartPolicy": "Never"}
    if o.get("service_account"):
        pod["serviceAccountName"] = o["service_account"]
    if o.get("automount_token") is not None:
        pod["automountServiceAccountToken"] = bool(o["automount_token"])
    if o.get("enable_service_links") is not None:
        pod["enableServiceLinks"] = bool(o["enable_service_links"])
    if o.get("grace_s") is not None:
        pod["terminationGracePeriodSeconds"] = int(o["grace_s"])
    if o.get("run_as_user") is not None:
        pod["securityContext"] = {"runAsUser": int(o["run_as_user"]), "runAsNonRoot": int(o["run_as_user"]) != 0}
    if o.get("node_selector"):
        pod["nodeSelector"] = o["node_selector"]
    if o.get("tolerations"):
        pod["tolerations"] = o["tolerations"]
    if o.get("host_aliases"):
        pod["hostAliases"] = o["host_aliases"]
    if o.get("dns_options"):
        pod["dnsConfig"] = {"options": [{"name": k, "value": str(v)} for k, v in o["dns_options"].items()]}
    pod["containers"] = [container]
    pod["volumes"] = volumes
    return {
        "apiVersion": "batch/v1", "kind": "Job",
        "metadata": {"name": o["id"], "namespace": o["namespace"], "labels": labels,
                     **({"annotations": dict(o["annotations"])} if o.get("annotations") else {})},
        "spec": {
            "backoffLimit": 0,
            "completions": int(o.get("completions") or 1),
            "activeDeadlineSeconds": int(o["ttl_s"]),
            "ttlSecondsAfterFinished": int(o["keep_finished_s"]),
            "template": {"metadata": {"labels": {**labels, **(o.get("pod_labels") or {})},
                                      **({"annotations": {**(o.get("annotations") or {}), **(o.get("pod_annotations") or {})}}
                                         if o.get("annotations") or o.get("pod_annotations") else {})},
                         "spec": pod},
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


def preflight(k: Kube, o: dict, allow_pending: bool, cfg: dict):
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
    must_be_starter(k, cfg, "create")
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
    if prices.get("node_hour") is not None:
        # The pool gives this box a node of its own, so the whole node is its cost.
        return {"measured": True, "estimate": True, "usd_hour": round(float(prices["node_hour"]), 4), "source": src,
                "basis": "one whole node of the pool"}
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
            f"{ttl_s / 3600:.3g} h. This is an estimate ({q['basis']}; {q['source']}). The cluster's owner pays "
            "for the node, and a node shared with other pods costs them the same either way.")


# ── records ──────────────────────────────────────────────────────────────────

def record(a) -> dict:
    """The box's record on this machine. A box somebody else started has none here: with --target
    (or --context and --namespace) the verb works from the target alone, and saves nothing."""
    box_arg = a.id
    for cand in (box_arg, f"box-{box_arg}"):
        p = B.state_path(cand) if NAME_OK.match(cand) else None
        if p is not None and p.exists():
            st = json.loads(p.read_text())
            if st.get("provider") != "gke":
                stop(f"{cand} is not a gke box")
            return st
    cfg = load_config(a)
    context = pick(a, cfg, "context", "AMUX_BOX_GKE_CONTEXT")
    namespace = pick(a, cfg, "namespace", "AMUX_BOX_GKE_NAMESPACE")
    if not (getattr(a, "target", "") or B.env("AMUX_BOX_GKE_TARGET")) or not context or not namespace:
        stop(f"no box {box_arg} recorded here (amux box ls). For a box another identity started, name its "
             "target: --target T")
    bid = box_id(box_arg)
    now = int(time.time())
    gate_cmd, gate_ns = gate_settings(cfg)
    return {"id": bid, "job": bid, "provider": "gke", "context": context, "namespace": namespace, "owner": "",
            "kubectl": cfg.get("kubectl") or "", "created": now, "expires": now, "machine": "gke", "quote": {},
            "target": cfg.get("_target") or "", "impersonate": cfg.get("impersonate") or "",
            "starters": list(cfg.get("starters") or []), "node_selector": dict(cfg.get("node_selector") or {}),
            "pull_allow": list(cfg.get("pull_allow") or []), "result_allow": list(cfg.get("result_allow") or []),
            "mutation_gate_cmd": gate_cmd, "mutation_gate_namespaces": gate_ns, "unrecorded": True}


def cfg_of(a, st: dict) -> dict:
    return load_config(a, getattr(a, "target", "") or st.get("target") or "", soft=True)


def kube_of(st: dict, cfg: dict) -> Kube:
    return Kube(st["context"], st["namespace"], st.get("kubectl") or cfg.get("kubectl") or "", acting(st))


def save(st: dict):
    if not st.get("unrecorded"):
        B.save(st)


def ts(s: str | None) -> int | None:
    if not s:
        return None
    try:
        return int(dt.datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp())
    except ValueError:
        return None


def job_phase(job: dict) -> str:
    """Pending, Running, Succeeded or Failed (reason), from the Job alone. A Job's status counts its
    ready pods; a cluster too old to say so reads Active."""
    status = job.get("status") or {}
    for c in status.get("conditions") or []:
        if c.get("status") == "True" and c.get("type") == "Complete":
            return "Succeeded"
        if c.get("status") == "True" and c.get("type") == "Failed":
            return f"Failed ({c.get('reason') or '?'})"
    if not status.get("active"):
        return "Pending"
    if status.get("ready") is None:
        return "Active"
    return "Running" if status["ready"] else "Pending"


def finished(phase: str) -> bool:
    return phase.startswith(("Succeeded", "Failed"))


def age(seconds: float) -> str:
    s = max(0, int(seconds))
    if s < 3600:
        return f"{s // 60}m"
    if s < 86400:
        return f"{s // 3600}h{s % 3600 // 60:02d}m"
    return f"{s // 86400}d{s % 86400 // 3600}h"


def job_age(job: dict) -> str:
    t = ts((job.get("status") or {}).get("startTime")) or ts((job.get("metadata") or {}).get("creationTimestamp"))
    return age(time.time() - t) if t else "?"


def cluster_state_of(st: dict, box) -> tuple:
    global B
    B = box
    return cluster_state(st)


def cluster_state(st: dict) -> tuple:
    """(state, age) of a recorded box, read from the cluster for `amux box ls`. One short read."""
    k = Kube(st["context"], st["namespace"], st.get("kubectl") or "", acting(st))
    rc, out, err = k.run(["get", "job", st.get("job") or st["id"], "-o", "json", "--request-timeout=10s"], timeout=20)
    if rc != 0:
        return ("Gone" if missing(err) else "unread"), "?"
    try:
        job = json.loads(out)
    except ValueError:
        return "unread", "?"
    return job_phase(job), job_age(job)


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
    if st.get("unrecorded"):
        B.say(f"verdict=box_deleted id={st['id']} why={why} (no record on this machine, so no receipt)")
        return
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
    save(st)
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

def build(a, cfg: dict) -> dict:
    """Everything `up`, `up --dry-run` and `request` share: the options, the Job and the price, from
    the flags over the target over the file. Reads no cluster."""
    owner = B.slug(a.owner or B.env("AMUX_SESSION"), 50)
    if owner == "unknown":
        stop("no owner (run it from a worker, or pass --owner)")
    if not a.name:
        stop("a box needs a NAME")
    context = pick(a, cfg, "context", "AMUX_BOX_GKE_CONTEXT")
    namespace = pick(a, cfg, "namespace", "AMUX_BOX_GKE_NAMESPACE")
    image = pick(a, cfg, "image", "AMUX_BOX_GKE_IMAGE")
    for what, v in (("--context", context), ("--namespace", namespace), ("--image", image)):
        if not v:
            stop(f"{what} is required (a flag, a target, the config file, or AMUX_BOX_GKE_{what[2:].upper()})")
    if cfg.get("require_digest") and not DIGEST.search(image):
        stop(f"image {image} is named by tag; this target takes an image by digest (name@sha256:...)")
    ttl = B.parse_ttl(pick(a, cfg, "ttl", default="4h"))
    if cfg.get("max_ttl") and ttl > B.parse_ttl(cfg["max_ttl"]):
        stop(f"--ttl {pick(a, cfg, 'ttl', default='4h')} is over this target's longest run, {cfg['max_ttl']} (max_ttl). "
             "Nothing was created.")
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
    pod_labels = {**(cfg.get("pod_labels") or {}), **kv_pairs(a.pod_label, "--pod-label")}
    reserved = [x for x in list(labels) + list(pod_labels) if x.startswith("amux.io/")]
    if reserved:
        stop(f"--label {reserved[0]} is set by amux box itself")
    check_labels(labels, "--label")
    check_labels(pod_labels, "--pod-label")
    absent = [x for x in cfg.get("required_labels") or [] if not labels.get(x)]
    if absent:
        stop(f"this target needs label {', '.join(absent)} on every Job, and neither a --label nor the target sets it. "
             f"Pass --label {absent[0]}=<value>. Nothing was created.")
    annotations = {**(cfg.get("annotations") or {}), **kv_pairs(a.annotation, "--annotation")}
    pod_annotations = {**(cfg.get("pod_annotations") or {}), **kv_pairs(a.pod_annotation, "--pod-annotation")}
    for k in list(annotations) + list(pod_annotations):
        if not LABEL_KEY_OK.match(k):
            stop(f"--annotation {k!r} is not a valid Kubernetes annotation key")
    ttl_key = cfg.get("ttl_annotation") or ""
    if ttl_key:
        if ttl_key in annotations or ttl_key in pod_annotations:
            stop(f"annotation {ttl_key} is set by amux box from --ttl, so it cannot disagree with the Job's deadline; "
                 "change --ttl instead")
        # On the Job and its pod: the same end the Job's own deadline gives, counted from now. A request
        # is started later by somebody else, so it adds the time allowed for that (--start-within).
        wait = B.parse_ttl(a.start_within) if getattr(a, "start_within", "") else 0
        if cfg.get("max_ttl") and wait + ttl > B.parse_ttl(cfg["max_ttl"]):
            stop(f"--start-within {a.start_within} plus --ttl is over this target's longest run, {cfg['max_ttl']} (max_ttl)")
        annotations[ttl_key] = dt.datetime.fromtimestamp(now + wait + ttl, dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    selector = {**(cfg.get("node_selector") or {}), **kv_pairs(a.node_selector, "--node-selector")}
    check_labels(selector, "--node-selector")
    script = ""
    if a.script:
        data = Path(a.script).expanduser().read_bytes()
        if len(data) > SCRIPT_MAX:
            stop(f"--script {a.script} is {len(data)} bytes; the limit is {SCRIPT_MAX}. Send it with `amux box send --file`.")
        script = data.decode()
    command = argv_list(a.command, cfg.get("command"), "--command")
    args = argv_list(a.args, cfg.get("args"), "--args")
    if script and (command or args):
        stop("--script and --command/--args both say what runs; pass one")
    policy = pick(a, cfg, "image_pull_policy")
    if policy and policy not in PULL_POLICIES:
        stop(f"--image-pull-policy {policy!r} must be one of {', '.join(PULL_POLICIES)}")
    run_as = a.run_as_user if a.run_as_user is not None else cfg.get("run_as_user")
    if run_as is not None and (not str(run_as).isdigit()):
        stop(f"--run-as-user {run_as!r} must be a numeric user id")
    automount = parse_bool(a.automount_token if a.automount_token != "" else cfg.get("automount_token"), "--automount-token")
    completions = int(pick(a, cfg, "completions", default=1) or 1)
    if completions < 1:
        stop("--completions must be 1 or more")
    dns = cfg.get("dns_options") or {}
    sec = cfg.get("security_context") or {}
    if not isinstance(dns, dict) or not isinstance(sec, dict):
        stop("config `dns_options` and `security_context` must be objects")
    gpu = int(pick(a, cfg, "gpu", default=0) or 0)
    bid = box_id(a.name)

    def q(name, flag, unit=""):
        v = pick(a, cfg, name)
        return quantity(v, flag, unit) if v else ""

    o = {
        "id": bid, "owner": owner, "context": context, "namespace": namespace, "image": image,
        "cpu": quantity(pick(a, cfg, "cpu", default="2"), "--cpu"),
        "memory": quantity(pick(a, cfg, "memory", default="8Gi"), "--memory", "Gi"),
        "cpu_limit": q("cpu_limit", "--cpu-limit"), "memory_limit": q("memory_limit", "--memory-limit", "Gi"),
        "ephemeral_storage": q("ephemeral_storage", "--ephemeral-storage", "Gi"),
        "ephemeral_storage_limit": q("ephemeral_storage_limit", "--ephemeral-storage-limit", "Gi"),
        "gpu": gpu, "gpu_resource": cfg.get("gpu_resource") or "nvidia.com/gpu",
        "node_selector": selector,
        "tolerations": [t if isinstance(t, dict) else parse_toleration(t) for t in (a.toleration or cfg.get("tolerations") or [])],
        "service_account": pick(a, cfg, "service_account"),
        "automount_token": automount,
        "enable_service_links": parse_bool(cfg.get("enable_service_links"), "enable_service_links"),
        "grace_s": cfg.get("grace_s"),
        "run_as_user": int(run_as) if run_as is not None else None,
        "host_aliases": parse_host_aliases(a.host_alias or cfg.get("host_aliases"), "--host-alias"),
        "dns_options": dns, "security_context": sec,
        "image_pull_policy": policy, "command": command, "args": args,
        "working_dir": pick(a, cfg, "working_dir"),
        "env": plain_env(cfg.get("env"), a.env, {"{name}": a.name, "{id}": bid, "{image}": image, "{namespace}": namespace}),
        "env_from_secret": list(a.env_from_secret or cfg.get("env_from_secret") or []),
        "labels": labels, "pod_labels": pod_labels, "annotations": annotations, "pod_annotations": pod_annotations,
        "ttl_annotation": ttl_key, "delete_after": delete_after, "ttl_s": ttl, "keep_finished_s": keep,
        "scratch_path": cfg.get("scratch_path") or "/scratch", "scratch_size": q("scratch_size", "--scratch-size", "Gi"),
        "shm_size": q("shm_size", "--shm-size", "Gi"), "completions": completions,
        "script": script, "shell": a.shell,
    }
    if o["working_dir"] and o["working_dir"] != "image" and not o["working_dir"].startswith("/"):
        stop(f"--working-dir {o['working_dir']!r} must be an absolute path, or `image` for the image's own")
    for lim, req in (("cpu_limit", "cpu"), ("memory_limit", "memory")):
        if o[lim] and (cores if req == "cpu" else gib)(o[lim]) < (cores if req == "cpu" else gib)(o[req]):
            stop(f"--{lim.replace('_', '-')} {o[lim]} is below the request {o[req]}")
    return {"o": o, "manifest": render(o), "owner": owner, "context": context, "namespace": namespace, "image": image,
            "ttl": ttl, "keep": keep, "now": now, "delete_after": delete_after, "gpu": gpu,
            "quote": estimate(cfg, o["cpu"], o["memory"], gpu, a.gpu_type, a.machine)}


def manifest_bytes(manifest: dict) -> bytes:
    return (json.dumps(manifest, indent=2) + "\n").encode()


def load_request(folder: str) -> tuple:
    """A request folder back as (built, config, name): the exact Job it holds, refused when job.json is
    not the file the request was written with."""
    root = Path(folder).expanduser()
    try:
        req = json.loads((root / "request.json").read_text())
        raw = (root / "job.json").read_bytes()
        manifest = json.loads(raw)
    except (OSError, ValueError) as e:
        stop(f"--from-request {root}: {e}")
    if hashlib.sha256(raw).hexdigest() != req.get("manifest_sha256"):
        stop(f"--from-request {root}: job.json is not the file this request was written with "
             f"(sha256 {hashlib.sha256(raw).hexdigest()[:12]}, the request says {str(req.get('manifest_sha256'))[:12]}). "
             "Nothing was created.", 3)
    o = req["options"]
    cfg = {**(req.get("config") or {}), "_path": str(root / "request.json"), "_target": req.get("target") or "", "_targets": {}}
    built = {"o": o, "manifest": manifest, "owner": o["owner"], "context": o["context"], "namespace": o["namespace"],
             "image": o["image"], "ttl": o["ttl_s"], "keep": o["keep_finished_s"], "now": int(time.time()),
             "delete_after": o["delete_after"], "gpu": int(o.get("gpu") or 0), "quote": req.get("price") or {}}
    return built, cfg, req


def cmd_up(a):
    request = None
    if a.from_request:
        b, cfg, request = load_request(a.from_request)
    else:
        cfg = load_config(a)
        b = build(a, cfg)
    o, manifest, owner, context, namespace = b["o"], b["manifest"], b["owner"], b["context"], b["namespace"]
    ttl, keep, now, delete_after, gpu, q = b["ttl"], b["keep"], b["now"], b["delete_after"], b["gpu"], b["quote"]
    if request and o.get("ttl_annotation"):
        # A request written a while ago states an end that is now nearer than its deadline, or past.
        until = ts((manifest["metadata"].get("annotations") or {}).get(o["ttl_annotation"]))
        if until is not None and until <= now:
            stop(f"this request's {o['ttl_annotation']} ({manifest['metadata']['annotations'][o['ttl_annotation']]}) has "
                 "passed. Write the request again. Nothing was created.", 3)
        if until is not None and until - now < ttl:
            note(f"note: {o['ttl_annotation']} is {(until - now) / 60:.0f} minutes away and the Job's deadline is "
                 f"{ttl / 60:g} minutes; whichever comes first ends it")
    if a.dry_run:
        # The manifest alone on stdout, so it can be read or piped; no kubectl call is made.
        print(json.dumps(manifest, indent=2))
        note(f"dry-run: nothing was created. This Job would go to namespace {namespace} of context {context}.")
        return 0
    k = Kube(context, namespace, cfg.get("kubectl") or "", acting(cfg))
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
    preflight(k, o, a.allow_pending, cfg)
    gate(cfg, k, f"amux box up {o['id']}", a.gate_ack)
    gate_cmd, gate_ns = gate_settings(cfg)
    st = {"id": o["id"], "owner": owner, "goal": a.goal or (request or {}).get("goal") or "", "provider": "gke",
          "transport": "kubectl",
          "context": context, "namespace": namespace, "job": o["id"], "image": b["image"], "kubectl": cfg.get("kubectl") or "",
          "machine": f"gke {o['cpu']} CPU / {o['memory']}" + (f" / {gpu} GPU" if gpu else ""),
          "spot": False, "ttl_s": ttl, "created": now, "expires": now + ttl, "delete_after": delete_after,
          "labels": manifest["metadata"]["labels"], "grants": [], "quote": q, "state": "creating", "bare": True,
          "pull_allow": list(a.pull_allow or cfg.get("pull_allow") or []), "scratch_path": o["scratch_path"],
          "result_allow": list(cfg.get("result_allow") or []), "node_selector": o["node_selector"],
          "target": cfg.get("_target") or "", "impersonate": cfg.get("impersonate") or "",
          "starters": list(cfg.get("starters") or []), "acting_as": k.as_user,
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
          f"job={out.strip() or o['id']} ttl={ttl / 3600:g}h delete_after={delete_after}"
          + (f" target={st['target']}" if st["target"] else "") + (f" as={k.as_user}" if k.as_user else ""))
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


# ── a request: the Job written up for the identity that may start it ─────────

def read_inputs(path: str) -> list:
    """One input per line: a name (a gs:// object or a path) and, when known, its sha256, in either
    order. A local file that exists and has no hash on its line is hashed here."""
    out = []
    try:
        lines = Path(path).expanduser().read_text().splitlines()
    except OSError as e:
        stop(f"--input-list {path}: {e}")
    for n, line in enumerate(lines, 1):
        parts = line.split("#", 1)[0].split()
        if not parts:
            continue
        digest = next((x for x in parts if SHA256.match(x.lower())), "")
        names = [x for x in parts if x != digest]
        if len(names) != 1:
            stop(f"--input-list {path} line {n}: want one name and at most one sha256, got {line.strip()!r}")
        name, how = names[0], "given"
        local = Path(name).expanduser()
        if not digest and "://" not in name and local.is_file():
            h = hashlib.sha256()
            with open(local, "rb") as f:
                for chunk in iter(lambda: f.read(1 << 20), b""):
                    h.update(chunk)
            digest, how = h.hexdigest(), "hashed here"
        out.append({"name": name, "sha256": digest.lower(), "sha256_from": how if digest else "not given"})
    return out


def pool_of(src: dict) -> tuple:
    """(pool, project, location, cluster) for a record or options, with "" for what it does not name."""
    pool = (src.get("node_selector") or {}).get(POOL_LABEL) or ""
    m = GKE_CONTEXT.match(src.get("context") or "")
    return (pool, m[1], m[2], m[3]) if m else (pool, "", "", "")


def cmd_request(a):
    cfg = load_config(a)
    b = build(a, cfg)
    o, manifest = b["o"], b["manifest"]
    out = Path(a.out or Path.cwd() / f"{o['id']}-request").expanduser().resolve()
    ours = ("job.json", "request.json", "START.md")
    if out.exists() and any(x.name not in ours for x in out.iterdir()) and not a.force:
        stop(f"{out} holds other files; pass --force to write the request into it, or pick another --out")
    k = Kube(b["context"], b["namespace"], cfg.get("kubectl") or "", acting(cfg))
    expect = cfg.get("impersonate") or ""
    raw = manifest_bytes(manifest)
    digest = DIGEST.search(b["image"])
    inputs = read_inputs(a.input_list) if a.input_list else []
    pool, project, location, cluster = pool_of(o)
    kube = ["kubectl", "--context", b["context"]] + (["--as", expect] if expect else []) + ["-n", b["namespace"]]
    q = b["quote"]
    checks = None
    if a.check:
        # Reads only: does the namespace exist, and could this caller start it.
        rc, _, err = k.run(["get", "namespace", b["namespace"], "-o", "name"], ns=False, timeout=30)
        c = identity_check(k, cfg, "create")
        checks = {"namespace": "exists" if rc == 0 else ("missing" if missing(err) else "unread: " + err.strip()[-160:]),
                  "caller": c["caller"], "can_i_create_jobs": c["can_i"], "caller_may_start": c["ok"]}
    out.mkdir(parents=True, exist_ok=True)
    start = {
        "amux": ["amux", "box", "up", "--provider", "gke", "--from-request", str(out)],
        "kubectl_preview": kube + ["create", "--dry-run=server", "-f", str(out / "job.json")],
        "kubectl": kube + ["create", "-f", str(out / "job.json")],
    }
    after = {
        "logs": ["amux", "box", "logs", a.name] + (["--target", cfg["_target"]] if cfg.get("_target") else []),
        "verify": ["amux", "box", "verify", a.name, "--pool"] + (["--target", cfg["_target"]] if cfg.get("_target") else []),
        "nodes": ["kubectl", "--context", b["context"], "get", "nodes", "-l", f"{POOL_LABEL}={pool}"] if pool else [],
    }
    req = {
        "id": o["id"], "name": a.name, "goal": a.goal or "", "requested_by": B.env("AMUX_SESSION"), "at": b["now"],
        "target": cfg.get("_target") or "", "context": b["context"], "namespace": b["namespace"],
        "start_identity": expect, "starters": list(cfg.get("starters") or []),
        "image": b["image"], "image_digest": digest[1] if digest else "",
        "manifest": "job.json", "manifest_sha256": hashlib.sha256(raw).hexdigest(),
        "inputs": inputs, "expected_outputs": list(a.expect_output or []),
        "deadline_s": b["ttl"], "price": q, "start": start, "after": after,
        "node_pool": {"name": pool, "project": project, "location": location, "cluster": cluster},
        "checks": checks, "options": o, "config": public(cfg),
    }
    line = lambda argv: " ".join(shlex.quote(x) for x in argv)
    md = [f"# Run request: {o['id']}", "",
          f"Written by {B.env('AMUX_SESSION') or 'an amux worker'} on "
          f"{dt.datetime.fromtimestamp(b['now'], dt.timezone.utc).strftime('%Y-%m-%d %H:%M UTC')} with `amux box request`. "
          "Nothing was created.", ""]
    if a.goal:
        md += [f"What it is for: {a.goal}", ""]
    md += ["## What would run", "",
           f"- Job `{o['id']}` in namespace `{b['namespace']}` of `{b['context']}`" + (f" (target `{cfg['_target']}`)" if cfg.get("_target") else ""),
           f"- Manifest: `job.json`, sha256 `{req['manifest_sha256']}`",
           f"- Image: `{b['image']}`",
           f"- Image digest: `{req['image_digest']}`" if digest else "- Image digest: none, the image is named by tag",
           f"- Asks for {o['cpu']} CPU, {o['memory']} memory" + (f", {b['gpu']} GPU" if b["gpu"] else "")
           + (f", on node pool `{pool}`" if pool else ""),
           f"- The cluster stops it after {b['ttl'] / 60:g} minutes and removes the finished Job {b['keep'] / 60:g} minutes later",
           *([f"- Start it before `{o['annotations'][o['ttl_annotation']]}` less the run time: that is its "
              f"`{o['ttl_annotation']}`, and `up --from-request` refuses once it has passed"] if o.get("ttl_annotation") else []),
           "- " + price_line(q, b["ttl"]), ""]
    md += ["## Who starts it", "",
           (f"`{expect}`" + (f" (amux worker {', '.join(cfg['starters'])})" if cfg.get("starters") else "")
            + ". The cluster refuses a start from any other identity.") if expect
           else "Any identity that may create Jobs in the namespace.", ""]
    if checks:
        md += [f"Read at request time: namespace {checks['namespace']}; the requester is `{checks['caller'] or 'unread'}`, "
               f"`kubectl auth can-i create jobs.batch` answered `{checks['can_i_create_jobs']}`, so the requester "
               f"{'may' if checks['caller_may_start'] else 'may not'} start it.", ""]
    md += ["## Start it", "",
           "With amux box, which checks the caller, runs the namespace's gate, creates this exact Job and keeps a record:", "",
           "```bash", line(start["amux"]) + " --dry-run   # prints the Job, calls nothing", line(start["amux"]), "```", "",
           "Or with kubectl alone (the server's preview, then the create):", "",
           "```bash", line(start["kubectl_preview"]), line(start["kubectl"]), "```", ""]
    md += ["## Inputs staged before the run", ""]
    md += [f"- `{i['name']}`" + (f" sha256 `{i['sha256']}` ({i['sha256_from']})" if i["sha256"] else " (no sha256 given)")
           for i in inputs] or ["None listed."]
    md += ["", "## Expected outputs", ""]
    md += [f"- `{x}`" for x in req["expected_outputs"]] or ["None listed."]
    md += ["", "## After it ends", "", "```bash", line(after["logs"])]
    md += [f"amux box results {a.name} --from {x.rstrip('/')} --dest ./{a.name}-results"
           + (f" --target {cfg['_target']}" if cfg.get("_target") else "") for x in req["expected_outputs"] if x.startswith("gs://")]
    md += [line(after["verify"]) + "   # the node pool is back to zero nodes"]
    if pool:
        md += [line(after["nodes"]) + "   # the same from the cluster: no node listed"]
    if pool and project:
        md += [f"gcloud container node-pools describe {pool} --cluster={cluster} --location={location} --project={project} "
               "--format='value(instanceGroupUrls)'   # its instance groups; verify reads the size of each"]
    md += [f"amux box down {a.name}" + (f" --target {cfg['_target']}" if cfg.get("_target") else "")
           + "   # sooner than the cluster's own cleanup; the starting identity runs it", "```", ""]
    (out / "job.json").write_bytes(raw)
    (out / "request.json").write_text(json.dumps(req, indent=2) + "\n")
    (out / "START.md").write_text("\n".join(md))
    B.say(f"verdict=box_request_written id={o['id']} out={out} manifest_sha256={req['manifest_sha256'][:16]} "
          f"start_identity={expect or '-'} inputs={len(inputs)} outputs={len(req['expected_outputs'])} created=nothing")
    B.say(f"start: {line(start['amux'])}")
    return 0


def cmd_targets(a):
    cfg = load_config(a, "")
    targets = cfg.get("_targets") or {}
    if getattr(a, "json", False):
        print(json.dumps(targets, indent=2))
        return 0
    if not targets:
        B.say(f"no targets in {cfg.get('_path') or B.box_dir() / 'gke.json'} (a `targets` object of name: settings)")
        return 0
    base = public(cfg)
    for name in sorted(targets):
        t = {**base, **targets[name]}
        prices = t.get("prices") or {}
        B.say(f"{name:<20} namespace={t.get('namespace', '?')} context={t.get('context', '?')} "
              f"pool={(t.get('node_selector') or {}).get(POOL_LABEL, '-')} account={t.get('service_account', '-')} "
              f"starts_as={t.get('impersonate', '-')} gpu={t.get('gpu', 0)} "
              f"node_usd_hour={prices.get('node_hour', '-')} image={t.get('image', '-')}")
    return 0


def cmd_ls(a):
    cfg = load_config(a)
    if getattr(a, "targets", False):
        return cmd_targets(a)
    context = pick(a, cfg, "context", "AMUX_BOX_GKE_CONTEXT")
    namespace = pick(a, cfg, "namespace", "AMUX_BOX_GKE_NAMESPACE")
    if not context or not namespace:
        stop("ls --provider gke needs --target, or --context and --namespace (or the config file)")
    k = Kube(context, namespace, cfg.get("kubectl") or "", acting(cfg))
    jobs, err = k.json(["get", "jobs", "-l", BOX_LABEL])
    if jobs is None:
        stop(f"could not list Jobs in {namespace} of {context}: {err[-300:]}", 1)
    items = jobs.get("items") or []
    if not items:
        B.say(f"no boxes in {namespace} of {context}")
    for j in sorted(items, key=lambda x: x["metadata"].get("creationTimestamp", "")):
        lab = j["metadata"].get("labels") or {}
        da = lab.get(DELETE_AFTER_LABEL, "?")
        B.say(f"{j['metadata']['name']:<34} {job_phase(j):<18} age={job_age(j)} owner={lab.get(OWNER_LABEL, '?')} delete_after={da}"
              f"{' (past)' if past_delete_after(da) else ''} created={j['metadata'].get('creationTimestamp', '?')}")
    return 0


def exec_argv(k: Kube, st: dict, rest: list, stdin: bool, tty: bool = False) -> list:
    flags = (["-i"] if stdin else []) + (["-t"] if tty else [])
    return k.argv(["exec"] + flags + [f"job/{st['job']}", "-c", CONTAINER, "--"] + rest)


def cmd_ssh(a):
    st = record(a)
    k = kube_of(st, cfg_of(a, st))
    if not a.rest:
        argv = exec_argv(k, st, ["sh"], stdin=True, tty=sys.stdin.isatty())
    else:
        # One argument is a shell command line, as with ssh; several are a program and its arguments.
        argv = exec_argv(k, st, ["sh", "-c", a.rest[0]] if len(a.rest) == 1 else a.rest, stdin=not sys.stdin.isatty())
    os.execvp(argv[0], argv)


def cmd_send(a):
    st = record(a)
    k = kube_of(st, cfg_of(a, st))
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
    st = record(a)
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
    k = kube_of(st, cfg_of(a, st))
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
    st = record(a)
    k = kube_of(st, cfg_of(a, st))
    argv = k.argv(["logs", f"job/{st['job']}", "-c", CONTAINER] + ([f"--tail={int(a.tail)}"] if a.tail else [])
                  + (["--follow"] if a.follow else []))
    os.execvp(argv[0], argv)


# ── results a finished Job wrote to a bucket ─────────────────────────────────

def under(uri: str, prefixes: list) -> bool:
    return any(uri == p.rstrip("/") or uri.startswith(p.rstrip("/") + "/") for p in prefixes)


def cmd_results(a):
    """Bring back what the Job wrote under a bucket prefix. A finished pod takes no exec, so `pull`
    cannot reach it. Reads only, and only under a prefix the target allows (result_allow)."""
    st = record(a)
    cfg = cfg_of(a, st)
    allow = [p for p in (st.get("result_allow") or cfg.get("result_allow") or []) if p.startswith("gs://")]
    src = a.source.rstrip("/")
    if not re.fullmatch(r"gs://[a-z0-9][a-z0-9._-]{1,220}(/[^*?\[\]\s]+)*", src) or ".." in src.split("/"):
        stop(f"--from {a.source!r} must be gs://bucket/prefix with no wildcard and no '..'. Nothing was read.")
    if not allow:
        stop("results needs an allowlist: `result_allow` (gs:// prefixes) in the target or the config. Nothing was read.")
    if not under(src, allow):
        B.say(f"WARN verdict=box_results_refused id={st['id']} from={src}")
        stop(f"{src} is outside the allowed result prefixes ({', '.join(allow)}). Nothing was read.", 3)
    tool = shutil.which("gcloud") or shutil.which("gsutil")
    if not tool:
        stop("neither gcloud nor gsutil is on PATH, so nothing was read", 1)
    account = [f"--account={B.env('AMUX_BOX_ACCOUNT')}"] if B.env("AMUX_BOX_ACCOUNT") and tool.endswith("gcloud") else []
    if a.list:
        argv = ([tool, "storage", "ls", "--recursive"] + account if tool.endswith("gcloud") else [tool, "ls", "-r"]) + [src + "/"]
        return subprocess.run(argv, stdin=subprocess.DEVNULL).returncode
    dest = Path(a.dest or Path.cwd() / f"{st['id']}-results").expanduser().resolve()
    if dest.exists() and any(dest.iterdir()) and not a.force:
        stop(f"{dest} exists and is not empty; pass --force to write into it, or pick another --dest")
    dest.mkdir(parents=True, exist_ok=True)
    argv = ([tool, "storage", "cp", "--recursive"] + account if tool.endswith("gcloud") else [tool, "-m", "cp", "-r"]) + [src, str(dest)]
    t0 = time.time()
    r = subprocess.run(argv, stdin=subprocess.DEVNULL, capture_output=True, text=True)
    if r.returncode != 0:
        B.say(f"WARN verdict=box_results_failed id={st['id']} from={src}: {(r.stderr or r.stdout).strip()[-300:]}")
        return 1
    files = [f for f in dest.rglob("*") if f.is_file()]
    B.say(f"verdict=box_results id={st['id']} from={src} to={dest} files={len(files)} "
          f"mb={sum(f.stat().st_size for f in files) / 1e6:.1f} secs={time.time() - t0:.0f}")
    return 0


def cmd_down(a):
    st = record(a)
    cfg = cfg_of(a, st)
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
        must_be_starter(k, st, "delete", "Nothing was deleted.")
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
    if a.id:
        st = record(a)
        cfg = cfg_of(a, st)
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
            must_be_starter(k, st, "delete", "Nothing was deleted.")
            gate(cfg, k, f"amux box reap {st['id']}", a.gate_ack, st)
        state, detail = delete_job(k, st["job"], a.dry_run)
        if state == "failed":
            B.say(f"WARN verdict=box_reap_failed id={st['id']}: {detail}")
            return 1
        if state != "previewed":
            write_receipt(st, "delete_after", job if state == "deleted" else None, [])
        return 0
    cfg = load_config(a)
    context = pick(a, cfg, "context", "AMUX_BOX_GKE_CONTEXT")
    namespace = pick(a, cfg, "namespace", "AMUX_BOX_GKE_NAMESPACE")
    if not context or not namespace:
        stop("reap needs a box id, or --provider gke with --target, or --context and --namespace")
    k = Kube(context, namespace, cfg.get("kubectl") or "", acting(cfg))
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
        must_be_starter(k, cfg, "delete", "Nothing was deleted.")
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


def gcloud_json(args: list) -> tuple:
    argv = ["gcloud"] + args + ["--format=json"] + ([f"--account={B.env('AMUX_BOX_ACCOUNT')}"] if B.env("AMUX_BOX_ACCOUNT") else [])
    try:
        r = subprocess.run(argv, capture_output=True, text=True, timeout=90, stdin=subprocess.DEVNULL)
    except subprocess.TimeoutExpired:
        return None, "gcloud did not answer in 90 s"
    if r.returncode != 0:
        return None, r.stderr.strip()[-200:]
    try:
        return json.loads(r.stdout), ""
    except ValueError:
        return None, "gcloud answered something that is not JSON"


def pool_size(k: Kube, st: dict) -> dict:
    """How many nodes the box's pool holds now, from two reads that do not depend on each other: the
    cluster's node list, and the size Google's instance groups are set to. None means not read."""
    pool, project, location, cluster = pool_of(st)
    out = {"pool": pool, "nodes": None, "group_size": None, "notes": []}
    if not pool:
        out["notes"].append(f"the box selects no node pool by name ({POOL_LABEL}=<pool>), so there is no pool to read")
        return out
    nodes, err = k.json(["get", "nodes", "-l", f"{POOL_LABEL}={pool}"], ns=False)
    if nodes is None:
        out["notes"].append(f"the cluster's node list was not read ({err[-120:]})")
    else:
        out["nodes"] = len(nodes.get("items") or [])
    if not project:
        out["notes"].append(f"context {st['context']} is not a gke_<project>_<location>_<cluster> name, so gcloud was not asked")
    elif not shutil.which("gcloud"):
        out["notes"].append("gcloud is not on PATH, so the node pool's own size was not read")
    else:
        desc, err = gcloud_json(["container", "node-pools", "describe", pool, f"--cluster={cluster}", f"--location={location}",
                                 f"--project={project}"])
        if desc is None:
            out["notes"].append(f"gcloud could not read node pool {pool} ({err})")
        else:
            total = 0
            for url in desc.get("instanceGroupUrls") or []:
                m = re.search(r"/zones/([^/]+)/instanceGroupManagers/([^/]+)$", url)
                grp, err = gcloud_json(["compute", "instance-groups", "managed", "describe", m[2], f"--zone={m[1]}",
                                        f"--project={project}"]) if m else (None, "an instance group URL it could not parse")
                if grp is None:
                    out["notes"].append(f"gcloud could not read an instance group of {pool} ({err})")
                    total = None
                    break
                total += int(grp.get("targetSize") or 0)
            out["group_size"] = total
    return out


def cmd_verify(a):
    st = record(a)
    k = kube_of(st, cfg_of(a, st))
    checks = []

    def check(name, ok, detail="", skipped=False):
        checks.append({"name": name, "ok": bool(ok), "detail": str(detail), "skipped": skipped})

    job, err = (None, "") if a.pool else k.json(["get", "job", st["job"]])
    if not a.pool:
        check("the Job exists", job is not None, err[-200:] if job is None else f"{k.namespace}/{st['job']}")
    phase = "not read" if a.pool else "gone"
    if job is not None:
        spec, lab = job.get("spec") or {}, job["metadata"].get("labels") or {}
        pod = (spec.get("template") or {}).get("spec") or {}
        phase = job_phase(job)
        check("labels name the box, its owner and its delete-after",
              lab.get(BOX_LABEL) == st["id"] and bool(lab.get(DELETE_AFTER_LABEL))
              and (lab.get(OWNER_LABEL) == st["owner"] if st.get("owner") else bool(lab.get(OWNER_LABEL))),
              json.dumps({x: lab.get(x) for x in (BOX_LABEL, OWNER_LABEL, DELETE_AFTER_LABEL)}))
        check("the cluster ends it (activeDeadlineSeconds)", bool(spec.get("activeDeadlineSeconds")), spec.get("activeDeadlineSeconds"))
        check("the cluster removes it when finished (ttlSecondsAfterFinished)", spec.get("ttlSecondsAfterFinished") is not None,
              spec.get("ttlSecondsAfterFinished"))
        check("it is never retried (backoffLimit 0, restartPolicy Never)",
              spec.get("backoffLimit") == 0 and pod.get("restartPolicy") == "Never",
              f"backoffLimit={spec.get('backoffLimit')} restartPolicy={pod.get('restartPolicy')}")
        pods, perr = (None, "") if finished(phase) else k.json(["get", "pods", "-l", f"job-name={st['job']}"])
        items = (pods or {}).get("items") or []
        if finished(phase):
            check("the Job ended well", phase == "Succeeded", phase)
        elif pods is None:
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
    # Once the Job is over its node should go: a pool that scales to zero costs nothing at rest.
    if a.pool or finished(phase):
        size = pool_size(k, st)
        seen = {x: size[x] for x in ("nodes", "group_size") if size[x] is not None}
        detail = "; ".join([f"{'the cluster lists' if x == 'nodes' else 'its instance groups are set to'} {n} node(s)"
                            for x, n in seen.items()] + size["notes"])
        name = f"node pool {size['pool'] or '(none named)'} is back to zero nodes"
        if not seen:
            check(name, True, "not measured: " + detail, skipped=True)
        else:
            check(name, all(n == 0 for n in seen.values()),
                  detail + ("" if all(n == 0 for n in seen.values()) else
                            ". A pool takes some minutes to scale down after its last pod; read it again, and if it stays "
                            "up look for another pod on the node."))
    ok = all(c["ok"] for c in checks if not c["skipped"]) and any(not c["skipped"] for c in checks)
    rep = {"id": st["id"], "ok": ok, "checks": checks, "provider": "gke", "status": phase, "host": False,
           "providers": {"measured": False, "why_unmeasured": "a GKE box is a Job, not an amux host"}, "at": int(time.time())}
    st["last_verify"] = rep
    save(st)
    if a.json:
        print(json.dumps(rep))
    else:
        for c in checks:
            B.say(f"{'SKIP' if c['skipped'] else 'PASS' if c['ok'] else 'FAIL'}  {c['name']}" + (f"  [{c['detail']}]" if c["detail"] else ""))
        B.say(f"verdict={'box_verified' if ok else 'box_verify_failed'} id={st['id']} provider=gke status={phase}")
    return 0 if ok else 1


def cmd_quote(a):
    cfg = load_config(a)
    cpu = quantity(pick(a, cfg, "cpu", default="2"), "--cpu")
    memory = quantity(pick(a, cfg, "memory", default="8Gi"), "--memory", "Gi")
    ttl = B.parse_ttl(a.ttl)
    q = estimate(cfg, cpu, memory, int(pick(a, cfg, "gpu", default=0) or 0), a.gpu_type, a.machine)
    B.say(price_line(q, ttl))
    return 0 if q.get("measured") else 1


def cmd_unsupported(a):
    B.say(f"amux box {a.cmd}: not supported for gke. A GKE box is a Job in somebody's cluster, with no amux host to "
          "set up; `amux box verify` checks the Job.")
    return 2


def job_flags(up):
    """What says which Job to make: shared by `up` and `request`."""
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
    up.add_argument("--command", action="append", default=[], metavar="ARG",
                    help="the container's command, one argument per flag (or one JSON list)")
    up.add_argument("--args", "--arg", action="append", default=[], metavar="ARG",
                    help="its arguments, one per flag (or one JSON list); alone, the image's entry point runs them")
    up.add_argument("--env", action="append", default=[], metavar="KEY=VALUE", help="a value anyone may read; never a credential")
    up.add_argument("--working-dir", default="", help="absolute path, or `image` for the image's own (default: the scratch volume)")
    up.add_argument("--host-alias", action="append", default=[], metavar="IP=name[,name]", help="an /etc/hosts line in the pod")
    up.add_argument("--automount-token", default="", choices=["", "true", "false"], help="mount the service account's API token")
    up.add_argument("--pod-label", action="append", default=[], metavar="k=v", help="a label on the pod only")
    up.add_argument("--annotation", action="append", default=[], metavar="k=v", help="an annotation on the Job and its pod")
    up.add_argument("--pod-annotation", action="append", default=[], metavar="k=v", help="an annotation on the pod only")
    up.add_argument("--run-as-user", default=None, metavar="UID")
    up.add_argument("--image-pull-policy", default="", help="Always, IfNotPresent or Never")
    up.add_argument("--shm-size", default="", help="a memory-backed /dev/shm of this size, like 2Gi")
    up.add_argument("--cpu-limit", default="", help="default: the same as --cpu")
    up.add_argument("--memory-limit", default="", help="default: the same as --memory")
    up.add_argument("--ephemeral-storage", default="", help="local disk asked for, like 5Gi")
    up.add_argument("--ephemeral-storage-limit", default="")
    up.add_argument("--completions", type=int, default=0, help="how many times the command must finish (default 1)")


def parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(prog="amux box", description="amux box on Kubernetes (--provider gke)")
    sub = p.add_subparsers(dest="cmd", required=True)

    def common(sp, target=True):
        sp.add_argument("--provider", default="gke", choices=["gke"])
        sp.add_argument("--config", default="", help="JSON config (default AMUX_BOX_GKE_CONFIG, then ~/.amux/boxes/gke.json)")
        sp.add_argument("--target", default="", help="a named target from the config file's `targets`")
        if target:
            sp.add_argument("--context", default="", help="kubectl context of the cluster")
            sp.add_argument("--namespace", default="", help="an existing namespace")
        return sp

    up = common(sub.add_parser("up"))
    up.add_argument("name", nargs="?", default="")
    up.add_argument("--from-request", default="", metavar="DIR", help="start exactly the Job a request folder holds")
    job_flags(up)
    up.add_argument("--allow-pending", action="store_true", help="make the Job even when no node fits now")
    up.add_argument("--wait", type=int, default=0, help="wait this many seconds for the pod to be ready")
    up.add_argument("--gate-ack", action="store_true", help="accepted and ignored: the gate is run by this command")
    up.add_argument("--dry-run", action="store_true", help="print the Job and create nothing")

    rq = common(sub.add_parser("request"))
    rq.add_argument("name")
    job_flags(rq)
    rq.add_argument("--out", default="", metavar="DIR", help="the request folder (default ./<box id>-request)")
    rq.add_argument("--input-list", default="", metavar="FILE", help="staged inputs, one per line: a name and its sha256")
    rq.add_argument("--expect-output", action="append", default=[], metavar="URI", help="an output the run should leave")
    rq.add_argument("--check", action="store_true", help="also read the namespace and whether you could start it")
    rq.add_argument("--force", action="store_true")
    rq.add_argument("--start-within", default="24h", metavar="TIME",
                    help="how long the starter has; a target's end-time annotation is now plus this plus --ttl (default 24h)")

    tg = common(sub.add_parser("targets"), target=False)
    tg.add_argument("--json", action="store_true")

    rs = common(sub.add_parser("results"), target=False)
    rs.add_argument("id")
    rs.add_argument("--from", dest="source", required=True, metavar="gs://bucket/prefix")
    rs.add_argument("--dest", default="")
    rs.add_argument("--list", action="store_true", help="list what is there and copy nothing")
    rs.add_argument("--force", action="store_true")

    ls = common(sub.add_parser("ls"))
    ls.add_argument("--all", action="store_true")
    ls.add_argument("--targets", action="store_true", help="list the named targets")

    for name in ("ssh", "logs", "verify", "provision"):
        sp = common(sub.add_parser(name), target=False)
        sp.add_argument("id")
        if name == "logs":
            sp.add_argument("--tail", type=int, default=0)
            sp.add_argument("--follow", "-f", action="store_true")
        if name == "verify":
            sp.add_argument("--json", action="store_true")
            sp.add_argument("--no-ssh", action="store_true")
            sp.add_argument("--pool", action="store_true", help="only whether the node pool is back to zero nodes")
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
            "request": cmd_request, "targets": cmd_targets, "results": cmd_results,
            "provision": cmd_unsupported}[a.cmd](a) or 0
