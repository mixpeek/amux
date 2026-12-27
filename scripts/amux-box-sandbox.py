#!/usr/bin/env python3
"""Where a step runs: one contract, any provider (docs/design/pipeline-placement.md, "A sandbox, whoever runs it").

A step says what it needs (image, size, time limit). A provider is anything that can do five things with that:

    price(size, gpu)                 USD an hour, or {"measured": False, "why_unmeasured"}
    start(req)                       {"sandbox_id", "image_id"[, "work"]}; req is id, ref, image_id, ttl_s, cpu, memory_mb, gpu, volumes, tags
    run(sid, command, stdin, timeout, log)      (exit code, output, whether it ran out of time)
    save(sid, name)                  its files as an image: {"image_id", "secs"}; only when "save" is in `can`
    drop(image_id)                   a saved image nobody needs, where keeping one costs money
    end(sid)                         gone, and no longer billed

A place is used only once it has passed `prove`: the same questions to every one, asked again when its code changes.

Nothing above this file names a provider. Adding one is a class here and a row in PROVIDERS.

    modal    a Modal sandbox
    docker   a container on any machine with Docker, here or over ssh (AMUX_BOX_DOCKER_HOST=ssh://name)
    gcp      a Google Cloud machine made for this one step, which runs the image and is deleted
    here     this machine, with its own tools and no image: for what only it can do, such as a Mac build

Loaded by amux-box-job.py with B, scripts/amux-box.py. Verdicts: box_place_chosen, box_place_refused.
"""
import base64
import hashlib
import json
import os
import re
import shlex
import shutil
import statistics
import subprocess
import tempfile
import time
from pathlib import Path


def piped(argv, stdin=b"", timeout=600, log=None, env=None, cwd=None):
    try:
        r = subprocess.run(argv, input=stdin, stdout=log or subprocess.PIPE, stderr=subprocess.PIPE, timeout=timeout, env=env, cwd=cwd)
    except subprocess.TimeoutExpired:
        return 124, b"", True
    except OSError as e:   # the tool or the folder is not there
        return 127, str(e).encode(), False
    return r.returncode, (r.stdout or b"") + (b"" if log or r.returncode == 0 else r.stderr or b""), False


class Modal:
    can = {"image", "gpu", "save", "volume"}
    start_guess, free = 20, False

    def __init__(self, B):
        self.B = B

    def price(self, size, gpu=""):
        return self.B.modal_quote(*self.B.MODAL_SIZES[size], gpu)

    def start(self, req):
        return self.B.modal_call(["job-create"], stdin=json.dumps(req), timeout=1800)

    def run(self, sid, command, stdin=b"", timeout=600, log=None):
        return piped(self.B.modal_python() + [self.B.modal_helper(), "exec", sid, "--", command], stdin, timeout, log)

    def save(self, sid, name):
        return self.B.modal_call(["freeze", sid], timeout=1800)

    def end(self, sid):
        self.B.modal_call(["terminate", sid], timeout=180)


class Docker:
    """A container that gets the image, a CPU and memory limit, and nothing of the machine it is on."""
    can = {"image", "save"}
    start_guess, free = 15, True

    def __init__(self, B):
        self.B, self.host = B, B.env("AMUX_BOX_DOCKER_HOST")

    def docker(self, *a):
        return ["docker", *(["-H", self.host] if self.host else []), *a]

    def price(self, size, gpu=""):
        if gpu:
            return {"measured": False, "why_unmeasured": "a Docker place has no GPU"}
        return {"measured": True, "usd_hour": 0.0, "source": "a machine already paid for"}

    def call(self, *a, timeout=1800):
        rc, said, late = piped(self.docker(*a), timeout=timeout)
        if rc != 0 or late:
            raise RuntimeError(f"docker {a[0]} failed: {said.decode(errors='replace').strip()[-300:] or 'no answer in time'}")
        return said.decode().strip()

    def start(self, req):
        if req.get("volumes"):
            raise RuntimeError("a Docker place keeps no volumes; use a saved image")
        ref = req.get("image_id") or req["ref"]
        # Its own time limit: `sleep` ends the container, and --rm removes it, when this process is gone.
        self.call("run", "-d", "--rm", "--name", req["id"], "--user", "0", "--platform", "linux/amd64", f"--cpus={req['cpu']}", f"--memory={req['memory_mb']}m",
                  *[f"--label={k}={v}" for k, v in (req.get("tags") or {}).items() if v],
                  "--entrypoint", "sleep", ref, str(req["ttl_s"]))
        return {"sandbox_id": req["id"], "image_id": ref}

    def run(self, sid, command, stdin=b"", timeout=600, log=None):
        return piped(self.docker("exec", "-i", sid, "bash", "-lc", command), stdin, timeout, log)

    def save(self, sid, name):
        t = time.time()
        tag = f"amux-box/{name}:{int(t)}"
        self.call("commit", sid, tag)
        return {"image_id": tag, "secs": round(time.time() - t, 1)}

    def drop(self, image_id):
        self.call("rmi", image_id, timeout=120)

    def end(self, sid):
        self.call("rm", "-f", sid, timeout=120)


class Gcp:
    """A machine of its own for one step: no address, no service account, and Google deletes it at its time limit."""
    can = {"image", "save"}
    start_guess, free = 80, False
    MACHINE = {"xs": "e2-standard-2", "s": "e2-standard-2", "m": "e2-standard-4", "hm": "e2-highmem-4", "l": "c2d-standard-8", "lm": "c2d-highmem-8", "xl": "c2d-standard-16", "2xl": "c2d-standard-32"}

    def __init__(self, B):
        self.B, self.g, self.line = B, B.Gcloud(), {}
        self.spot = B.env("AMUX_BOX_SPOT", "1") != "0"

    def price(self, size, gpu=""):
        if gpu or not self.g.project:
            return {"measured": False, "why_unmeasured": "no GPU in a one-step box on Google Cloud" if gpu else "AMUX_BOX_PROJECT is not set"}
        return self.B.quote(self.g, self.MACHINE[size], self.spot, 100)

    def ssh(self, sid, command):
        """ssh to the machine over one tunnel that every call shares. `gcloud compute ssh` opens a tunnel for each call: 9 s,
        and now and then one that never answers."""
        if sid not in self.line:
            r = subprocess.run(self.B.remote_argv(self.g, self.at(sid), "true") + ["--dry-run"], capture_output=True, text=True, timeout=120)
            argv = shlex.split(r.stdout.strip().splitlines()[-1]) if r.returncode == 0 and r.stdout.strip() else []
            if not argv or not argv[0].endswith("ssh") or argv[-1] != "true":
                raise RuntimeError(f"gcloud gave no ssh command: {(r.stderr or r.stdout).strip()[-200:]}")
            # gcloud gives its tunnel the account in the environment and not on this line, and the default one is a
            # person's sign-in, which expires daily.
            who = [f"CLOUDSDK_CORE_ACCOUNT={self.g.account}"] if self.g.account else []
            if self.B.env("AMUX_BOX_IMPERSONATE"):
                who.append(f"CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT={self.B.env('AMUX_BOX_IMPERSONATE')}")
            i = next((n for n, a in enumerate(argv) if a in ("-t", "-T")), None)
            self.line[sid] = [a for n, a in enumerate(argv[:-1]) if n != i]
            self.line[sid][1:1] = ["-T", "-o", "ControlMaster=auto", "-o", f"ControlPath={tempfile.gettempdir()}/amux-{hashlib.sha256(sid.encode()).hexdigest()[:10]}",
                                   "-o", "ControlPersist=120", "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=4", "-o", "ConnectTimeout=30"]
            self.line[sid] = ["env", *who, *self.line[sid]]
        return [*self.line[sid], command]

    def at(self, sid):
        return {"id": sid, "zone": self.g.zone, "project": self.g.project, "transport": "iap", "provider": "gcp"}

    def start(self, req):
        if req.get("volumes"):
            raise RuntimeError("a one-step box on Google Cloud keeps no volumes")
        B, sid = self.B, req["id"]
        size = next(k for k, v in B.MODAL_SIZES.items() if v == (req["cpu"], req["memory_mb"]))
        extra = [f"--subnet={B.env('AMUX_BOX_SUBNET')}"] if B.env("AMUX_BOX_SUBNET") else []
        labels = {"owner": B.slug((req.get("tags") or {}).get("owner", ""), 63), "amux-box": sid}
        labels.update({B.slug(k, 63): B.slug(v, 63) for k, _, v in (kv.partition("=") for kv in B.env("AMUX_BOX_LABELS").split(",") if kv)})
        kept = req.get("image_id") or ""   # a disk this provider saved: the image, and the step's own files, are on it
        self.g.run(["compute", "instances", "create", sid, f"--zone={self.g.zone}", f"--machine-type={self.MACHINE[size]}", "--no-address",
                    f"--network={B.env('AMUX_BOX_NETWORK', 'default')}", f"--tags={B.env('AMUX_BOX_TAG', 'amux-box')}", "--no-service-account", "--no-scopes",
                    "--labels=" + ",".join(f"{k}={v}" for k, v in labels.items() if v), "--metadata=enable-oslogin=TRUE,block-project-ssh-keys=TRUE",
                    f"--provisioning-model={'SPOT' if self.spot else 'STANDARD'}", "--instance-termination-action=DELETE", f"--max-run-duration={req['ttl_s']}s",
                    "--boot-disk-size=200GB", "--boot-disk-type=pd-ssd", f"--image={kept or 'projects/cos-cloud/global/images/family/cos-stable'}", "--shielded-secure-boot", *extra])
        why = ""
        for _ in range(24):   # ssh answers a little after the machine does
            rc, said, _late = piped(self.B.remote_argv(self.g, self.at(sid), "true"), timeout=60)   # gcloud's own, which puts the key there
            if rc == 0:
                break
            why = said.decode(errors="replace")[-200:]
            time.sleep(5)
        else:
            self.end(sid)
            raise RuntimeError(f"the machine never answered: {why}")
        # The machine has the time limit, so the container needs none.
        up = "sudo docker start step" if kept else f"sudo docker run -d --name step --user 0 --entrypoint sleep {shlex.quote(req['ref'])} infinity"
        up = f"[ \"$(sudo docker inspect -f '{{{{.State.Running}}}}' step 2>/dev/null)\" = true ] || {up}"
        for n in range(4):   # asked again when the tunnel drops: a container that is up stays the one
            rc, said, late = piped(self.ssh(sid, up), timeout=600)
            if rc == 0 or n == 3:
                break
            time.sleep(5)
        if rc != 0 or late:
            self.end(sid)
            raise RuntimeError(f"the image did not start: {said.decode(errors='replace')[-200:]}")
        return {"sandbox_id": sid, "image_id": kept or req["ref"]}

    def save(self, sid, name):
        """Its disk as an image, with the step's container on it, stopped. The machine goes on afterwards."""
        t = time.time()
        img = f"amux-box-{self.B.slug(name, 40)}-{int(t)}"
        for cmd in ("sudo docker stop -t 5 step", "sync"):
            rc, said, _ = piped(self.ssh(sid, cmd), timeout=180)
            if rc != 0:
                raise RuntimeError(f"the machine could not be put away: {said.decode(errors='replace')[-200:]}")
        self.g.run(["compute", "images", "create", img, f"--source-disk={sid}", f"--source-disk-zone={self.g.zone}", "--force",
                    f"--labels=owner={self.B.slug(self.B.env('AMUX_SESSION'), 63) or 'owner'},amux-box=image"])
        piped(self.ssh(sid, "sudo docker start step"), timeout=120)
        return {"image_id": f"projects/{self.g.project}/global/images/{img}", "secs": round(time.time() - t, 1)}

    def run(self, sid, command, stdin=b"", timeout=600, log=None):
        return piped(self.ssh(sid, f"sudo docker exec -i step bash -lc {shlex.quote(command)}"), stdin, timeout, log)

    def drop(self, image_id):
        self.g.run(["compute", "images", "delete", image_id.rsplit("/", 1)[-1]])

    def end(self, sid):
        if sid in self.line:
            piped([*self.line.pop(sid), "-O", "exit"], timeout=20)
        self.g.run(["compute", "instances", "delete", sid, f"--zone={self.g.zone}"])


class Here:
    """This machine, for what only it can do. It is no wall: the step runs as this user, so amux never picks it by itself.
    It gets a folder of its own and none of our settings in its environment."""
    can = {"macos"} if os.uname().sysname == "Darwin" else set()
    start_guess, free = 1, True
    KEEP = ("PATH", "LANG", "LC_ALL", "USER", "LOGNAME", "SHELL", "TERM", "DEVELOPER_DIR", "SDKROOT")

    def __init__(self, B):
        self.B = B

    def price(self, size, gpu=""):
        return {"measured": True, "usd_hour": 0.0, "source": "this machine"}

    def start(self, req):
        busy = os.getloadavg()[1] / (os.cpu_count() or 1)
        if busy > 2:
            raise RuntimeError(f"this machine is too busy for a step ({busy:.1f} per core); name another place")
        root = Path(tempfile.mkdtemp(prefix=req["id"] + "."))
        (root / "home").mkdir()
        return {"sandbox_id": str(root), "image_id": "", "work": f"{root}/work"}

    def run(self, sid, command, stdin=b"", timeout=600, log=None):
        env = {k: os.environ[k] for k in self.KEEP if k in os.environ}
        env.update(HOME=f"{sid}/home", TMPDIR=sid)
        return piped(["nice", "-n", "10", "bash", "-c", command], stdin, timeout, log, env, sid)

    def end(self, sid):
        root = Path(sid)
        if root.parent != Path(tempfile.gettempdir()) or not root.name.startswith("box-job-"):
            raise RuntimeError(f"{sid} is not a step's folder")
        shutil.rmtree(root)


PROVIDERS = {"modal": Modal, "docker": Docker, "gcp": Gcp, "here": Here}


def enter(B, name):
    """The provider behind a place: one from places.json with its own settings, or a provider's plain name."""
    have = B.places()
    if name in have:
        kind = B.use_place(name)["provider"]
    elif name in PROVIDERS:
        kind = name
        B._PLACE.clear()   # a place looked at before this one keeps its settings to itself
    else:
        raise SystemExit(f"amux box: no place named {name} (places: {', '.join(sorted({*have, *PROVIDERS}))})")
    if kind not in PROVIDERS:
        raise SystemExit(f"amux box: {name} is {kind}, which runs whole boxes and not single steps yet")
    return kind, PROVIDERS[kind](B)


# ── The runner inside ───────────────────────────────────────────────────────
# Every provider starts a step the same way: the command runs on its own inside, writing to a file there, and whoever
# asked reads that file. A connection that drops is made again where it stopped, and the step never knew.

def launch(P, sid, script, work, mark, stdin=b""):
    """Starts `script` inside. An answer an earlier step left there is removed first. What comes on stdin is unlinked before the script's first line runs."""
    f = work + ".run"
    body = base64.b64encode(script.encode()).decode()
    # First what it needs, which may be sent twice, then the start, which may not: a tunnel stalls now and then.
    put = f"umask 077; mkdir -p {f} && rm -f {f}/* {mark} && cat > {f}/in && [ $(wc -c < {f}/in) -eq {len(stdin)} ] && echo {body} | base64 -d > {f}/sh && : > {f}/log"
    go = (f"[ -f {f}/pid ] || {{ nohup bash -c 'exec 3<{f}/in; rm -f {f}/in; exec bash {f}/sh <&3 3<&-' > {f}/log 2>&1 & echo $! > {f}/pid; }}")
    for what, data in ((put, stdin), (go, b"")):
        for n in range(4):
            rc, said, late = P.run(sid, what, stdin=data, timeout=60 + len(data) // 50000)
            if rc == 0:
                break
            time.sleep(min(2 * n, 5))
        else:
            raise RuntimeError("the step did not start: " + (said.decode(errors="replace").strip()[-200:] or "no answer in time"))


def follow(P, sid, work, mark, log, deadline, tries=6):
    """The step's output into `log` until it ends. Returns (ran out of time, times it had to connect again)."""
    f, again, bad = work + ".run", 0, 0
    while True:
        left = deadline - time.time()
        if left <= 0:
            return True, again
        at = log.tell()
        rc, _, late = P.run(sid, f"n={at}; while :; do e=0; [ -f {mark} ] && e=1; s=$(wc -c < {f}/log | tr -d ' '); if [ $s -gt $n ]; then tail -c +$((n+1)) {f}/log | head -c $((s-n)); n=$s; fi; "
                            f"[ $e = 1 ] && exit 0; kill -0 $(cat {f}/pid) 2>/dev/null || {{ [ -f {mark} ] || exit 9; }}; sleep 1; done", timeout=left, log=log)
        log.flush()
        log.seek(0, 2)
        if late:
            return True, again
        if rc in (0, 9):   # it ended, or it is gone and left no answer
            return False, again
        bad = 1 if log.tell() > at else bad + 1
        if bad > tries:
            raise RuntimeError(f"the machine stopped answering ({bad} tries)")
        again += 1
        time.sleep(min(2 ** bad, 20))


# ── The checks every place passes ───────────────────────────────────────────

def code_of(P):
    """A name for the code a place runs on: its class, and the two functions every place shares."""
    parts = re.split(r"\n(?=(?:class|def) )", Path(__file__).read_text())
    mine = [x for x in parts if re.match(rf"(class {type(P).__name__}\b|def (piped|launch|follow)\b)", x)]
    return hashlib.sha256("\n".join(mine).encode()).hexdigest()[:12]


def proofs(B):
    try:
        return json.loads((B.box_dir() / "proved.json").read_text())
    except (OSError, ValueError):
        return {}


def proved(B, name, P):
    """Whether this place passed with the code that would run now."""
    return (proofs(B).get(name) or {}).get("code") == code_of(P)


def prove(B, name, img, image_id, size="s"):
    """The same questions to every place, asked of a real machine. Returns [(what, ok, more)]."""
    _kind, P = enter(B, name)
    q, out, ids = P.price(size), [], []
    say = lambda what, ok, more="": out.append((what, bool(ok), str(more)[:200]))
    say("it has a price", q.get("measured"), q.get("why_unmeasured", ""))
    cpu, mem = B.MODAL_SIZES[size]
    req = lambda **k: {"id": f"box-job-prove-{os.urandom(3).hex()}", "ref": img, "ttl_s": 900, "cpu": cpu, "memory_mb": mem, "gpu": "", "volumes": [], "tags": {"owner": B.env("AMUX_SESSION"), "stage": "prove"}, **k}

    def step(sid, work, script, stdin=b""):
        with tempfile.NamedTemporaryFile() as log:
            launch(P, sid, f"mkdir -p {work}; cd {work}\n( {script}\n)\necho $? > {work}.exit", work, f"{work}.exit", stdin)
            late, _n = follow(P, sid, work, f"{work}.exit", log, time.time() + 300)
            log.seek(0)
            return P.run(sid, f"cat {work}.exit")[1].decode().strip(), log.read(), late
    try:
        t = time.time()
        v = P.start(req(**({"image_id": image_id} if image_id else {})))
        sid, work = v["sandbox_id"], v.get("work") or "/work"
        ids.append(sid)
        say("it starts", True, f"{time.time() - t:.0f} s")
        code, said, _ = step(sid, work, "echo one; echo two >&2; exit 7")
        say("a step's exit code and both outputs come back", code == "7" and b"one" in said and b"two" in said, (code, said))
        blob = os.urandom(1 << 20)
        code, said, _ = step(sid, work, "cksum", blob)
        want = subprocess.run(["cksum"], input=blob, capture_output=True).stdout
        say("a megabyte sent in arrives whole", said.split()[:2] == want.split()[:2], said)
        code, said, _ = step(sid, work, "env")
        mine = [k for k in os.environ if k.startswith(("AMUX_", "ANTHROPIC_", "OPENAI_", "GH_", "GITHUB_", "MODAL_TOKEN"))]
        say("none of our settings are inside", not any(l.split(b"=")[0].decode() in mine for l in said.splitlines() if b"=" in l))
        launch(P, sid, f"for i in 1 2 3 4 5 6; do echo tick $i; sleep 1; done; echo 0 > {work}.exit", work, f"{work}.exit")
        with tempfile.NamedTemporaryFile() as log:
            cut = P.run(sid, f"tail -f {work}.run/log", timeout=3, log=log)   # a reader that goes away
            log.seek(0, 2)
            log.truncate(0), log.seek(0)
            follow(P, sid, work, f"{work}.exit", log, time.time() + 60)
            log.seek(0)
            say("a step outlives a lost connection, and all it said is there", cut[2] and log.read().count(b"tick") == 6)
        if "save" in P.can:
            step(sid, work, f"echo kept > {work}/note")
            saved = P.save(sid, "prove")
            P.end(ids.pop())
            v = P.start(req(image_id=saved["image_id"]))
            ids.append(v["sandbox_id"])
            back = step(v["sandbox_id"], work, f"cat {work}/note")[1].strip() == b"kept"
            if hasattr(P, "drop"):
                P.drop(saved["image_id"])
            say("it can be put away and taken up again", back, f"saved in {saved['secs']} s")
        sid = ids.pop()
        P.end(sid)
        say("once ended it runs nothing", P.run(sid, "echo alive", timeout=60)[1].strip() != b"alive")
    except (RuntimeError, OSError, subprocess.SubprocessError) as e:
        say("it did what it was asked", False, e)
    finally:
        for sid in ids:
            try:
                P.end(sid)
            except Exception as e:  # noqa: BLE001 - said, and its own time limit still ends it
                say("it is ended", False, e)
    have = proofs(B)
    if all(ok for _, ok, _ in out):
        have[name] = {"code": code_of(P), "at": int(time.time()), "checks": len(out)}
    else:
        have.pop(name, None)
    (B.box_dir() / "proved.json").write_text(json.dumps(have, indent=1))
    return out


def sort_of(stage):
    """What kind of step it is: `run-01ab.tests.2`, a pipeline's second try at `tests`, is `tests`."""
    m = re.fullmatch(r"run-[^.]+\.([^.]+)\.\d+", stage or "")
    return m[1] if m else stage


def history(B, stage, days=30):
    """What this stage took before: {(place, size): ([start seconds], [run seconds])}, from the receipts."""
    out, since = {}, time.time() - days * 86400
    try:
        lines = (B.box_dir() / "receipts.jsonl").read_text().splitlines()
    except OSError:
        return out
    for l in lines[-4000:]:
        try:
            r = json.loads(l)
        except ValueError:
            continue
        j = r.get("job") or {}
        if r.get("ended", 0) < since or j.get("answer") not in ("pass", "fail") or not j.get("size") or j.get("run_s") is None:
            continue
        s = out.setdefault((j.get("place") or "modal", j["size"]), ([], []))
        if j.get("start_s") is not None:
            s[0].append(j["start_s"])
        if stage and sort_of(j.get("stage")) == sort_of(stage):
            s[1].append(j["run_s"])
    return out


def choose(B, stage, needs, sizes, owner, within_s=0, only=None):
    """(place, size, rows). The cheapest allowed way that ends within `within_s`, else the one that ends first. Computed
    from what this stage took before; no model is asked. A worker or group bound to a place goes there and nowhere else."""
    bound = B.bound_place(owner)
    allowed = [bound] if bound else [p.strip() for p in (B.env("AMUX_BOX_PLACES_ALLOWED") or "modal").split(",") if p.strip()]
    if only is not None:   # an image that was saved in one place, or a place that was named
        allowed = [p for p in only if not bound or p == bound]
    past, rows = history(B, stage), []
    ran = [x for _s, r in past.values() for x in r]
    for name in allowed:
        try:
            _kind, P = enter(B, name)
        except SystemExit as e:
            rows.append({"place": name, "size": "", "why_not": str(e)})
            continue
        lacks = needs - P.can
        why = ("amux never picks this machine by itself" if name == "here" and not bound else "it has no " + ", ".join(sorted(lacks)) if lacks
               else "" if proved(B, name, P) else f"it has not passed the checks every place passes: amux box prove {name}")
        if why:
            rows.append({"place": name, "size": "", "why_not": why})
            continue
        for size in sizes:
            q = P.price(size)
            if not q.get("measured"):
                rows.append({"place": name, "size": size, "why_not": q.get("why_unmeasured", "its price is unknown")})
                continue
            starts, runs = past.get((name, size), ([], []))
            start = statistics.median(starts) if starts else P.start_guess
            run = statistics.median(runs) if runs else statistics.median(ran) if ran else 600
            rows.append({"place": name, "size": size, "start_s": round(start), "run_s": round(run), "usd": round((start + run) / 3600 * q["usd_hour"], 4), "tried": len(runs)})
    fit = [r for r in rows if "why_not" not in r]
    if not fit:
        B.say(f"WARN verdict=box_place_refused stage={stage or '-'} n_considered={len(rows)}")
        raise SystemExit("amux box: nowhere to run this: " + "; ".join(f"{r['place']}: {r['why_not']}" for r in rows))
    ends = lambda r: r["start_s"] + r["run_s"]
    soon = [r for r in fit if within_s and ends(r) <= within_s]
    best = min(soon, key=lambda r: (r["usd"], ends(r))) if soon else min(fit, key=lambda r: (ends(r), r["usd"])) if within_s else min(fit, key=lambda r: (r["usd"], ends(r)))
    B.say(f"verdict=box_place_chosen stage={stage or '-'} place={best['place']} size={best['size']} ends_in_s={ends(best)} usd={best['usd']} tried={best['tried']} "
          f"n_considered={len(rows)} rule={'bound' if bound else 'cheapest_in_time' if soon else 'soonest' if within_s else 'cheapest'}")
    return best["place"], best["size"], rows
