#!/usr/bin/env python3
"""Run every example in boundaries.toml through the real boundary-guard.py.

- every deny rule's `block_examples` must be refused BY THAT BOUNDARY
- every `allow_examples` entry must pass the whole guard
- the resources boundary's `heavy_block_examples` must be refused when the
  host is critical and pass when it is ok; `heavy_allow_examples` must pass
  when critical; an acknowledged heavy command passes and is logged
- non-amux sessions are never refused; isolated workers (as launched:
  AMUX_ISOLATED_WORKER set, AMUX_SESSION unset) are refused unless the
  registry sets apply_to_isolated = false
- the subagents boundary refuses a new Agent/Task call at the running cap or
  under the usage headroom floor, and allows an unmeasured count
- an owner override in ~/.amux/boundaries.toml can disable a boundary
- delete-gate refuses a kubectl, gcloud or gsutil delete with no unused
  preview of the same target from this worker in the TTL, and records the
  preview when it runs
- push-gates refuses a git push to main or master that skips the hooks or
  runs in a temp repo that ships a pre-push hook it has not installed, and a
  direct push to main in a repo that lands through `amux land` (mixpeek)

Example strings: a Bash command as-is, or "<Tool> <path>" for a file tool,
optionally followed by " :: <content written>".

Prints one line per case and a computed summary; exits 1 on any failure.
"""
from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
GUARD = os.path.join(HERE, "boundary-guard.py")
REGISTRY = os.environ.get("AMUX_BOUNDARIES_FILE") or os.path.join(REPO, "boundaries.toml")
FILE_TOOLS = ("Read", "Edit", "Write", "MultiEdit", "NotebookEdit", "Grep", "Glob")
CRITICAL = json.dumps({"load5": 100.0, "ncpu": 4})
OK = json.dumps({"load5": 1.0, "ncpu": 4, "mem_level": 1})

failures: list[str] = []
cases = 0


def payload(example: str) -> dict:
    head, _, content = example.partition(" :: ")
    tool, _, rest = head.partition(" ")
    if tool == "Grep" and rest.startswith("/"):
        return {"tool_name": "Grep", "tool_input": {"pattern": "x", "path": rest}}
    if tool == "Glob" and rest.startswith("/"):
        return {"tool_name": "Glob", "tool_input": {"pattern": rest}}
    if tool in FILE_TOOLS and rest.startswith("/"):
        ti = {"file_path": rest}
        if content:
            ti["content" if tool == "Write" else "new_string"] = content
        return {"tool_name": tool, "tool_input": ti}
    return {"tool_name": "Bash", "tool_input": {"command": example}}


USAGE_OK = json.dumps({"measured": True, "available": True, "limits": [
    {"kind": "session", "percent": 40, "resets_at": "2026-10-19T01:40:00+00:00", "scope": None},
    {"kind": "weekly_all", "percent": 60, "resets_at": "2026-10-25T01:00:00+00:00", "scope": None}]})
last_stderr = ""
last_stdout = ""


def run_payload(pl: dict, home: str, env_extra: dict | None = None, registry: str = REGISTRY) -> tuple[int, list[dict]]:
    """env_extra values of None remove that variable."""
    global last_stderr, last_stdout
    env = {k: v for k, v in os.environ.items() if not k.startswith("AMUX_")}
    env.update({"AMUX_HOME": home, "AMUX_SESSION": "boundary-test", "AMUX_BOUNDARIES_FILE": registry,
                "AMUX_BOUNDARIES_HOST_SAMPLE": OK, "AMUX_USAGE_SAMPLE": USAGE_OK})
    env.update(env_extra or {})
    env = {k: v for k, v in env.items() if v is not None}
    log = os.path.join(home, "logs", "boundaries.jsonl")
    if os.path.exists(log):
        os.remove(log)
    p = subprocess.run([sys.executable, GUARD], input=json.dumps(pl), text=True,
                       capture_output=True, env=env, timeout=20)
    last_stderr, last_stdout = p.stderr, p.stdout
    events = [json.loads(l) for l in open(log)] if os.path.exists(log) else []
    return p.returncode, events


def run(example: str, home: str, env_extra: dict | None = None, registry: str = REGISTRY) -> tuple[int, list[dict]]:
    return run_payload(payload(example), home, env_extra, registry)


def slow_lane_cases(b: dict, home: str) -> None:
    """The owner's "slower not refused" (2026-12-25): the shipped rewrite, run."""
    low = {"AMUX_BOUNDARIES_HOST_SAMPLE": CRITICAL}
    ask = {"tool_name": "Bash", "permission_mode": "bypassPermissions", "tool_input": {"command": "true cargo build; echo ran $((40+2)); ps -o pri= -p $$", "description": "d", "timeout": 5000}}

    def hook(pl: dict, extra: dict) -> tuple[int, dict, list[dict]]:
        code, ev = run_payload(pl, home, extra)
        return code, (json.loads(last_stdout).get("hookSpecificOutput") or {} if last_stdout.strip() else {}), ev

    code, out, ev = hook(ask, low)
    new = out.get("updatedInput") or {}
    expect("critical load rewrites, not refuses", code == 0 and out.get("permissionDecision") == "allow" and any(e.get("verdict") == "resources_slow_lane" for e in ev), f"exit {code} {out}")
    expect("the command itself is kept, with time to finish", new.get("command", "").endswith("\n" + ask["tool_input"]["command"]) and new.get("timeout") == 600000 and new.get("description") == "d", str(new))
    code, out, _ = hook({**ask, "tool_input": {**ask["tool_input"], "run_in_background": True}}, low)
    expect("a background command keeps its own timeout", (out.get("updatedInput") or {}).get("timeout") == 5000, str(out))
    code, out, _ = hook({**ask, "permission_mode": "default"}, low)
    expect("where Claude asks first, nothing is approved for the user", code == 2 and not out, f"exit {code} {out}")
    code, out, _ = hook(ask, {})
    expect("an ok machine changes nothing", code == 0 and not out, f"exit {code} {out}")
    deny = next(ex for x in tomllib.load(open(REGISTRY, "rb"))["boundary"] for r in x.get("deny") or [] if not r.get("requires_receipt") for ex in r.get("block_examples") or [] if not ex.startswith(("read:", "write:", "{")))
    code, out, _ = hook({**ask, "tool_input": {"command": "cargo build; " + deny}}, low)
    expect("a command another boundary refuses is still refused", code == 2 and not out, f"exit {code} {deny}")

    env = {k: v for k, v in os.environ.items() if not k.startswith("AMUX_")}
    env.update({"AMUX_HOME": home, "AMUX_SESSION": "boundary-test", "AMUX_BOUNDARIES_FILE": REGISTRY, **low})
    for shell in ("bash", "zsh"):
        if not shutil.which(shell):
            continue
        p = subprocess.run([shell, "-c", new["command"]], capture_output=True, text=True, env=env, timeout=30)
        pri = p.stdout.split()[-1] if p.stdout.split() else ""
        expect(f"{shell}: it runs, on the slow cores", p.returncode == 0 and "ran 42" in p.stdout and (sys.platform != "darwin" or pri == "4") and "overloaded" in p.stderr, f"{p.returncode} {p.stdout!r} {p.stderr!r}")

    os.makedirs(os.path.join(home, "bin"), exist_ok=True)
    reader = os.path.join(home, "bin", "worker_priority.py")
    with open(reader, "w") as fh:
        fh.write("def priority(w, home):\n    return 'high'\n")
    p = subprocess.run(["bash", "-c", new["command"]], capture_output=True, text=True, env=env, timeout=30)
    os.unlink(reader)
    expect("a starred worker's runs on the fast cores", "ran 42" in p.stdout and p.stdout.split()[-1] != "4" and "starred" in p.stderr, f"{p.stdout!r} {p.stderr!r}")

    import importlib.util
    spec = importlib.util.spec_from_file_location("bg", GUARD)
    bg = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(bg)
    old = dict(os.environ)
    os.environ.update({"AMUX_HOME": home, "AMUX_BOUNDARIES_FILE": REGISTRY})
    try:
        t = [0.0]
        def tick(s):
            t[0] += s
        me = subprocess.Popen(["sleep", "60"])
        other = subprocess.Popen(["sleep", "60"])
        slot = os.path.join(home, "locks", "slow-lane", "others")
        with open(slot, "w") as fh:
            fh.write(str(other.pid))
        os.environ["AMUX_BOUNDARIES_HOST_SAMPLE"] = CRITICAL
        code = bg.slow_lane(me.pid, "w", tick, lambda: t[0])
        expect("a taken turn delays a command and never stops it", code == 0 and bg.SLOW_WAIT_S <= t[0] <= bg.SLOW_WAIT_S + 4, f"{code} after {t[0]}")
        other.kill(); other.wait()
        t[0] = 0.0
        expect("a finished holder's turn is free at once", bg.slow_lane(me.pid, "w", tick, lambda: t[0]) == 0 and t[0] == 0, f"after {t[0]}")
        t[0] = 0.0
        os.environ["AMUX_BOUNDARIES_HOST_SAMPLE"] = json.dumps({"ncpu": 10, "load5": 1, "mem_level": 4})
        expect("memory running out waits, then does not run", bg.slow_lane(me.pid, "w", tick, lambda: t[0]) == 75 and t[0] >= bg.MEMORY_WAIT_S, f"after {t[0]}")
        t[0] = 0.0
        def recover(s):
            tick(s)
            if t[0] >= 100:
                os.environ["AMUX_BOUNDARIES_HOST_SAMPLE"] = CRITICAL
        expect("and runs once memory recovers", bg.slow_lane(me.pid, "w", recover, lambda: t[0]) == 0 and t[0] < 110, f"after {t[0]}")
        me.kill(); me.wait()
    finally:
        os.environ.clear()
        os.environ.update(old)


def conversation(home: str, name: str, running: int, finished: int = 0, stale: int = 0, no_meta_cold: int = 0,
                 stopped: int = 0, resumed: int = 0) -> str:
    """A Claude Code conversation laid out as on disk, with subagent
    transcripts and meta files. Returns the transcript_path a hook gets."""
    root = os.path.join(home, "projects", name)
    subs = os.path.join(root, "conv", "subagents")
    os.makedirs(subs, exist_ok=True)
    tp = os.path.join(root, "conv.jsonl")
    with open(tp, "w") as fh:
        fh.write("{}\n")
    old = time.time() - 7200

    def agent(i: int, kind: str, meta: dict | None) -> str:
        stem = os.path.join(subs, f"agent-{kind}{i}")
        with open(stem + ".jsonl", "w") as fh:
            fh.write("{}\n")
        if meta is not None:
            with open(stem + ".meta.json", "w") as fh:
                json.dump(meta, fh)
        return stem

    for i in range(running):
        agent(i, "run", {"requestShape": "background"})
    for i in range(finished):
        agent(i, "done", {"requestShape": "background", "finished": True})
    for i in range(stale):
        os.utime(agent(i, "stale", {"requestShape": "background"}) + ".jsonl", (old, old))
    interrupt = json.dumps({"type": "user", "message": {"role": "user", "content": [
        {"type": "text", "text": "[Request interrupted by user]"}]}})
    for i in range(stopped):  # TaskStop: the interrupt is the last entry and "finished" is never set
        with open(agent(i, "stopped", {"requestShape": "background"}) + ".jsonl", "a") as fh:
            fh.write(interrupt + "\n")
    for i in range(resumed):  # stopped, then resumed: work appended after the interrupt
        with open(agent(i, "resumed", {"requestShape": "background"}) + ".jsonl", "a") as fh:
            fh.write(interrupt + "\n" + json.dumps({"type": "assistant", "message": {"role": "assistant"}}) + "\n")
    for i in range(no_meta_cold):
        os.utime(agent(i, "cold", None) + ".jsonl", (old, old))
    return tp


def agent_call(tp: str | None) -> dict:
    pl = {"tool_name": "Agent", "tool_input": {"description": "x", "prompt": "y", "subagent_type": "general-purpose"}}
    if tp is not None:
        pl["transcript_path"] = tp
    return pl


def expect(label: str, ok: bool, detail: str = "") -> None:
    global cases
    cases += 1
    print(("PASS " if ok else "FAIL ") + label + (f"  [{detail}]" if detail and not ok else ""))
    if not ok:
        failures.append(label)


GATE = os.path.join(REPO, "scripts", "tenant-gate.sh")
INCIDENT_NS = "ephemeral-rxxxxxxxx"  # a placeholder: the real namespace is not recorded in this public repo
FAKE_KUBECTL = r"""#!/usr/bin/env bash
# A kubectl that answers `get` from fixture files and records its argv.
echo "$*" >> "$FAKE_KUBE_DIR/argv.log"
case " $* " in *" get "*) ;; *) echo "fake kubectl: refusing non-get: $*" >&2; exit 9 ;; esac
[[ -n "${FAKE_KUBE_FAIL:-}" ]] && { echo "The connection to the server was refused" >&2; exit 1; }
if [[ " $* " == *" get namespace "* ]]; then
  case "${FAKE_KUBE_NS:-exists}" in
    missing) echo 'Error from server (NotFound): namespaces "x" not found' >&2; exit 1 ;;
    forbidden) echo 'Error from server (Forbidden): namespaces "x" is forbidden' >&2; exit 1 ;;
    *) echo "namespace/x"; exit 0 ;;
  esac
elif [[ "$*" == *scaledobjects.keda.sh* ]]; then
  [[ -n "${FAKE_KUBE_NO_KEDA:-}" ]] && { echo 'error: the server doesn'"'"'t have a resource type "scaledobjects"' >&2; exit 1; }
  cat "$FAKE_KUBE_DIR/${FAKE_KUBE_SET:-incident}.so.json"
else
  cat "$FAKE_KUBE_DIR/${FAKE_KUBE_SET:-incident}.rest.json"
fi
"""


def incident_fixture() -> tuple[dict, dict]:
    """The incident namespace as it stood on 2026-10-27: deploy/api, the
    mvs-primary shard, api's own ScaledObject (paused), and the second
    ScaledObject that scales mvs-primary to zero when no app=api pods exist."""
    def workload(kind, name, labels, replicas):
        return {"kind": kind, "metadata": {"name": name}, "spec": {"replicas": replicas, "template": {"metadata": {"labels": labels}}},
                "status": {"readyReplicas": replicas}}
    so = {"items": [
        {"kind": "ScaledObject", "metadata": {"name": "api", "annotations": {"autoscaling.keda.sh/paused": "true"}},
         "spec": {"scaleTargetRef": {"name": "api"}, "minReplicaCount": 0, "maxReplicaCount": 4,
                  "triggers": [{"type": "prometheus", "metadata": {"query": "sum(rate(http_requests_total[1m]))", "threshold": "5"}}]}},
        {"kind": "ScaledObject", "metadata": {"name": "mvs-primary-scale-to-zero"},
         "spec": {"scaleTargetRef": {"kind": "StatefulSet", "name": "mvs-primary"}, "minReplicaCount": 0, "maxReplicaCount": 1,
                  "triggers": [{"type": "kubernetes-workload", "metadata": {"podSelector": "app=api", "value": "1"}}]}}]}
    rest = {"items": [
        workload("Deployment", "api", {"app": "api"}, 1),
        workload("StatefulSet", "mvs-primary", {"app": "mvs-primary"}, 1),
        {"kind": "PodDisruptionBudget", "metadata": {"name": "mvs-primary"},
         "spec": {"minAvailable": 1, "selector": {"matchLabels": {"app": "mvs-primary"}}}}]}
    return so, rest


def tenant_gate_cases(home: str, boundaries: list[dict]) -> None:
    """tenant-workload-gate (2026-10-27): the four incidents refused without a
    receipt and allowed with one from the REAL scripts/tenant-gate.sh, and the
    negatives (expired, other namespace, other session, other context, read-only,
    non-tenant, all namespaces, an innocent first segment)."""
    b = next((x for x in boundaries if x.get("id") == "tenant-workload-gate"), None)
    expect("the registry carries the tenant-workload-gate boundary", b is not None)
    if b is None:
        return
    rr = next(r["requires_receipt"] for r in b["deny"] if r.get("requires_receipt"))
    refused_v, allowed_v = rr["verdict_refused"], rr["verdict_allowed"]
    kdir = os.path.join(home, "fake-kube")
    os.makedirs(kdir, exist_ok=True)
    kubectl = os.path.join(kdir, "kubectl")
    with open(kubectl, "w") as fh:
        fh.write(FAKE_KUBECTL)
    os.chmod(kubectl, 0o755)
    so, rest = incident_fixture()
    for name, body in (("incident.so", so), ("incident.rest", rest), ("empty.so", {"items": []}), ("empty.rest", {"items": []})):
        with open(os.path.join(kdir, name + ".json"), "w") as fh:
            json.dump(body, fh)
    gates = os.path.join(home, "tenant-gates")
    receipt = os.path.join(gates, "boundary-test", f"default__{INCIDENT_NS}.json")

    def gate(ctx: str, ns: str, extra: dict | None = None, reason: str = "incident replay test") -> subprocess.CompletedProcess:
        env = {k: v for k, v in os.environ.items() if not k.startswith("AMUX_")}
        env.update({"AMUX_HOME": home, "AMUX_SESSION": "boundary-test", "KUBECTL": kubectl, "FAKE_KUBE_DIR": kdir})
        for k, v in (extra or {}).items():
            if v is None:
                env.pop(k, None)
            else:
                env[k] = v
        return subprocess.run(["bash", GATE, ctx, ns, reason], text=True, capture_output=True, env=env, timeout=30)

    def verdicts(ev: list[dict]) -> list[dict]:
        return [e for e in ev if e.get("boundary") == "tenant-workload-gate"]

    incidents = [
        ("1 scale api to zero", f"kubectl -n {INCIDENT_NS} scale deploy/api --replicas=0"),
        ("1 pause its ScaledObject", f"kubectl -n {INCIDENT_NS} annotate scaledobject api autoscaling.keda.sh/paused=true --overwrite"),
        ("2 teardown deletes a booting pod", f"kubectl delete pod mvs-primary-0 -n {INCIDENT_NS} --grace-period=0"),
        ("3 mass rollout restart", f"for d in api worker mvs-primary; do kubectl -n {INCIDENT_NS} rollout restart deploy/$d; done"),
        ("4 replay burst at the shard", f"hey -z 60s -c 200 -m POST http://api.{INCIDENT_NS}.svc/v1/retrievers/r/execute"),
    ]
    for label, cmd in incidents:
        code, ev = run(cmd, home)
        v = verdicts(ev)
        expect(f"tenant gate: incident {label} is refused without a receipt",
               code == 2 and [e.get("verdict") for e in v] == [refused_v] and v[0]["targets"][0]["cause"] == "no_receipt"
               and v[0]["targets"][0]["namespace"] == INCIDENT_NS, f"exit {code} {ev}")
        expect(f"tenant gate: refusal for incident {label} names the gate command with context and namespace",
               f"tenant-gate.sh default {INCIDENT_NS} " in last_stderr, last_stderr[:400])

    # The gate itself, against the incident namespace.
    p = gate("default", INCIDENT_NS)
    rec = json.load(open(receipt)) if os.path.exists(receipt) else {}
    expect("tenant gate script: reads the incident namespace and writes a receipt", p.returncode == 0 and rec.get("session") == "boundary-test"
           and rec.get("namespace") == INCIDENT_NS and rec.get("context") == "default" and len(rec.get("sha256", "")) == 64
           and rec.get("reason") == "incident replay test", f"exit {p.returncode} {p.stderr} {rec}")
    expect("tenant gate script: names the ScaledObject that watches app=api pods and what it scales",
           "mvs-primary-scale-to-zero scales StatefulSet/mvs-primary" in p.stdout
           and "WATCHES pods app=api: Deployment/api. Scaling those changes StatefulSet/mvs-primary" in p.stdout
           and "PAUSED" in p.stdout and (rec.get("summary") or {}).get("watches", [{}])[0].get("watched") == ["Deployment/api"],
           p.stdout)
    argv = open(os.path.join(kdir, "argv.log")).read().split("\n")
    expect("tenant gate script: only ever calls kubectl get, with no --context for `default`",
           all(" get " in f" {a} " for a in argv if a) and not any("--context" in a for a in argv), str(argv))

    def previewed(cmd: str) -> None:  # delete-gate: a kubectl delete needs its own preview too
        if " delete " in f" {cmd} ":
            run(cmd + " --dry-run=server", home)

    for label, cmd in incidents:
        previewed(cmd)
        code, ev = run(cmd, home)
        v = verdicts(ev)
        expect(f"tenant gate: incident {label} is allowed with a fresh receipt and logged",
               code == 0 and [e.get("verdict") for e in v] == [allowed_v]
               and v[0]["targets"][0].get("receipt_sha256") == rec.get("sha256"), f"exit {code} {ev}")

    scale = incidents[0][1]
    # Expired receipt; then the window override.
    stale = dict(rec, ts=time.time() - 3600)
    with open(receipt, "w") as fh:
        json.dump(stale, fh)
    code, ev = run(scale, home)
    v = verdicts(ev)
    expect("tenant gate: a receipt older than 30 minutes is refused", code == 2 and v and v[0]["targets"][0]["cause"] == "receipt_expired", f"exit {code} {ev}")
    code, ev = run(scale, home, {"AMUX_TENANT_GATE_MAX_AGE_S": "7200"})
    expect("tenant gate: AMUX_TENANT_GATE_MAX_AGE_S widens the window", code == 0 and verdicts(ev)[0]["verdict"] == allowed_v, f"exit {code} {ev}")
    with open(receipt, "w") as fh:
        json.dump(rec, fh)

    # Another namespace, another session, another context.
    code, ev = run(f"kubectl -n ephemeral-rother scale deploy/api --replicas=0", home)
    expect("tenant gate: a receipt for another namespace does not cover this one",
           code == 2 and verdicts(ev)[0]["targets"][0]["cause"] == "no_receipt", f"exit {code} {ev}")
    code, ev = run(scale, home, {"AMUX_SESSION": "other-worker"})
    expect("tenant gate: another worker's receipt does not cover this worker",
           code == 2 and verdicts(ev)[0]["targets"][0]["cause"] == "no_receipt" and verdicts(ev)[0]["session"] == "other-worker", f"exit {code} {ev}")
    with open(receipt, "w") as fh:
        json.dump(dict(rec, session="other-worker"), fh)
    code, ev = run(scale, home)
    expect("tenant gate: a receipt naming another worker, in this worker's directory, is refused",
           code == 2 and verdicts(ev)[0]["targets"][0]["cause"] == "receipt_other_session", f"exit {code} {ev}")
    with open(receipt, "w") as fh:
        json.dump(dict(rec, namespace="ephemeral-rother"), fh)
    code, ev = run(scale, home)
    expect("tenant gate: a receipt at this path whose fields name another namespace is refused",
           code == 2 and verdicts(ev)[0]["targets"][0]["cause"] == "receipt_other_target", f"exit {code} {ev}")
    with open(receipt, "w") as fh:
        fh.write("{not json")
    code, ev = run(scale, home)
    expect("tenant gate: an unreadable receipt is refused", code == 2 and verdicts(ev)[0]["targets"][0]["cause"] == "receipt_unreadable", f"exit {code} {ev}")
    with open(receipt, "w") as fh:
        json.dump(rec, fh)
    ctx = "gke_example-project_us-central1_example-cluster"
    code, ev = run(f"kubectl --context {ctx} -n {INCIDENT_NS} scale deploy/api --replicas=0", home)
    expect("tenant gate: a receipt for context `default` does not cover a named --context, and the refusal says so",
           code == 2 and verdicts(ev)[0]["targets"][0]["context"] == ctx and f"tenant-gate.sh {ctx} {INCIDENT_NS}" in last_stderr
           and "under other contexts" in last_stderr, f"exit {code} {last_stderr[:500]}")
    p = gate(ctx, INCIDENT_NS)
    argv = open(os.path.join(kdir, "argv.log")).read()
    code, ev = run(f"kubectl --context={ctx} -n {INCIDENT_NS} scale deploy/api --replicas=0", home)
    expect("tenant gate: the gate for a named context passes --context and its receipt covers --context=<ctx>",
           p.returncode == 0 and f"--context {ctx}" in argv and code == 0, f"gate {p.returncode} {p.stderr} guard {code} {ev}")
    arn = "arn:aws:eks:us-east-1:1:cluster/x"
    p = gate(arn, INCIDENT_NS)
    code, ev = run(f"kubectl --context {arn} -n {INCIDENT_NS} scale deploy/api --replicas=0", home)
    expect("tenant gate: a context with / and : keys the same file in the gate and the guard",
           p.returncode == 0 and code == 0, f"gate {p.returncode} {p.stderr} guard {code} {ev}")

    # Out of scope or read-only: no receipt needed, nothing logged.
    for cmd in (f"kubectl -n ephemeral-rother get pods -o wide", f"kubectl -n ephemeral-rother describe scaledobject x",
                f"kubectl -n ephemeral-rother logs deploy/api", f"kubectl -n ephemeral-rother top pods",
                f"kubectl -n ephemeral-rother get events", "kubectl auth can-i scale deploy -n ephemeral-rother",
                f"kubectl -n ephemeral-rother port-forward svc/api 8080:80",
                "kubectl -n kube-system scale deploy/coredns --replicas=2", "kubectl -n default delete pod x",
                "helm upgrade grafana charts/grafana -n monitoring"):
        previewed(cmd)
        code, ev = run(cmd, home)
        expect(f"tenant gate: passes without a receipt: {cmd[:60]}", code == 0 and not verdicts(ev), f"exit {code} {ev}")

    code, ev = run("kubectl delete pods --all -A", home)
    expect("tenant gate: a mutation across all namespaces is refused (no one receipt covers it)",
           code == 2 and verdicts(ev)[0]["targets"][0]["cause"] == "all_namespaces", f"exit {code} {ev}")
    code, ev = run(f"echo starting && kubectl -n ephemeral-rother scale deploy/api --replicas=0", home)
    expect("tenant gate: an innocent first segment (echo) does not exempt the mutation after it", code == 2, f"exit {code} {ev}")
    code, ev = run(f"kubectl -n {INCIDENT_NS} get pods && kubectl -n ephemeral-rother rollout restart deploy/api", home)
    v = verdicts(ev)
    expect("tenant gate: each mutating segment needs its own namespace's receipt",
           code == 2 and [t["namespace"] for t in v[0]["targets"]] == ["ephemeral-rother"], f"exit {code} {ev}")
    code, ev = run(f"sh -c \"kubectl -n ephemeral-rother delete pod api-0\"", home)
    expect("tenant gate: a mutation inside sh -c is seen", code == 2, f"exit {code} {ev}")

    # The gate refuses to write a receipt for a failed or empty read.
    os.remove(receipt)
    p = gate("default", INCIDENT_NS, {"FAKE_KUBE_FAIL": "1"})
    expect("tenant gate script: a failed read exits nonzero and writes no receipt", p.returncode != 0 and not os.path.exists(receipt), f"exit {p.returncode}")
    # An empty read is the wrong namespace or context unless the namespace
    # exists there (2026-11-27: the retired mixpeek-acceptance plane's leftovers).
    p = gate("default", INCIDENT_NS, {"FAKE_KUBE_SET": "empty", "FAKE_KUBE_NS": "missing"})
    expect("tenant gate script: an empty read of a namespace that does not exist exits 2 and writes no receipt",
           p.returncode == 2 and not os.path.exists(receipt) and "empty read" in p.stderr and "does not exist" in p.stderr
           and "verdict=tenant_gate_empty_refused" in p.stderr, f"exit {p.returncode} {p.stderr}")
    p = gate("default", INCIDENT_NS, {"FAKE_KUBE_SET": "empty", "FAKE_KUBE_NS": "forbidden"})
    expect("tenant gate script: an empty read whose namespace cannot be read exits 2 and writes no receipt",
           p.returncode == 2 and not os.path.exists(receipt) and "could not be read" in p.stderr, f"exit {p.returncode} {p.stderr}")
    p = gate("default", INCIDENT_NS, {"FAKE_KUBE_SET": "empty"})
    erec = json.load(open(receipt)) if os.path.exists(receipt) else {}
    expect("tenant gate script: an existing namespace with no workloads gets a receipt that says nothing in it scales",
           p.returncode == 0 and (erec.get("summary") or {}).get("empty") is True
           and f"Nothing in {INCIDENT_NS} scales" in p.stdout and "verdict=tenant_gate_empty_namespace" in erec.get("text", ""),
           f"exit {p.returncode} {p.stdout} {p.stderr}")
    p = gate("default", INCIDENT_NS)
    expect("tenant gate script: a namespace with workloads is not marked empty",
           p.returncode == 0 and (json.load(open(receipt)).get("summary") or {}).get("empty") is False and "Nothing in" not in p.stdout,
           p.stdout)
    os.remove(receipt)
    p = gate("default", INCIDENT_NS, {"AMUX_SESSION": None})
    expect("tenant gate script: no worker identity writes no receipt", p.returncode != 0 and not os.path.exists(receipt), f"exit {p.returncode}")
    p = gate("default", INCIDENT_NS, {"FAKE_KUBE_NO_KEDA": "1"})
    expect("tenant gate script: a cluster without the KEDA CRD is still read, and says so",
           p.returncode == 0 and os.path.exists(receipt) and "no KEDA CRD" in p.stdout, f"exit {p.returncode} {p.stderr}")
    # An isolated worker as launched: identity in AMUX_ISOLATED_WORKER only.
    iso = {"AMUX_SESSION": None, "AMUX_ISOLATED_WORKER": "iso-tenant"}
    code, ev = run(scale, home, iso)
    expect("tenant gate: an isolated worker is refused without its own receipt", code == 2, f"exit {code} {ev}")
    p = gate("default", INCIDENT_NS, iso)
    code, ev = run(scale, home, iso)
    expect("tenant gate: an isolated worker's own receipt lets it through", p.returncode == 0 and code == 0, f"gate {p.returncode} {p.stderr} guard {code} {ev}")


ASK = {"tool_name": "AskUserQuestion", "tool_input": {"questions": [{
    "question": "Resubmit the failed GS-12 batch now or wait for the morning window?", "header": "Batch",
    "multiSelect": False, "options": [{"label": "Resubmit now", "description": "uses the night window"},
                                      {"label": "Wait", "description": "owner reviews first"}]}]}}


def allow_workers_cases(home: str, boundaries: list[dict]) -> None:
    """`allow_workers` (payments, live Stripe for mixpeek-finances): the named
    worker passes only from its own pane; a claimed name from another pane, or
    another worker, is refused; every other provider stays refused for it."""
    b = next((x for x in boundaries if x.get("id") == "payments"), None)
    rule = next((r for r in (b or {}).get("deny") or [] if r.get("allow_workers")), None)
    expect("payments carries a rule with allow_workers", rule is not None)
    if not rule:
        return
    worker = rule["allow_workers"][0]
    live = rule["block_examples"][0]

    def verdicts(ev: list[dict]) -> list[str]:
        return [e.get("verdict") for e in ev if e.get("boundary") == "payments"]

    def pane(name: str) -> dict:
        """A `tmux` that says this test's process is `name`'s pane ("" for no pane),
        so the guard's own walk up the process tree is what answers."""
        d = os.path.join(home, "fake-tmux-" + (name or "none"))
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "tmux"), "w") as f:
            f.write("#!/bin/sh\n" + (f"echo '{os.getpid()} {name}'\n" if name else ""))
        os.chmod(os.path.join(d, "tmux"), 0o755)
        return {"PATH": d + os.pathsep + os.environ.get("PATH", "")}

    code, ev = run(live, home, {"AMUX_SESSION": worker, **pane(f"amux-{worker}")})
    expect(f"allow_workers: {worker} in its own pane may call live Stripe, and it is logged",
           code == 0 and "boundary_allowed_worker" in verdicts(ev), f"exit {code} {ev}")
    code, ev = run(live, home, {"AMUX_SESSION": worker, **pane("amux-some-other-lane")})
    expect(f"allow_workers: AMUX_SESSION={worker} from another worker's pane is refused and says why",
           code == 2 and "boundary_worker_unverified" in verdicts(ev) and "boundary_refused" in verdicts(ev), f"exit {code} {ev}")
    code, ev = run(live, home, {"AMUX_SESSION": worker, **pane("")})
    expect(f"allow_workers: AMUX_SESSION={worker} outside any amux pane is refused", code == 2, f"exit {code} {ev}")
    code, ev = run(live, home, {"AMUX_SESSION": worker, "AMUX_BOUNDARIES_PANE_SESSION_SAMPLE": f"amux-{worker}", **pane("amux-some-other-lane")})
    expect("allow_workers: no environment variable stands in for the pane", code == 2, f"exit {code} {ev}")
    code, ev = run(live, home, {"AMUX_SESSION": worker})
    expect(f"allow_workers: AMUX_SESSION={worker} from this test's real process tree is refused",
           code == 2 and "boundary_worker_unverified" in verdicts(ev), f"exit {code} {ev}")
    code, ev = run(live, home, {"AMUX_SESSION": "some-other-lane", **pane(f"amux-{worker}")})
    expect("allow_workers: an unlisted worker is refused live Stripe", code == 2, f"exit {code} {ev}")
    others = [r for r in b["deny"] if r is not rule]
    for r in others:
        for ex in r.get("block_examples") or []:
            code, ev = run(ex, home, {"AMUX_SESSION": worker, **pane(f"amux-{worker}")})
            expect(f"allow_workers: {worker} is still refused: {ex[:60]}", code == 2, f"exit {code} {ev}")


def modal_cases(home: str, boundaries: list[dict]) -> None:
    """orchestrator-modal (2026-10-27): an orchestrator never opens a modal prompt."""
    b = next((b for b in boundaries if b.get("kind") == "modal"), None)
    expect("the registry carries the orchestrator-modal boundary", b is not None)
    if b is None:
        return
    cfg = b["modal"]
    verdict = cfg.get("verdict")
    expect("orchestrator-modal: the verdict is modal_prompt_refused", verdict == "modal_prompt_refused", str(verdict))
    # The guard only sees the tools its settings matcher names.
    import importlib.util
    spec = importlib.util.spec_from_file_location("installer", os.path.join(HERE, "install-claude-status-hooks.py"))
    inst = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(inst)
    import re as _re
    matcher = inst.canonical_boundary_guard("/x/boundary-guard.py")[0]["matcher"]
    sub = next((x for x in boundaries if x.get("kind") == "subagents"), {}).get("subagents") or {}
    red = [(x.get("redirect") or {}) for x in boundaries if x.get("kind") == "redirect"]
    wanted = list(cfg.get("tools") or []) + list(sub.get("tools") or []) + [t for r in red for t in r.get("tools") or []]
    missing = [t for t in wanted if not _re.search(matcher, t)]
    expect("the installed guard matcher names every modal, subagent and redirect tool", not missing, f"missing {missing} from {matcher}")
    expect("the guard matcher stays anchored (no AskUserQuestionX)", not _re.search(matcher, "AskUserQuestionX"), matcher)

    def modal(ev: list[dict]) -> list[dict]:
        return [e for e in ev if e.get("verdict") == verdict and e.get("boundary") == b["id"]]

    listed = cfg["orchestrators"][0]
    for tool in cfg.get("tools") or []:
        pl = ASK if tool == "AskUserQuestion" else {"tool_name": tool, "tool_input": {"plan": "x"}}
        code, ev = run_payload(pl, home, {"AMUX_SESSION": None, "AMUX_ISOLATED_WORKER": listed})
        hit = modal(ev)
        expect(f"orchestrator-modal: {tool} is refused for listed orchestrator {listed} (isolated, as launched)",
               code == 2 and bool(hit) and hit[0].get("tool") == tool and hit[0].get("level") == "WARN", f"exit {code} {ev}")
    run_payload(ASK, home, {"AMUX_SESSION": listed})
    expect("orchestrator-modal: the refusal restates the question as numbered options and says keep working",
           "1. Resubmit now" in last_stderr and "2. Wait" in last_stderr and "numbered options" in last_stderr
           and "keep working" in last_stderr, last_stderr)
    code, ev = run_payload(ASK, home, {"AMUX_SESSION": "some-builder"})
    expect("orchestrator-modal: AskUserQuestion is allowed for an unlisted worker", code == 0 and not modal(ev), f"exit {code} {ev}")
    code, ev = run_payload(ASK, home, {"AMUX_SESSION": "some-builder", "AMUX_ORCHESTRATOR": "1"})
    expect("orchestrator-modal: AMUX_ORCHESTRATOR=1 makes an unlisted worker an orchestrator",
           code == 2 and bool(modal(ev)) and "AMUX_ORCHESTRATOR" in modal(ev)[0].get("orchestrator_by", ""), f"exit {code} {ev}")
    code, ev = run_payload(ASK, home, {"AMUX_SESSION": listed, "AMUX_ORCHESTRATOR": "0"})
    expect("orchestrator-modal: AMUX_ORCHESTRATOR=0 releases a listed worker", code == 0 and not modal(ev), f"exit {code} {ev}")
    env_file = os.path.join(home, "sessions", "some-builder.env")
    with open(env_file, "w") as fh:
        fh.write('AMUX_ORCHESTRATOR="1"\n')
    code, ev = run_payload(ASK, home, {"AMUX_SESSION": "some-builder"})
    expect("orchestrator-modal: a scoped AMUX_ORCHESTRATOR=1 in sessions/<worker>.env applies without a restart",
           code == 2 and bool(modal(ev)), f"exit {code} {ev}")
    os.unlink(env_file)
    code, ev = run_payload({"tool_name": "Bash", "tool_input": {"command": "echo hi"}}, home, {"AMUX_SESSION": listed})
    expect("orchestrator-modal: other tools are untouched for an orchestrator", code == 0 and not modal(ev), f"exit {code} {ev}")
    # Nothing configured: an empty list and no env refuse nobody.
    bare = os.path.join(home, "no-orchestrators.toml")
    with open(REGISTRY) as src, open(bare, "w") as fh:
        text = src.read()
        # Whatever the registry lists: a copy of its names here went stale when
        # one was renamed in the test alone (703a1b293).
        fh.write(re.sub(r"(?m)^orchestrators = \[[^\]]*\]", "orchestrators = []", text))
    expect("orchestrator-modal: test fixture emptied the orchestrators list", "orchestrators = []" in open(bare).read())
    code, ev = run_payload(ASK, home, {"AMUX_SESSION": listed}, registry=bare)
    expect("orchestrator-modal: with nothing configured AskUserQuestion is allowed", code == 0 and not modal(ev), f"exit {code} {ev}")


def scheduling_cases(home: str, boundaries: list[dict]) -> None:
    """scheduling (2026-11-06): Claude's own scheduler tools are refused for every amux worker,
    isolated ones too, and the refusal names the amux command for that tool."""
    b = next((x for x in boundaries if x.get("id") == "scheduling"), None)
    expect("the registry carries the scheduling boundary", b is not None and b.get("kind") == "redirect")
    if b is None:
        return
    cfg = b["redirect"]
    expect("scheduling: it covers ScheduleWakeup and the three Cron tools",
           set(cfg.get("tools") or []) == {"ScheduleWakeup", "CronCreate", "CronList", "CronDelete"}, str(cfg.get("tools")))
    want = {"ScheduleWakeup": "amux wake 20m", "CronCreate": "amux wake --every", "CronList": "amux wake --list",
            "CronDelete": "amux wake --cancel"}
    for tool, cmd in want.items():
        pl = {"tool_name": tool, "tool_input": {"delaySeconds": 1200, "prompt": "check", "reason": "x"}}
        code, ev = run_payload(pl, home, {"AMUX_SESSION": None, "AMUX_ISOLATED_WORKER": "construction"})
        hit = [e for e in ev if e.get("verdict") == "claude_scheduler_refused" and e.get("tool") == tool]
        expect(f"scheduling: {tool} is refused for an isolated worker (as launched)", code == 2 and bool(hit), f"exit {code} {ev}")
        expect(f"scheduling: the {tool} refusal names `{cmd}`", cmd in last_stderr, last_stderr)
    code, ev = run_payload({"tool_name": "ScheduleWakeup", "tool_input": {}}, home, {"AMUX_SESSION": "contoso"})
    expect("scheduling: ScheduleWakeup is refused for a non-isolated worker", code == 2, f"exit {code} {ev}")
    code, ev = run_payload({"tool_name": "ScheduleWakeup", "tool_input": {}}, home,
                           {"AMUX_SESSION": None, "AMUX_ISOLATED_WORKER": None})
    expect("scheduling: a Claude session that is not an amux worker keeps ScheduleWakeup", code == 0, f"exit {code} {ev}")
    code, ev = run_payload({"tool_name": "Monitor", "tool_input": {}}, home, {"AMUX_SESSION": "contoso"})
    expect("scheduling: other tools (Monitor) are untouched", code == 0, f"exit {code} {ev}")


def push_gate_cases(home: str, boundaries: list[dict]) -> None:
    """push-gates (2026-10-27, MSG-98201): a subagent pushed to mixpeek main
    from a fresh clone with no pre-push hook installed, chained after a
    precheck that had refused. Temp repos: one SHIPS .githooks/pre-push, one
    ships nothing but has a mixpeek remote URL (the registry's `repos`), one
    ships nothing at all."""
    b = next((x for x in boundaries if x.get("id") == "push-gates"), None)
    expect("the registry carries the push-gates boundary", b is not None and b.get("kind") == "push_gates")
    if b is None:
        return
    root = os.path.join(home, "push-repos")
    os.makedirs(root)
    git_env = {"GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1"}

    def git(*args: str, cwd: str) -> None:
        subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, env={**os.environ, **git_env})

    def repo(name: str, url: str, ship: bool) -> str:
        d = os.path.join(root, name)
        os.makedirs(d)
        git("init", "-q", "-b", "main", cwd=d)
        git("remote", "add", "origin", url, cwd=d)
        if ship:
            os.makedirs(os.path.join(d, ".githooks"))
            hook = os.path.join(d, ".githooks", "pre-push")
            with open(hook, "w") as fh:
                fh.write("#!/bin/sh\nexit 0\n")
            os.chmod(hook, 0o755)
        return d

    ships = repo("ships", os.path.join(root, "remote.git"), True)
    by_url = repo("by-url", "git@github.com:mixpeek/mixpeek.git", False)
    plain = repo("plain", os.path.join(root, "other.git"), False)
    elsewhere = os.path.join(root, "not-a-repo")
    os.makedirs(elsewhere)

    def push(cmd: str, cwd: str, extra: dict | None = None) -> tuple[int, list[dict]]:
        code, ev = run_payload({"tool_name": "Bash", "cwd": cwd, "tool_input": {"command": cmd}}, home,
                               {**git_env, **(extra or {})})
        return code, [e for e in ev if e.get("boundary") == "push-gates"]

    def refused(ev: list[dict], cause: str) -> bool:
        return any(e.get("verdict") == "push_gate_refused" and any(t.get("cause") == cause for t in e.get("targets", []))
                   for e in ev)

    # Refused: the repo ships a pre-push hook and this clone has not installed it.
    for cmd, where in (("git push origin main", ships),
                       ("false && git push origin main", ships),
                       ("true; git push origin HEAD:main", ships),
                       ("./precheck.sh || git push origin main", ships),
                       ("git push origin HEAD:refs/heads/main", ships),
                       ("git push", ships),
                       ("git push --all origin", ships),
                       ("git push --mirror origin", ships),
                       ("git push origin +feature:master", ships),
                       ("git push origin --delete main", ships),
                       (f"git -C {ships} push origin main", elsewhere),
                       (f"cd {ships} && git push origin main", elsewhere),
                       (f"bash -c 'cd {ships} && git push origin main'", elsewhere),
                       ("git push origin main", by_url)):
        code, ev = push(cmd, where)
        expect(f"push gate: refused without the shipped hook installed: {cmd[:70]}",
               code == 2 and refused(ev, "hook_not_installed"), f"exit {code} {ev} {last_stderr[:300]}")
    code, ev = push("git push origin main", ships)
    expect("push gate: the refusal names the exact install step and says to push again",
           "git config core.hooksPath .githooks`, then push again" in last_stderr, last_stderr[:500])
    code, ev = push("git push origin main", by_url)
    expect("push gate: a repo named by remote URL in the registry is refused, with its install step",
           code == 2 and bool(ev) and "registry:" in str(ev[0]["targets"][0].get("ships_hook")), f"exit {code} {ev}")
    # Tracking: a feature branch whose upstream is main, with push.default=upstream.
    upstream = repo("upstream", os.path.join(root, "remote.git"), True)
    git("checkout", "-q", "-b", "feature", cwd=upstream)
    git("config", "branch.feature.remote", "origin", cwd=upstream)
    git("config", "branch.feature.merge", "refs/heads/main", cwd=upstream)
    git("config", "push.default", "upstream", cwd=upstream)
    code, ev = push("git push", upstream)
    expect("push gate: a bare push from a branch whose upstream is main is refused", code == 2 and refused(ev, "hook_not_installed"),
           f"exit {code} {ev}")

    # Allowed: not a protected branch, a repo that ships nothing, a dry run, text that only names a push.
    for cmd, where, logged in (("git push origin feature", ships, False),
                               ("git push -u origin HEAD:refs/heads/fix-1", ships, False),
                               ("git push origin main", plain, True),
                               ("git push --dry-run origin main", ships, False),
                               ("git push -n origin main", ships, False),
                               ("grep -rn 'git push origin main' docs/", ships, False),
                               ("git commit -m 'never git push origin main without hooks'", ships, False),
                               ("git log --oneline -3", ships, False)):
        code, ev = push(cmd, where)
        ok = code == 0 and (bool(ev) and ev[0]["verdict"] == "push_gate_allowed" if logged else not ev)
        expect(f"push gate: allowed{' and logged' if logged else ', nothing logged'}: {cmd[:60]} in {os.path.basename(where)}",
               ok, f"exit {code} {ev} {last_stderr[:300]}")

    # Install the hook the way the refusal says; then the push is allowed and logged.
    git("config", "core.hooksPath", ".githooks", cwd=ships)
    for cmd, where in (("git push origin main", ships), ("true; git push origin HEAD:main", ships),
                       (f"git -C {ships} push origin main", elsewhere)):
        code, ev = push(cmd, where)
        expect(f"push gate: allowed and logged once core.hooksPath is set: {cmd[:60]}",
               code == 0 and bool(ev) and ev[0]["verdict"] == "push_gate_allowed" and ev[0]["targets"][0]["hook_installed"] is True,
               f"exit {code} {ev} {last_stderr[:300]}")
    # Skipping the hooks is refused even with the hook installed.
    for cmd, cause in (("git push --no-verify origin main", "no_verify"),
                       ("false && git push --no-verify origin HEAD:main", "no_verify"),
                       ("git -c core.hooksPath=/dev/null push origin main", "hooks_disabled_inline"),
                       ("git -c core.hooksPath= push origin main", "hooks_disabled_inline"),
                       ("GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/dev/null git push origin main",
                        "hooks_disabled_inline")):
        code, ev = push(cmd, ships)
        expect(f"push gate: refused ({cause}): {cmd[:70]}", code == 2 and refused(ev, cause), f"exit {code} {ev}")
    code, ev = push(f"git -c core.hooksPath={elsewhere} push origin main", ships)
    expect("push gate: an inline core.hooksPath to a dir without pre-push is refused as not installed",
           code == 2 and refused(ev, "hook_not_installed"), f"exit {code} {ev}")
    code, ev = push("git push --no-verify origin feature", ships)
    expect("push gate: --no-verify to a non-protected branch is not this boundary's concern", code == 0 and not ev, f"exit {code} {ev}")
    # An installed hook that is not executable does not count.
    os.chmod(os.path.join(ships, ".githooks", "pre-push"), 0o644)
    code, ev = push("git push origin main", ships)
    expect("push gate: a pre-push hook that is not executable counts as not installed", code == 2 and refused(ev, "hook_not_installed"),
           f"exit {code} {ev}")
    os.chmod(os.path.join(ships, ".githooks", "pre-push"), 0o755)

    # Fails closed when the hook state cannot be read.
    code, ev = push("git push origin main", elsewhere)
    expect("push gate: a push to main outside any repository is refused and says the check fails closed",
           code == 2 and refused(ev, "probe_failed") and "fails closed" in last_stderr and ev[0].get("measured") is False,
           f"exit {code} {ev} {last_stderr[:300]}")
    code, ev = push("cd $SOMEWHERE && git push origin main", ships)
    expect("push gate: a cd to a directory it cannot resolve is refused (repo unknown)", code == 2 and refused(ev, "repo_unknown"),
           f"exit {code} {ev}")
    code, ev = push("ssh build-host 'cd /src/mixpeek && git push origin main'", ships)
    expect("push gate: a push run over ssh on another host is refused (repo unknown)", code == 2 and refused(ev, "repo_unknown"),
           f"exit {code} {ev}")
    # Every push segment is judged on its own repo.
    code, ev = push(f"cd {plain} && git push origin main && cd {by_url} && git push origin main", ships)
    expect("push gate: each push segment is judged in its own directory",
           code == 2 and bool(ev) and [os.path.basename(t["repo"]) for t in ev[0]["targets"]] == ["by-url"], f"exit {code} {ev}")
    # Isolated workers as launched are covered.
    code, ev = push("git push origin main", by_url, {"AMUX_SESSION": None, "AMUX_ISOLATED_WORKER": "iso-push"})
    expect("push gate: an isolated worker (AMUX_ISOLATED_WORKER only) is refused too", code == 2, f"exit {code} {ev}")

    # Land queue (2026-10-27, L-141): a repo whose `repos` entry sets land = true
    # (mixpeek) lands main through `amux land`; a direct push is refused even with
    # the hook installed. amux has no land: its flow is a direct push.
    land_repo = repo("land-mixpeek", "git@github.com:mixpeek/mixpeek.git", True)
    amux_repo = repo("direct-amux", "https://github.com/mixpeek/amux.git", True)
    for d in (land_repo, amux_repo):
        git("config", "core.hooksPath", ".githooks", cwd=d)
    git("remote", "add", "mx", "git@github.com:mixpeek/mixpeek.git", cwd=amux_repo)

    def land_refused(ev: list[dict]) -> bool:
        return any(e.get("verdict") == "push_gate_land_required" and e.get("level") == "WARN"
                   and any(t.get("cause") == "land_required" for t in e.get("targets", [])) for e in ev)

    for cmd, where in (("git push origin main", land_repo),
                       ("git push origin HEAD:main", land_repo),
                       ("git push", land_repo),
                       (f"git -C {land_repo} push origin HEAD:main", elsewhere),
                       (f"cd {land_repo} && git push origin main", elsewhere),
                       ("./precheck.sh && git push origin main", land_repo),
                       ("git push mx HEAD:main", amux_repo),
                       ("git push git@github.com:mixpeek/mixpeek.git HEAD:main", amux_repo)):
        code, ev = push(cmd, where)
        expect(f"push gate: a direct push to main in a land repo is refused (land_required): {cmd[:70]} in {os.path.basename(where)}",
               code == 2 and land_refused(ev) and "`amux land --detach`" in last_stderr, f"exit {code} {ev} {last_stderr[:300]}")
    code, ev = push("git push origin main", land_repo)
    expect("push gate: the land refusal says to run `amux land --detach` instead of git push, from the repo",
           f"{os.sep}land-mixpeek, run `amux land --detach` instead of git push" in last_stderr, last_stderr[:500])
    for cmd, where, logged in (("git push origin main", amux_repo, True),
                               ("git push origin HEAD:main", amux_repo, True),
                               ("git push https://github.com/someone/fork.git HEAD:main", land_repo, True),
                               ("amux land --detach", land_repo, False),
                               ("amux land --detach --branch main", land_repo, False),
                               ("git push origin feature", land_repo, False),
                               ("git push -u origin HEAD:refs/heads/fix-land", land_repo, False),
                               ("git push --dry-run origin main", land_repo, False),
                               ("git push -n origin HEAD:main", land_repo, False)):
        code, ev = push(cmd, where)
        ok = code == 0 and (bool(ev) and ev[0]["verdict"] == "push_gate_allowed" if logged else not ev)
        expect(f"push gate: allowed beside the land rule{' and logged' if logged else ', nothing logged'}: {cmd[:60]} in {os.path.basename(where)}",
               ok, f"exit {code} {ev} {last_stderr[:300]}")
    code, ev = push("git push origin main", by_url)
    expect("push gate: a land repo without the hook names the install step, then amux land --detach",
           code == 2 and refused(ev, "hook_not_installed")
           and "git config core.hooksPath .githooks`, then run `amux land --detach`" in last_stderr, last_stderr[:500])
    code, ev = push(f"cd {amux_repo} && git push origin main && cd {land_repo} && git push origin main", elsewhere)
    expect("push gate: in one command, the amux push passes and the land-repo push is refused",
           code == 2 and land_refused(ev) and [os.path.basename(t["repo"]) for e in ev for t in e.get("targets", [])
                                               if e.get("verdict") == "push_gate_land_required"] == ["land-mixpeek"],
           f"exit {code} {ev}")


def delete_gate_cases(home: str, boundaries: list[dict]) -> None:
    """delete-gate (V7-delete, 2026-10-27): a cluster or cloud delete needs an
    unused preview of the same target from this worker, recorded before this
    command and inside the TTL. Every rule has a refused case and its twin."""
    b = next((x for x in boundaries if x.get("id") == "delete-gate"), None)
    expect("the registry carries the delete-gate boundary", b is not None and b.get("kind") == "delete_gate")
    if b is None:
        return
    cfg = b["delete_gate"]
    v_ref, v_prev, v_ok = cfg["verdict_refused"], cfg["verdict_preview"], cfg["verdict_allowed"]
    expect("delete gate: the TTL is set in the registry (15 min)", cfg.get("max_age_s") == 900, str(cfg.get("max_age_s")))
    rdir = os.path.join(home, cfg["dir"], "boundary-test")

    def dg(cmd: str, extra: dict | None = None, h: str = home) -> tuple[int, list[dict]]:
        code, ev = run(cmd, h, extra)
        return code, [e for e in ev if e.get("boundary") == "delete-gate"]

    def refused(code: int, ev: list[dict], cause: str) -> bool:
        return code == 2 and len(ev) == 1 and ev[0]["verdict"] == v_ref and ev[0]["level"] == "WARN" \
            and ev[0]["targets"] and all(t["cause"] == cause for t in ev[0]["targets"])

    # Each tool: refused without a preview (the refusal names the exact
    # preview), the preview is recorded, then the delete is allowed with the
    # same operand, then a second delete is refused (a receipt is used once).
    tools = [
        ("kubectl", "kubectl delete pod api-0 -n scratch-r1", "kubectl delete pod api-0 -n scratch-r1 --dry-run=server -o name",
         "kubectl delete pod api-0 --namespace=scratch-r1"),
        ("gcloud delete", "gcloud compute instances delete vm-1 --zone us-central1-a --quiet",
         "gcloud compute instances describe vm-1 --zone=us-central1-a", "gcloud compute instances :: vm-1 --zone=us-central1-a"),
        ("gcloud storage rm", "gcloud storage rm --recursive gs://mxp-bucket/ns_1/", "gcloud storage ls -r gs://mxp-bucket/ns_1",
         "gcs -r gs://mxp-bucket/ns_1"),
        ("gsutil rm", "gsutil -m rm -r gs://mxp-bucket/ns_2", "gsutil ls -r gs://mxp-bucket/ns_2", "gcs -r gs://mxp-bucket/ns_2"),
    ]
    for label, delete, preview, operand in tools:
        code, ev = dg(delete)
        expect(f"delete gate: {label} is refused without a preview",
               refused(code, ev, "no_preview") and ev[0]["targets"][0]["operand"] == operand and ev[0]["measured"] is True,
               f"exit {code} {ev}")
        expect(f"delete gate: the {label} refusal names the exact preview to run", preview in last_stderr, last_stderr[:600])
        code, ev = dg(preview)
        expect(f"delete gate: the {label} preview runs and is recorded with its operand",
               code == 0 and [e["verdict"] for e in ev] == [v_prev] and ev[0]["targets"][0]["operand"] == operand, f"exit {code} {ev}")
        code, ev = dg(delete)
        expect(f"delete gate: {label} is allowed after a matching preview",
               code == 0 and [e["verdict"] for e in ev] == [v_ok] and ev[0]["targets"][0]["operand"] == operand
               and isinstance(ev[0]["targets"][0]["preview_age_s"], int), f"exit {code} {ev}")
        code, ev = dg(delete)
        expect(f"delete gate: a {label} preview is used once (the second delete is refused)", refused(code, ev, "no_preview"),
               f"exit {code} {ev}")

    # Equivalent spellings share a key; a different target does not.
    for label, preview, delete in (
            ("-n before the verb covers --namespace= after it, --grace-period/--force ignored",
             "kubectl -n scratch-r2 delete pod api-0 --dry-run=client -o name",
             "kubectl delete pod api-0 --namespace=scratch-r2 --grace-period=0 --force"),
            ("--project p covers --project=p", "gcloud --project p sql instances describe db-1",
             "gcloud sql instances delete db-1 --project=p --async"),
            ("gsutil ls covers gcloud storage rm of the same URL", "gsutil ls gs://mxp-bucket/obj",
             "gcloud storage rm gs://mxp-bucket/obj")):
        dg(preview)
        code, ev = dg(delete)
        expect(f"delete gate: {label}", code == 0 and [e["verdict"] for e in ev] == [v_ok], f"exit {code} {ev}")
    for label, preview, delete in (
            ("another pod", "kubectl delete pod api-0 -n scratch-r3 --dry-run=server", "kubectl delete pod api-1 -n scratch-r3"),
            ("another namespace", "kubectl delete pod api-0 -n scratch-r4 --dry-run=server", "kubectl delete pod api-0 -n scratch-r5"),
            ("another context", "kubectl --context a delete ns x1 --dry-run=server", "kubectl --context b delete ns x1"),
            ("another project", "gcloud --project p compute instances describe vm-2 --zone=z", "gcloud --project q compute instances delete vm-2 --zone=z"),
            ("another gcloud target", "gcloud compute instances describe vm-3 --zone=z", "gcloud compute instances delete vm-4 --zone=z"),
            ("a non-recursive list for a recursive rm", "gsutil ls gs://mxp-bucket/ns_3", "gsutil rm -r gs://mxp-bucket/ns_3"),
            ("another bucket path", "gsutil ls -r gs://mxp-bucket/ns_4", "gsutil rm -r gs://mxp-bucket/ns_5")):
        dg(preview)
        code, ev = dg(delete)
        expect(f"delete gate: a preview of {label} does not count", refused(code, ev, "no_preview"), f"exit {code} {ev}")
    # A gcloud delete of two targets needs both previewed.
    dg("gcloud compute disks describe d-1 --zone=z")
    code, ev = dg("gcloud compute disks delete d-1 d-2 --zone=z")
    expect("delete gate: a two-target gcloud delete with one target previewed is refused, naming the other",
           code == 2 and [t["operand"] for t in ev[0]["targets"]] == ["gcloud compute disks :: d-2 --zone=z"]
           and "gcloud compute disks describe d-2 --zone=z" in last_stderr, f"exit {code} {ev}")

    # Expired, foreign and unreadable receipts.
    exp = "kubectl delete deploy api -n scratch-r6"
    dg(exp + " --dry-run=server")
    newest = os.path.join(rdir, hashlib.sha256(b"kubectl delete deploy api --namespace=scratch-r6").hexdigest()[:32] + ".json")
    rec = json.load(open(newest))
    with open(newest, "w") as fh:
        json.dump(dict(rec, ts=time.time() - 901), fh)
    code, ev = dg(exp)
    expect("delete gate: a preview older than 15 minutes is refused", refused(code, ev, "preview_expired"), f"exit {code} {ev}")
    with open(newest, "w") as fh:
        json.dump(dict(rec, ts=time.time() - 600), fh)
    code, ev = dg(exp)
    expect("delete gate: a 10-minute-old preview is inside the window", code == 0 and ev[0]["verdict"] == v_ok, f"exit {code} {ev}")
    dg(exp + " --dry-run=server")
    with open(newest, "w") as fh:
        json.dump(dict(rec, ts=time.time(), session="other-worker"), fh)
    code, ev = dg(exp)
    expect("delete gate: a receipt naming another worker, in this worker's directory, is refused",
           refused(code, ev, "preview_other_session"), f"exit {code} {ev}")
    with open(newest, "w") as fh:
        json.dump(dict(rec, ts=time.time(), key="kubectl delete deploy other"), fh)
    code, ev = dg(exp)
    expect("delete gate: a receipt whose key names another target is refused", refused(code, ev, "preview_other_target"), f"exit {code} {ev}")
    with open(newest, "w") as fh:
        fh.write("{not json")
    code, ev = dg(exp)
    expect("delete gate: an unreadable receipt is refused", refused(code, ev, "preview_unreadable"), f"exit {code} {ev}")
    dg(exp + " --dry-run=server")
    code, ev = dg(exp, {"AMUX_SESSION": "other-worker"})
    expect("delete gate: another worker's preview does not cover this worker", refused(code, ev, "no_preview")
           and ev[0]["session"] == "other-worker", f"exit {code} {ev}")
    iso = {"AMUX_SESSION": None, "AMUX_ISOLATED_WORKER": "iso-delete"}
    code, ev = dg(exp, iso)
    expect("delete gate: an isolated worker is refused without its own preview", refused(code, ev, "no_preview"), f"exit {code} {ev}")
    dg(exp + " --dry-run=server", iso)
    code, ev = dg(exp, iso)
    expect("delete gate: an isolated worker's own preview lets it through", code == 0 and ev[0]["verdict"] == v_ok, f"exit {code} {ev}")

    # A preview chained with its delete does not satisfy it, in any order or operator.
    for cmd in ("kubectl delete ns scratch-r7 --dry-run=server && kubectl delete ns scratch-r7",
                "kubectl delete ns scratch-r7 --dry-run=server; kubectl delete ns scratch-r7",
                "gsutil ls gs://mxp-bucket/ns_7 | tee /dev/null; gsutil rm gs://mxp-bucket/ns_7",
                "bash -c 'kubectl delete ns scratch-r7 --dry-run=server -o name && kubectl delete ns scratch-r7'"):
        code, ev = dg(cmd)
        expect(f"delete gate: a preview chained with its delete is refused: {cmd[:60]}",
               refused(code, ev, "no_preview") and ev[0]["targets"][0]["chained"] is True
               and "chained in the same command does not count" in last_stderr, f"exit {code} {ev}")
    code, ev = dg("kubectl delete ns scratch-r7")
    expect("delete gate: a refused chained command records no preview (the lone delete after it is still refused)",
           refused(code, ev, "no_preview"), f"exit {code} {ev}")
    dg("kubectl delete ns scratch-r8 --dry-run=server")
    code, ev = dg("kubectl delete ns scratch-r8 && kubectl delete ns scratch-r8")
    expect("delete gate: two deletes of one target in one command need two previews", refused(code, ev, "no_preview"), f"exit {code} {ev}")

    # Wrapped, chained and option-shifted deletes are still caught.
    for cmd in ("cd /tmp && kubectl delete ns scratch-r9",
                "echo starting && gcloud --project example-project container clusters delete c1 --region us-central1",
                "gcloud container clusters delete c1 --project=example-project --region=us-central1 -q",
                "kubectl --context gke_x -n scratch-a delete pvc data-0",
                "sh -c \"gsutil -m rm -r gs://mxp-bucket/ns_9\"",
                "sudo -u ethan kubectl delete ns scratch-r9",
                "timeout 60 gcloud sql instances delete db-9",
                "KUBECONFIG=/tmp/k env kubectl delete ns scratch-r9",
                "gcloud alpha storage rm -r gs://mxp-bucket/ns_9",
                "gsutil -o GSUtil:parallel_thread_count=1 rb gs://mxp-bucket-9"):
        code, ev = dg(cmd)
        expect(f"delete gate: still caught: {cmd[:70]}", refused(code, ev, "no_preview"), f"exit {code} {ev}")
    for cmd in ("kubectl delete -f -", "cat ids | xargs -n 50 gsutil rm", "gsutil -m rm -I"):
        code, ev = dg(cmd)
        expect(f"delete gate: a delete whose targets come from stdin is refused: {cmd}", refused(code, ev, "no_target"), f"exit {code} {ev}")

    # Not a delete: passes untouched, nothing logged.
    for cmd in ("kubectl get pods -n scratch-r1", "kubectl auth can-i delete pods -n scratch-r1",
                "kubectl -n scratch-r1 describe pod api-0", "gcloud container clusters list",
                "gcloud compute instances list --filter delete", "gsutil cp a gs://mxp-bucket/a",
                "gcloud storage cp a gs://mxp-bucket/a", "echo gsutil rm gs://mxp-bucket/x",
                "git commit -m 'kubectl delete ns x was the incident'", "grep -rn 'gcloud sql instances delete' docs/",
                "rm -rf build/"):
        code, ev = dg(cmd)
        expect(f"delete gate: passes untouched: {cmd[:60]}", code == 0 and not ev, f"exit {code} {ev}")

    # Fails closed when the receipt state cannot be written or consumed.
    bad = os.path.join(home, "dg-unwritable")
    os.makedirs(os.path.join(bad, os.path.dirname(cfg["dir"])), exist_ok=True)
    with open(os.path.join(bad, cfg["dir"]), "w") as fh:
        fh.write("a file where the receipt directory should be\n")
    code, ev = dg("kubectl delete ns scratch-r10 --dry-run=server", h=bad)
    expect("delete gate: a preview whose receipt cannot be written is refused (fails closed)",
           refused(code, ev, "state_unwritable") and ev[0]["measured"] is False and "fails closed" in last_stderr, f"exit {code} {ev}")
    dg("kubectl delete ns scratch-r11 --dry-run=server")
    os.chmod(rdir, 0o500)
    try:
        code, ev = dg("kubectl delete ns scratch-r11")
    finally:
        os.chmod(rdir, 0o700)
    expect("delete gate: a delete whose receipt cannot be consumed is refused (fails closed)",
           refused(code, ev, "state_unwritable"), f"exit {code} {ev}")
    code, ev = dg("kubectl delete ns scratch-r11")
    expect("delete gate: the receipt that could not be consumed still covers one delete once writable",
           code == 0 and ev[0]["verdict"] == v_ok, f"exit {code} {ev}")

    # The owner's existing override turns it off; there is no other bypass.
    off = os.path.join(home, "dg-off.toml")
    with open(REGISTRY) as src, open(off, "w") as fh:
        fh.write(src.read().replace('kind = "delete_gate"\n', 'kind = "delete_gate"\nenabled = false\n'))
    code, ev = run("kubectl delete ns scratch-r12", home, registry=off)
    expect("delete gate: enabled = false (the owner's override) turns it off", code == 0 and not ev, f"exit {code} {ev}")


def main() -> int:
    reg = tomllib.load(open(REGISTRY, "rb"))
    boundaries = reg["boundary"]
    with tempfile.TemporaryDirectory() as home:
        os.makedirs(os.path.join(home, "sessions"))
        n_rules = 0
        if os.environ.get("BOUNDARY_TEST_ONLY") == "delete-gate":  # a fast loop for mutation runs
            delete_gate_cases(home, boundaries)
            print(f"{cases - len(failures)} of {cases} delete-gate cases passed (BOUNDARY_TEST_ONLY)")
            return 1 if failures else 0
        for b in boundaries:
            for i, rule in enumerate(b.get("deny") or []):
                n_rules += 1
                if not rule.get("block_examples"):
                    expect(f"{b['id']}#{i} has block examples", False, "a rule without one cannot be shown to work")
                refused_verdict = (rule.get("requires_receipt") or {}).get("verdict_refused") or "boundary_refused"
                for ex in rule.get("block_examples") or []:
                    code, ev = run(ex, home)
                    by = [e.get("boundary") for e in ev if e.get("verdict") == refused_verdict]
                    expect(f"{b['id']}#{i} blocks: {ex[:70]}", code == 2 and by == [b["id"]], f"exit {code}, refused by {by}")
                for ex in rule.get("allow_examples") or []:
                    code, ev = run(ex, home)
                    expect(f"{b['id']}#{i} allows: {ex[:70]}", code == 0, f"exit {code}, {[e.get('boundary') for e in ev]}")
            res = b.get("resources")
            if res:
                for ex in res.get("heavy_block_examples") or []:
                    code, ev = run(ex, home, {"AMUX_BOUNDARIES_HOST_SAMPLE": CRITICAL})
                    expect(f"{b['id']} refuses at critical: {ex[:60]}", code == 2 and any(e.get("verdict") == "resources_refused" for e in ev), f"exit {code}")
                    code, _ = run(ex, home)
                    expect(f"{b['id']} allows when ok: {ex[:60]}", code == 0, f"exit {code}")
                for ex in res.get("heavy_allow_examples") or []:
                    code, ev = run(ex, home, {"AMUX_BOUNDARIES_HOST_SAMPLE": CRITICAL})
                    expect(f"{b['id']} allows at critical: {ex[:60]}", code == 0, f"exit {code}")
                code, ev = run("AMUX_RESOURCES_ACK=\"hotfix\" cargo build", home, {"AMUX_BOUNDARIES_HOST_SAMPLE": CRITICAL})
                expect(f"{b['id']} records an acknowledged heavy command", code == 0 and any(e.get("verdict") == "resources_acknowledged" and e.get("ack") == "hotfix" for e in ev), f"exit {code} {ev}")
                if res.get("critical_action") == "slow":
                    slow_lane_cases(b, home)
                # Disk budget (mxp-gs12 review, 2026-10-18), each verdict with its twin.
                GB = 1024 ** 3
                def sample(used, measured=True):
                    return json.dumps({"measured": measured, "bytes": used if measured else None,
                                       "paths": {"/scratch": used} if measured else {}, "n_considered": 1,
                                       "why_unmeasured": None if measured else "test"})
                over = {"AMUX_WORKER_DISK_GB": "1", "AMUX_DISK_USAGE_SAMPLE": sample(2 * GB)}
                code, ev = run("cargo build", home, over)
                expect(f"{b['id']} refuses heavy work past the disk budget", code == 2 and any(e.get("verdict") == "disk_budget_refused" and e.get("measured") is True for e in ev), f"exit {code} {ev}")
                code, ev = run("git status", home, over)
                expect(f"{b['id']} lets light work through past the disk budget", code == 0, f"exit {code} {ev}")
                code, ev = run("AMUX_DISK_ACK=\"release build\" cargo build", home, over)
                expect(f"{b['id']} records an acknowledged over-budget heavy command", code == 0 and any(e.get("verdict") == "disk_budget_acknowledged" and e.get("ack") == "release build" for e in ev), f"exit {code} {ev}")
                code, ev = run("cargo build", home, {"AMUX_WORKER_DISK_GB": "1", "AMUX_DISK_USAGE_SAMPLE": sample(int(0.85 * GB))})
                expect(f"{b['id']} warns at 85% of the disk budget and runs the command", code == 0 and any(e.get("verdict") == "disk_budget_warn" for e in ev), f"exit {code} {ev}")
                code, ev = run("cargo build", home, {"AMUX_WORKER_DISK_GB": "1", "AMUX_DISK_USAGE_SAMPLE": sample(int(0.10 * GB))})
                expect(f"{b['id']} is silent well under the disk budget", code == 0 and not any(str(e.get("verdict", "")).startswith("disk_budget") for e in ev), f"exit {code} {ev}")
                code, ev = run("cargo build", home, {"AMUX_WORKER_DISK_GB": "0", "AMUX_DISK_USAGE_SAMPLE": sample(2 * GB)})
                expect(f"{b['id']} AMUX_WORKER_DISK_GB=0 turns the disk check off", code == 0 and not any(str(e.get("verdict", "")).startswith("disk_budget") for e in ev), f"exit {code} {ev}")
                code, ev = run("cargo build", home, {"AMUX_WORKER_DISK_GB": "1", "AMUX_DISK_USAGE_SAMPLE": sample(0, measured=False)})
                expect(f"{b['id']} an unmeasured disk reading lets work through and says so", code == 0 and any(e.get("verdict") == "disk_budget_unmeasured" and e.get("measured") is False for e in ev), f"exit {code} {ev}")
                # The real measurement path: du on a scratch dir, then the refusal quotes it.
                scratch = os.path.join(home, "tmp", "boundary-test")
                os.makedirs(scratch, exist_ok=True)
                with open(os.path.join(scratch, "target.bin"), "wb") as fh:
                    fh.write(os.urandom(3 * 1024 * 1024))
                menv = {k: v for k, v in os.environ.items() if not k.startswith("AMUX_")}
                menv["AMUX_HOME"] = home
                subprocess.run([sys.executable, GUARD, "--measure-disk", "boundary-test"], env=menv, timeout=60)
                code, ev = run("cargo build", home, {"AMUX_WORKER_DISK_GB": "0.001"})
                hit = [e for e in ev if e.get("verdict") == "disk_budget_refused"]
                expect(f"{b['id']} measures real scratch with du and refuses past a 1 MB budget", code == 2 and hit and hit[0].get("used_bytes", 0) >= 3 * 1024 * 1024, f"exit {code} {ev}")
                code, ev = run("cargo build", home, {"AMUX_WORKER_DISK_GB": "1"})
                expect(f"{b['id']} the same real scratch passes a 1 GB budget", code == 0 and not any(e.get("verdict") == "disk_budget_refused" for e in ev), f"exit {code} {ev}")
                # Mac disk RCA 20261025-190143: du on a 236 GB scratch took 896s, past the
                # old 240s deadline, so the budget never applied. A measurement 10 minutes
                # in must still hold the lock: no second du starts beside it.
                lock = os.path.join(home, "state", "disk-usage", "boundary-test.json.measuring")
                cache = os.path.join(home, "state", "disk-usage", "boundary-test.json")
                with open(cache, "w") as fh:
                    json.dump({"worker": "boundary-test", "ts": time.time() - 7200, "measured": True, "bytes": 1, "paths": {}, "n_considered": 1}, fh)
                open(lock, "w").close()
                ten_min_ago = time.time() - 600
                os.utime(lock, (ten_min_ago, ten_min_ago))
                code, ev = run("cargo build", home, {"AMUX_WORKER_DISK_GB": "1"})
                expect(f"{b['id']} a disk measurement 10 minutes in keeps its lock (no second du)", abs(os.stat(lock).st_mtime - ten_min_ago) < 1, f"lock mtime moved by {os.stat(lock).st_mtime - ten_min_ago:.0f}s")
                os.unlink(lock)

        # Subagent cap (mxp-gs12 review, 2026-10-18), each verdict with its twin.
        n_sub = sum(1 for b in boundaries if b.get("kind") == "subagents")
        expect("the registry carries the subagents boundary", n_sub == 1, f"{n_sub} subagents boundaries")
        if n_sub:
            def refused(ev: list[dict], cause: str) -> list[dict]:
                return [e for e in ev if e.get("verdict") == "subagent_cap_refused" and e.get("cause") == cause]

            tp = conversation(home, "under", running=3, finished=5, stale=2, no_meta_cold=2)
            code, ev = run_payload(agent_call(tp), home)
            expect("subagents: 3 running under a cap of 4 is allowed (finished, stale and cold ones not counted)",
                   code == 0 and not any(str(e.get("verdict", "")).startswith("subagent_cap") for e in ev), f"exit {code} {ev}")
            tp = conversation(home, "at", running=4, finished=3)
            code, ev = run_payload(agent_call(tp), home)
            hit = refused(ev, "running_cap")
            expect("subagents: 4 running at a cap of 4 is refused, logged WARN with the count",
                   code == 2 and bool(hit) and hit[0].get("running") == 4 and hit[0].get("limit") == 4
                   and hit[0].get("level") == "WARN" and hit[0].get("measured") is True, f"exit {code} {ev}")
            expect("subagents: the refusal tells the model the count, the limit and when to retry",
                   "4 subagents running" in last_stderr and "limit is 4" in last_stderr and "Retry when" in last_stderr, last_stderr)
            # A restart ends every in-process subagent without a finished flag (2026-10-19, mxp-gs12).
            rtp = conversation(home, "restarted", running=9)
            code, ev = run_payload(agent_call(rtp), home, {"AMUX_SUBAGENT_HOST_START": str(time.time() + 60)})
            expect("subagents: agents last written before the host process started are not counted",
                   code == 0 and not refused(ev, "running_cap"), f"exit {code} {ev}")
            code, ev = run_payload(agent_call(rtp), home, {"AMUX_SUBAGENT_HOST_START": str(time.time() - 3600)})
            hit = refused(ev, "running_cap")
            expect("subagents: control: the same agents written after the host started are refused",
                   code == 2 and bool(hit) and hit[0].get("ended_by_restart") == 0 and hit[0].get("host_start_measured") is True,
                   f"exit {code} {ev}")
            stp = conversation(home, "stopped", running=3, stopped=2)
            code, ev = run_payload(agent_call(stp), home)
            expect("subagents: stopped agents (interrupt last, no finished flag) are not counted",
                   code == 0 and not refused(ev, "running_cap"), f"exit {code} {ev}")
            stp = conversation(home, "resumed", running=3, resumed=1)
            code, ev = run_payload(agent_call(stp), home)
            hit = refused(ev, "running_cap")
            expect("subagents: control: an agent resumed after its interrupt counts again",
                   code == 2 and bool(hit) and hit[0].get("running") == 4 and hit[0].get("ended_by_stop") == 0,
                   f"exit {code} {ev}")
            code, ev = run_payload({**agent_call(tp), "tool_name": "Task"}, home)
            expect("subagents: the Task spelling is capped the same", code == 2 and bool(refused(ev, "running_cap")), f"exit {code}")
            code, ev = run_payload({"tool_name": "Bash", "tool_input": {"command": "echo hi"}, "transcript_path": tp}, home)
            expect("subagents: other tools are not capped", code == 0, f"exit {code} {ev}")
            sub_tp = os.path.join(os.path.dirname(tp), "conv", "subagents", "agent-run0.jsonl")
            code, ev = run_payload(agent_call(sub_tp), home)
            expect("subagents: a subagent's own Agent call counts its siblings", code == 2 and bool(refused(ev, "running_cap")), f"exit {code} {ev}")
            code, ev = run_payload(agent_call(tp), home, {"AMUX_MAX_SUBAGENTS": "6"})
            expect("subagents: AMUX_MAX_SUBAGENTS=6 raises the cap", code == 0, f"exit {code} {ev}")
            code, ev = run_payload(agent_call(conversation(home, "two", running=2)), home, {"AMUX_MAX_SUBAGENTS": "2"})
            expect("subagents: AMUX_MAX_SUBAGENTS=2 lowers the cap", code == 2 and bool(refused(ev, "running_cap")), f"exit {code} {ev}")
            code, ev = run_payload(agent_call(tp), home, {"AMUX_MAX_SUBAGENTS": "0"})
            expect("subagents: AMUX_MAX_SUBAGENTS=0 turns the count cap off", code == 0 and not refused(ev, "running_cap"), f"exit {code} {ev}")
            # A scope change writes sessions/<worker>.env; the guard reads it live,
            # and it wins over the launch-time process env.
            sess_dir = os.path.join(home, "sessions"); os.makedirs(sess_dir, exist_ok=True)
            env_file = os.path.join(sess_dir, "boundary-test.env")
            with open(env_file, "w") as f:
                f.write('# updated: test\nAMUX_MAX_SUBAGENTS="6"\n')
            code, ev = run_payload(agent_call(tp), home)
            expect("subagents: a scoped AMUX_MAX_SUBAGENTS in sessions/<worker>.env applies without a restart", code == 0, f"exit {code} {ev}")
            with open(env_file, "w") as f:
                f.write("AMUX_MAX_SUBAGENTS=2\n")
            code, ev = run_payload(agent_call(tp), home, {"AMUX_MAX_SUBAGENTS": "6"})
            expect("subagents: the scoped value wins over the launch env", code == 2 and bool(refused(ev, "running_cap")), f"exit {code} {ev}")
            os.unlink(env_file)
            code, ev = run_payload(agent_call(None), home)
            un = [e for e in ev if e.get("verdict") == "subagent_cap_allowed_unmeasured"]
            expect("subagents: an unmeasured count (no transcript_path) is allowed and logged measured=false",
                   code == 0 and bool(un) and un[0].get("measured") is False and "count" in (un[0].get("unmeasured") or []), f"exit {code} {ev}")
            code, ev = run_payload(agent_call(os.path.join(home, "projects", "nope.jsonl")), home)
            expect("subagents: a transcript that does not exist is unmeasured, not zero",
                   code == 0 and any(e.get("verdict") == "subagent_cap_allowed_unmeasured" and e.get("measured") is False for e in ev), f"exit {code} {ev}")
            low = json.dumps({"measured": True, "available": True, "limits": [
                {"kind": "session", "percent": 95, "resets_at": "2026-10-19T01:40:00+00:00", "scope": None},
                {"kind": "weekly_scoped", "percent": 100, "scope": {"model": {"display_name": "Fable"}}}]})
            calm = conversation(home, "calm", running=1)
            code, ev = run_payload(agent_call(calm), home, {"AMUX_USAGE_SAMPLE": low})
            hit = refused(ev, "usage_headroom")
            expect("subagents: 5% account headroom under a 10% floor is refused, naming the reset",
                   code == 2 and bool(hit) and hit[0].get("headroom_pct") == 5 and "2026-10-19T01:40" in last_stderr
                   and "5% usage left" in last_stderr, f"exit {code} {ev} {last_stderr}")
            scoped_only = json.dumps({"measured": True, "available": True, "limits": [
                {"kind": "session", "percent": 50, "scope": None},
                {"kind": "weekly_scoped", "percent": 100, "scope": {"model": {"display_name": "Fable"}}}]})
            code, ev = run_payload(agent_call(calm), home, {"AMUX_USAGE_SAMPLE": scoped_only})
            expect("subagents: a model-scoped window does not set account headroom", code == 0, f"exit {code} {ev}")
            code, ev = run_payload(agent_call(calm), home, {"AMUX_USAGE_SAMPLE": json.dumps({"measured": False})})
            un = [e for e in ev if e.get("verdict") == "subagent_cap_allowed_unmeasured"]
            expect("subagents: unmeasured headroom is allowed and says so",
                   code == 0 and bool(un) and un[0].get("unmeasured") == ["headroom"], f"exit {code} {ev}")
            code, ev = run_payload(agent_call(calm), home, {"AMUX_USAGE_SAMPLE": None, "AMUX_URL": "https://127.0.0.1:9"})
            expect("subagents: an unreachable amux server is unmeasured headroom, allowed",
                   code == 0 and any(e.get("verdict") == "subagent_cap_allowed_unmeasured" for e in ev), f"exit {code} {ev}")
            # Priority-aware over-cap allowance and subagent age (2026-10-27, MSG-98201).
            def marked(tp: str, desc: str = "[P1] land the shard fix", prompt: str = "y") -> dict:
                pl = agent_call(tp)
                pl["tool_input"] = {**pl["tool_input"], "description": desc, "prompt": prompt}
                return pl

            def verdict(ev: list[dict], v: str) -> list[dict]:
                return [e for e in ev if e.get("verdict") == v]

            aged = conversation(home, "aged", running=4)
            subs_dir = os.path.join(os.path.dirname(aged), "conv", "subagents")
            three_h = time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(time.time() - 3 * 3600 - 120))
            with open(os.path.join(subs_dir, "agent-run0.jsonl"), "w") as fh:
                fh.write(json.dumps({"type": "user", "message": {"role": "user", "content": "say \"timestamp\":\"2001-01-01T00:00:00Z\""},
                                     "timestamp": three_h}) + "\n")
            with open(os.path.join(subs_dir, "agent-run0.meta.json"), "w") as fh:
                json.dump({"requestShape": "background", "description": "BM25 parity sweep"}, fh)
            code, ev = run_payload(agent_call(aged), home)
            hit = refused(ev, "running_cap")
            ages = {a.get("id"): a.get("age_s") for a in (hit[0].get("running_agents") or [])} if hit else {}
            expect("subagents: an unmarked call at the cap is refused and logs each running agent's age",
                   code == 2 and bool(hit) and 3 * 3600 < (ages.get("run0") or 0) < 4 * 3600
                   and hit[0].get("oldest_age_s") == ages.get("run0") and len(ages) == 4, f"exit {code} {ev}")
            expect("subagents: the refusal names the marker and lists running agents with description and age",
                   "[P1]" in last_stderr and "BM25 parity sweep" in last_stderr and "running 3h0" in last_stderr
                   and "TaskStop" in last_stderr, last_stderr)
            expect("subagents: an agent running for hours logs subagent_long_running for a sweep",
                   bool(verdict(ev, "subagent_long_running")), f"{ev}")
            code, ev = run_payload(marked(aged), home)
            hit = verdict(ev, "subagent_cap_preempt_allowed")
            expect("subagents: a [P1] call at the cap is allowed once, logged with the running count",
                   code == 0 and bool(hit) and hit[0].get("running") == 4 and hit[0].get("limit") == 4
                   and hit[0].get("priority_marker") == "[P1]" and not refused(ev, "running_cap"), f"exit {code} {ev}")
            code, ev = run_payload(marked(aged, desc="parity", prompt="#1 priority: land it"), home)
            expect("subagents: a #1 marker at the start of the prompt counts too",
                   code == 0 and bool(verdict(ev, "subagent_cap_preempt_allowed")), f"exit {code} {ev}")
            code, ev = run_payload(marked(aged, desc="#10 of 12 sweeps"), home)
            expect("subagents: #10 is not the #1 marker", code == 2 and bool(refused(ev, "running_cap")), f"exit {code} {ev}")
            code, ev = run_payload(marked(aged, desc="fix [P1] later"), home)
            expect("subagents: a marker mid-description does not count", code == 2 and bool(refused(ev, "running_cap")), f"exit {code} {ev}")
            over = conversation(home, "over", running=5)
            code, ev = run_payload(marked(over), home)
            hit = refused(ev, "over_cap_bound")
            expect("subagents: a marked call past cap + over_cap_max is refused (cause over_cap_bound)",
                   code == 2 and bool(hit) and hit[0].get("running") == 5 and "at most 5" in last_stderr, f"exit {code} {ev}")
            code, ev = run_payload(marked(conversation(home, "below", running=2)), home)
            expect("subagents: below the cap a marked call logs nothing",
                   code == 0 and not any(str(e.get("verdict", "")).startswith("subagent_cap") for e in ev), f"exit {code} {ev}")
            code, ev = run_payload(marked(aged), home, {"AMUX_USAGE_SAMPLE": low})
            expect("subagents: a marked call at the cap still obeys the usage headroom floor",
                   code == 2 and bool(refused(ev, "usage_headroom")) and not verdict(ev, "subagent_cap_preempt_allowed"), f"exit {code} {ev}")
            no_over = os.path.join(home, "no-over-cap.toml")
            with open(REGISTRY) as src, open(no_over, "w") as fh:
                fh.write(src.read().replace("over_cap_max = 1", "over_cap_max = 0"))
            expect("subagents: test fixture set over_cap_max = 0", "over_cap_max = 0" in open(no_over).read())
            code, ev = run_payload(marked(aged), home, registry=no_over)
            expect("subagents: over_cap_max = 0 turns the allowance off", code == 2 and bool(refused(ev, "over_cap_bound")), f"exit {code} {ev}")
            # Isolated workers as launched: AMUX_SESSION unset, AMUX_ISOLATED_WORKER set.
            iso_env = {"AMUX_SESSION": None, "AMUX_ISOLATED_WORKER": "iso-big"}
            code, ev = run_payload(agent_call(tp), home, iso_env)
            hit = refused(ev, "running_cap")
            expect("subagents: an isolated worker (AMUX_ISOLATED_WORKER, no AMUX_SESSION) is capped",
                   code == 2 and bool(hit) and hit[0].get("session") == "iso-big", f"exit {code} {ev}")
            iso_exempt = os.path.join(home, "iso-exempt.toml")
            with open(REGISTRY) as src, open(iso_exempt, "w") as fh:
                fh.write(src.read().replace("apply_to_isolated = true", "apply_to_isolated = false"))
            code, ev = run_payload(agent_call(tp), home, iso_env, registry=iso_exempt)
            expect("subagents: apply_to_isolated = false lets an isolated worker fan out", code == 0 and not ev, f"exit {code} {ev}")
            code, ev = run_payload(agent_call(tp), home, registry=iso_exempt)
            expect("subagents: apply_to_isolated = false still caps a non-isolated worker", code == 2, f"exit {code} {ev}")

        modal_cases(home, boundaries)
        allow_workers_cases(home, boundaries)
        scheduling_cases(home, boundaries)
        tenant_gate_cases(home, boundaries)
        push_gate_cases(home, boundaries)
        delete_gate_cases(home, boundaries)

        sample = boundaries[0]["deny"][0]["block_examples"][0]
        code, _ = run(sample, home, {"AMUX_SESSION": ""})
        expect("a non-amux session is not refused", code == 0, f"exit {code}")
        with open(os.path.join(home, "sessions", "iso.env"), "w") as fh:
            fh.write("CC_ISOLATED=1\n")
        code, _ = run(sample, home, {"AMUX_SESSION": "iso"})
        expect("an isolated worker is refused (apply_to_isolated defaults on)", code == 2, f"exit {code}")
        # The shape an isolated launch really has: no AMUX_SESSION, identity in AMUX_ISOLATED_WORKER.
        code, _ = run(sample, home, {"AMUX_SESSION": None, "AMUX_ISOLATED_WORKER": "iso-real"})
        expect("an isolated worker as launched (AMUX_ISOLATED_WORKER only) is refused", code == 2, f"exit {code}")
        exempt = os.path.join(home, "exempt.toml")
        with open(REGISTRY) as src, open(exempt, "w") as fh:
            fh.write(src.read().replace("apply_to_isolated = true", "apply_to_isolated = false"))
        code, _ = run(sample, home, {"AMUX_SESSION": "iso"}, registry=exempt)
        expect("apply_to_isolated = false exempts an isolated worker", code == 0, f"exit {code}")
        code, _ = run(sample, home, {"AMUX_SESSION": None, "AMUX_ISOLATED_WORKER": "iso-real"}, registry=exempt)
        expect("apply_to_isolated = false exempts an isolated worker as launched", code == 0, f"exit {code}")
        code, _ = run(sample, home, {"AMUX_SESSION": "boundary-test"}, registry=exempt)
        expect("apply_to_isolated = false still refuses a non-isolated worker", code == 2, f"exit {code}")

        # Owner override: the same id with enabled = false turns it off.
        merged = os.path.join(home, "boundaries.toml")
        with open(merged, "w") as fh:
            fh.write(f'[[boundary]]\nid = "{boundaries[0]["id"]}"\nenabled = false\n')
        env = {"AMUX_BOUNDARIES_FILE": ""}  # use the default path search
        installed = os.path.join(home, "hooks")
        os.makedirs(installed)
        code, _ = run(sample, home, env, registry="")
        expect("an owner override can disable a boundary", code == 0, f"exit {code}")

        code, ev = run("echo hi", home, {"AMUX_BOUNDARIES_FILE": os.path.join(home, "missing.toml")})
        expect("a missing registry fails open and says so", code == 0 and any(e.get("verdict") == "boundary_registry_unloadable" for e in ev), f"exit {code}")

    print(f"{cases - len(failures)} of {cases} cases passed over {n_rules} deny rules in {len(boundaries)} boundaries")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
