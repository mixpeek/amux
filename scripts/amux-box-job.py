#!/usr/bin/env python3
"""One job on a bare machine, and the images jobs run in (docs/design/pipeline-placement.md, "One job, one answer").

    amux box image connect ghcr.io/mixpeek/amux-land-runner[:TAG] [--name land]   add an image, pinned to its digest
    amux box image ls | preload NAME | rm NAME
    amux box job --image land [--dir REPO] [--ref COMMIT] [--size l] [--ttl 40m] [--out PATH]... [--dest DIR]
                 [--volume NAME:/PATH[:rw]] [--env K=V] [--put PATH[:FOLDER]]... [--stage NAME]
                 [--save-image NAME] -- COMMAND      the machine's files after a pass, kept as an image. Only of a commit on main
    amux box runner --image land-warm [--count N] [--idle 300]     machines that each take one waiting land check, then end

The machine gets the commit, the image and the command. It gets no key, sign-in, setting or worker of ours, and no
address. The answer is `pass`, `fail` or `unmeasured`: a machine that never started, died or ran out of time answers
`unmeasured`, which is neither. Exit codes: 0 pass, 1 fail, 4 unmeasured, 3 refused by a limit.

Loaded by scripts/amux-box.py, which it is handed as B: prices, the day's limit, records and receipts are the ones
every box uses. Verdicts: box_job_started, box_job_done, box_image_connected, box_image_preloaded.
"""
import argparse
import hashlib
import io
import json
import os
import re
import secrets
import shlex
import signal
import subprocess
import sys
import tarfile
import time
import urllib.error
import urllib.request
from pathlib import Path

EXIT = {"pass": 0, "fail": 1, "unmeasured": 4}
WORK = "/work"
MARK = "/tmp/.amux-job-exit"
ACCEPT = ", ".join(("application/vnd.oci.image.index.v1+json", "application/vnd.docker.distribution.manifest.list.v2+json",
                    "application/vnd.docker.distribution.manifest.v2+json", "application/vnd.oci.image.manifest.v1+json"))
# A name that reads like a credential never goes to a job in plain sight.
SECRETISH = re.compile(r"(TOKEN|SECRET|PASSWORD|PASSWD|CREDENTIAL|PRIVATE|API_?KEY|(^|_)KEY$|COOKIE|AUTH)", re.I)


# ── Images ──────────────────────────────────────────────────────────────────

def images_file(B) -> Path:
    return B.box_dir() / "images.json"


def images(B) -> dict:
    try:
        return json.loads(images_file(B).read_text())
    except FileNotFoundError:
        return {}
    except ValueError as e:
        raise SystemExit(f"amux box image: {images_file(B)} is unreadable: {e}")


def save_images(B, d):
    p = images_file(B)
    p.parent.mkdir(parents=True, exist_ok=True)
    tmp = p.with_suffix(f".{os.getpid()}.tmp")
    tmp.write_text(json.dumps(d, indent=1))
    os.replace(tmp, p)


def split_ref(ref: str):
    """host, repository, tag, digest of an image reference. A name with no host is Docker Hub's."""
    rest, _, digest = ref.partition("@")
    head, _, tail = rest.partition("/")
    if tail and ("." in head or ":" in head or head == "localhost"):
        host, path = head, tail
    else:
        host, path = "registry-1.docker.io", rest if "/" in rest else "library/" + rest
    name, colon, tag = path.rpartition(":")
    if not colon:
        name, tag = path, "" if digest else "latest"
    if not re.fullmatch(r"[a-z0-9][a-z0-9._/-]*", name) or (digest and not re.fullmatch(r"sha256:[0-9a-f]{64}", digest)):
        raise SystemExit(f"amux box image: {ref!r} is not an image reference (ghcr.io/org/name:tag, or name@sha256:...)")
    return host, name, tag, digest


def registry(host, name, what, fetch=urllib.request.urlopen):
    """One read of a public registry, signing in the way it asks for. Returns the body and its headers."""
    url, headers = f"https://{host}/v2/{name}/{what}", {"Accept": ACCEPT}
    for tried in (False, True):
        try:
            with fetch(urllib.request.Request(url, headers=headers), timeout=20) as r:
                return json.load(r), r.headers
        except urllib.error.HTTPError as e:
            ask = dict(re.findall(r'(\w+)="([^"]*)"', e.headers.get("WWW-Authenticate", "") or ""))
            if e.code != 401 or tried or not ask.get("realm", "").startswith("https://"):
                raise SystemExit(f"amux box image: {host}/{name}: the registry answered {e.code}"
                                 + (" (private images are not supported yet)" if e.code in (401, 403) else ""))
            q = f"{ask['realm']}?service={ask.get('service', '')}&scope=repository:{name}:pull"
            try:
                with fetch(urllib.request.Request(q), timeout=20) as r:
                    t = json.load(r)
            except urllib.error.HTTPError as e2:
                raise SystemExit(f"amux box image: {host}/{name}: sign-in refused ({e2.code}); private images are not supported yet")
            headers["Authorization"] = "Bearer " + (t.get("token") or t.get("access_token") or "")
    raise AssertionError("unreachable")


def look_up(ref: str, fetch=urllib.request.urlopen) -> dict:
    """What a reference is now: its digest and size, for linux/amd64, the machines boxes are."""
    host, name, tag, digest = split_ref(ref)
    m, h = registry(host, name, f"manifests/{digest or tag}", fetch)
    top = digest or h.get("Docker-Content-Digest", "")
    if m.get("manifests"):
        pick = next((x for x in m["manifests"] if (x.get("platform") or {}).get("architecture") == "amd64"
                     and (x.get("platform") or {}).get("os") == "linux"), None)
        if not pick:
            raise SystemExit(f"amux box image: {ref} has no linux/amd64 version")
        m, _ = registry(host, name, f"manifests/{pick['digest']}", fetch)
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", top):
        raise SystemExit(f"amux box image: {host} gave no digest for {ref}, so it cannot be pinned")
    shown = "docker.io" if host == "registry-1.docker.io" else host
    return {"ref": f"{shown}/{name}", "tag": tag, "digest": top, "bytes": sum(x.get("size", 0) for x in m.get("layers") or [])}


def keep_image(B, name, parent, sha, sid, run_s):
    """A finished machine as an image, so that the next one starts where this one ended. It lives in the place that
    made it; a registry holds only its parent. The caller has checked that `sha` is on main: a land reads what is in here."""
    got = B.modal_call(["freeze", sid], timeout=1800)
    digest = "sha256:" + hashlib.sha256(got["image_id"].encode()).hexdigest()
    have, now = images(B), int(time.time())
    have[name] = {"ref": f"modal/{name}", "tag": "", "digest": digest, "bytes": 0, "made_from": parent, "commit": sha,
                  "versions": [{"digest": digest, "commit": sha, "at": now, "by": B.env("AMUX_SESSION") or "owner"}] + (have.get(name) or {}).get("versions", [])[:9],
                  "places": {"modal": {"image_id": got["image_id"], "digest": digest, "at": now, "secs": got["secs"]}}}
    save_images(B, have)
    B.say(f"verdict=box_image_saved name={name} commit={sha[:12]} built_s={run_s} freeze_s={got['secs']} image={got['image_id']}")


def pinned(img) -> str:
    return f"{img['ref']}@{img['digest']}"


def cmd_image(a, B):
    have = images(B)
    if a.what == "connect":
        got = look_up(a.ref)
        name = a.name or got["ref"].rsplit("/", 1)[-1]
        if not re.fullmatch(r"[a-z0-9][a-z0-9._-]{0,62}", name):
            raise SystemExit("amux box image: a name is lowercase letters, digits, dots and dashes")
        old = have.get(name)
        if old and old["ref"] != got["ref"]:
            raise SystemExit(f"amux box image: {name} is already {old['ref']}; pick another --name, or rm it first")
        if old and old["digest"] == got["digest"]:
            B.say(f"verdict=box_image_connected name={name} digest={got['digest'][:19]} changed=no")
            return 0
        # An earlier version stays listed: a run that used it still says what it was.
        got["versions"] = [{"digest": got["digest"], "at": int(time.time()), "by": B.env("AMUX_SESSION") or "owner"}] + (old or {}).get("versions", [])
        got["places"] = {}
        have[name] = got
        save_images(B, have)
        B.say(f"verdict=box_image_connected name={name} digest={got['digest'][:19]} mb={got['bytes'] // 10**6} changed={'yes' if old else 'new'}")
        return 0
    if a.what == "ls":
        if a.json:
            print(json.dumps({"measured": True, "n_considered": len(have), "images": have}))
        for n, i in sorted(have.items()) if not a.json else ():
            B.say(f"{n:24} {i['ref']}@{i['digest'][:19]}  {i['bytes'] // 10**6} MB  ready in: {', '.join(i['places']) or 'nowhere yet'}")
        if not have and not a.json:
            B.say("no images yet: amux box image connect ghcr.io/ORG/NAME")
        return 0
    if a.name not in have:
        raise SystemExit(f"amux box image: no image named {a.name} (images: {', '.join(sorted(have)) or 'none'})")
    if a.what == "rm":
        del have[a.name]
        save_images(B, have)
        B.say(f"verdict=box_image_removed name={a.name}")
        return 0
    got = B.modal_call(["job-image"], stdin=json.dumps({"ref": pinned(have[a.name])}), timeout=1800)
    have = images(B)   # another process may have changed the list while this one waited
    have[a.name]["places"]["modal"] = {"image_id": got["image_id"], "digest": have[a.name]["digest"], "at": int(time.time()), "secs": got["secs"]}
    save_images(B, have)
    B.say(f"verdict=box_image_preloaded name={a.name} place=modal secs={got['secs']} image={got['image_id']}")
    return 0


# ── Jobs ────────────────────────────────────────────────────────────────────

def git(repo, *args):
    return subprocess.run(["git", "-C", repo, *args], capture_output=True)


def commit_of(repo: str, ref: str) -> str:
    r = git(repo, "rev-parse", "--verify", ref + "^{commit}")
    if r.returncode != 0:
        raise SystemExit(f"amux box job: {ref} is not a commit in {repo}")
    return r.stdout.decode().strip()


def public_url(repo: str) -> str:
    """The repository's address when anyone may read it on GitHub, else "". The machine then fetches what is already
    there by itself: this repository is 346 MB as a tar, which took minutes to send and seconds to fetch."""
    m = re.search(r"github\.com[:/]([\w.-]+/[\w.-]+?)(?:\.git)?/?$", git(repo, "remote", "get-url", "origin").stdout.decode().strip())
    if not m:
        return ""
    try:
        with urllib.request.urlopen(f"https://github.com/{m[1]}.git/info/refs?service=git-upload-pack", timeout=15) as r:
            return f"https://github.com/{m[1]}.git" if r.status == 200 else ""
    except (urllib.error.URLError, OSError):
        return ""


def source(repo: str, sha: str):
    """How the exact commit gets there: (command, its stdin). Never the working tree: a job answers for a commit."""
    tree = git(repo, "rev-parse", sha + "^{tree}").stdout.decode().strip()
    base = git(repo, "merge-base", sha, "origin/main").stdout.decode().strip()
    url = public_url(repo) if base else ""
    if url:
        patch = git(repo, "diff", "--binary", "--full-index", base, sha)
        if patch.returncode == 0:
            # The tree is compared, so what ran is the commit named or nothing ran.
            return (f"set -e; mkdir -p {WORK}; cd {WORK}; cat > /tmp/change.patch; git init -q .; git fetch -q --depth=1 {url} {base}; "
                    f"git checkout -q FETCH_HEAD; [ ! -s /tmp/change.patch ] || git apply --index --whitespace=nowarn /tmp/change.patch; "
                    f"test \"$(git write-tree)\" = {tree}"), patch.stdout
    tar = git(repo, "archive", "--format=tar", sha)
    if tar.returncode != 0:
        raise SystemExit(f"amux box job: git archive failed: {tar.stderr.decode(errors='replace')[-300:]}")
    return f"mkdir -p {WORK} && tar -xf - -C {WORK}", tar.stdout


def packed(B, puts: list) -> bytes:
    """Local folders and files to send beside the commit, as one tar. Never a link, and never a file that looks like a credential."""
    out, left = io.BytesIO(), []
    with tarfile.open(fileobj=out, mode="w") as t:
        for p in puts:
            src, _, dest = p.partition(":")
            root = Path(src).expanduser().resolve()
            if not root.exists() or dest.startswith("/") or ".." in Path(dest).parts:
                raise SystemExit(f"amux box job: --put {p!r}: PATH, or PATH:FOLDER under the work folder")
            files = [root] if root.is_file() else sorted(f for f in root.rglob("*") if f.is_file() and not f.is_symlink() and "__pycache__" not in f.parts)
            for f in files:
                rel = f.name if root.is_file() else str(f.relative_to(root))
                if re.search(r"\.env(\.|$)", rel) or B.file_secret_reason(rel, f.read_bytes()):
                    left.append(rel)
                    continue
                t.add(f, arcname=str(Path(dest or root.name) / rel) if not root.is_file() or dest else rel, recursive=False)
    if left:
        B.say(f"verdict=box_job_put_left_out n={len(left)} files={','.join(left[:5])}")
    return out.getvalue()


def script(command: list, env: dict) -> str:
    """The command, with its exit code left where a second look can find it: a machine that dies leaves none."""
    line = command[0] if len(command) == 1 else shlex.join(command)
    exports = "".join(f"export {k}={shlex.quote(v)}\n" for k, v in env.items())
    return f"mkdir -p {WORK} && cd {WORK} && rm -f {MARK}\n{exports}( {line}\n) 2>&1\nrc=$?\necho $rc > {MARK}\nexit $rc"


def verdict(mark: bytes, mark_rc: int, timed_out: bool):
    """pass or fail only from the code the command itself left on the machine."""
    text = mark.decode(errors="replace").strip()
    if timed_out:
        return "unmeasured", "it ran out of time"
    if mark_rc != 0 or not re.fullmatch(r"\d{1,3}", text):
        return "unmeasured", "the machine ended before the command did"
    return ("pass", "") if text == "0" else ("fail", f"exit {text}")


def unpack(data: bytes, dest: Path) -> int:
    """Files a job made. Its tar is a stranger's: plain files and folders under dest, and nothing else."""
    n, root = 0, dest.resolve()
    with tarfile.open(fileobj=io.BytesIO(data)) as t:
        for m in t:
            target = (root / m.name).resolve()
            if not (m.isfile() or m.isdir()) or not target.is_relative_to(root):
                continue
            if m.isdir():
                target.mkdir(parents=True, exist_ok=True)
                continue
            target.parent.mkdir(parents=True, exist_ok=True)
            with t.extractfile(m) as src, open(target, "wb") as f:
                while chunk := src.read(1 << 20):
                    f.write(chunk)
            n += 1
    return n


def on_job(B, sid, command, stdin=b"", timeout=600, log=None):
    """Run on the machine. Returns (exit code, output, whether it ran out of time)."""
    argv = B.modal_python() + [B.modal_helper(), "exec", sid, "--", command]
    try:
        r = subprocess.run(argv, input=stdin, stdout=log or subprocess.PIPE, stderr=subprocess.PIPE, timeout=timeout)
    except subprocess.TimeoutExpired:
        return 124, b"", True
    return r.returncode, r.stdout or b"", False


def cmd_job(a, B, stdin=b""):
    if not a.command:
        raise SystemExit("amux box job: say what to run after --")
    env = dict(kv.partition("=")[::2] for kv in a.env)
    for k in env:
        if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", k) or SECRETISH.search(k):
            raise SystemExit(f"amux box job: --env {k} is refused: a job carries no credential")
    have = images(B)
    img = have.get(a.image)
    if not img:
        raise SystemExit(f"amux box job: no image named {a.image}: amux box image connect REF --name {a.image}")
    owner = B.slug(a.owner or B.env("AMUX_SESSION"), 50)
    if owner == "unknown":
        raise SystemExit("amux box job: no owner (run it from a worker, or pass --owner)")
    if a.size not in B.MODAL_SIZES:
        raise SystemExit(f"amux box job: --size is one of {', '.join(B.MODAL_SIZES)}")
    vols = []
    for v in a.volume:
        name, path, mode = (v.split(":") + [""])[:3]
        if not re.fullmatch(r"[a-zA-Z0-9._-]{1,60}", name) or not path.startswith("/") or path in ("/", WORK) or mode not in ("", "ro", "rw"):
            raise SystemExit(f"amux box job: --volume {v!r}: NAME:/PATH, or NAME:/PATH:rw to let it write")
        vols.append({"name": name, "path": path, "write": mode == "rw"})
    sha = commit_of(a.dir, a.ref) if a.dir else ""
    if a.save_image:
        if not re.fullmatch(r"[a-z0-9][a-z0-9._-]{0,62}", a.save_image) or a.save_image == a.image:
            raise SystemExit("amux box job: --save-image takes a new name: lowercase letters, digits, dots and dashes")
        if (have.get(a.save_image) or {}).get("ref", "modal/").split("/")[0] != "modal":
            raise SystemExit(f"amux box job: {a.save_image} is an image from a registry; pick another name")
        # What is kept here is run by every land that starts from it, so only main may write it.
        if not sha or a.put or git(a.dir, "merge-base", "--is-ancestor", sha, "origin/main").returncode != 0:
            raise SystemExit("amux box job: --save-image needs --dir and a --ref that is on origin/main, with nothing sent beside it")
    ttl, (cpu, mem) = B.parse_ttl(a.ttl), B.MODAL_SIZES[a.size]
    q = B.modal_quote(cpu, mem, a.gpu)
    if a.dry_run:
        B.say(json.dumps({"dry_run": True, "image": pinned(img), "commit": sha, "cpu": cpu, "memory_mb": mem, "ttl_s": ttl, "quote": q, "volumes": vols}))
        return 0
    if not B.day_limit_ok(owner, q, ttl, "modal"):
        return 3
    # Being told to stop still ends the machine: a caller's time limit left one running until its own (2026-12-26).
    def stop(sig, _frame):
        raise RuntimeError(f"it was told to stop (signal {sig})")
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, stop)
    t0 = time.time()
    jid = f"box-job-{B.slug(owner, 24)}-{secrets.token_hex(3)}"
    st = {"id": jid, "owner": owner, "goal": f"job: {a.stage or a.command[0][:60]}", "check": "", "cwd": os.getcwd(), "provider": "modal",
          "transport": "modal", "machine": f"modal {cpu} CPU / {mem // 1024} GiB" + (f" / {a.gpu}" if a.gpu else ""), "spot": False, "ttl_s": ttl,
          "created": int(t0), "expires": int(t0) + ttl, "grants": [], "quote": q, "state": "creating", "bare": True, "project": "", "zone": "modal",
          "account": "", "job": {"stage": a.stage, "image": a.image, "digest": img["digest"], "commit": sha}}
    B.save(st)
    logs = B.box_dir() / "job-logs"
    logs.mkdir(parents=True, exist_ok=True)
    log = Path(a.log) if a.log else logs / f"{jid}.log"
    answer, why, start_s, run_s, files, sid = "unmeasured", "", None, None, 0, ""
    try:
        warm = (img["places"].get("modal") or {})
        req = {"id": jid, "ref": pinned(img), "ttl_s": ttl, "cpu": cpu, "memory_mb": mem, "gpu": a.gpu, "volumes": vols,
               "tags": {"amux-box": jid, "owner": owner, "stage": a.stage}}
        if warm.get("digest") == img["digest"]:
            req["image_id"] = warm["image_id"]
        v = B.modal_call(["job-create"], stdin=json.dumps(req), timeout=1800)
        sid = v["sandbox_id"]
        st.update({"sandbox_id": sid, "image_id": v["image_id"], "state": "running"})
        B.save(st)
        if sha:
            put, data = source(a.dir, sha)
            rc, said, _ = on_job(B, sid, f"( {put} ) 2>&1", stdin=data)
            if rc != 0:
                raise RuntimeError("the commit did not arrive whole: " + said.decode(errors="replace").strip()[-200:])
        if a.put:
            rc, said, _ = on_job(B, sid, f"mkdir -p {WORK} && tar -xf - -C {WORK} 2>&1", stdin=packed(B, a.put))
            if rc != 0:
                raise RuntimeError("the files sent beside it did not arrive whole: " + said.decode(errors="replace").strip()[-200:])
        start_s = round(time.time() - t0, 1)
        B.say(f"verdict=box_job_started id={jid} stage={a.stage or '-'} image={a.image}@{img['digest'][7:19]} commit={sha[:12] or '-'} start_s={start_s} log={log}")
        t1 = time.time()
        with open(log, "wb") as f:
            _, _, late = on_job(B, sid, script(a.command, env), stdin=stdin, timeout=max(60, st["expires"] - int(time.time())), log=f)
        run_s = round(time.time() - t1, 1)
        rc, mark, _ = on_job(B, sid, f"cat {MARK}", timeout=120) if not late else (1, b"", True)
        answer, why = verdict(mark, rc, late)
        if a.save_image and answer == "pass":
            keep_image(B, a.save_image, pinned(img), sha, sid, run_s)
        if a.out and answer != "unmeasured":
            rc, data, _ = on_job(B, sid, f"cd {WORK} && tar -cf - {' '.join(shlex.quote(o) for o in a.out)}", timeout=900)
            if rc == 0:
                files = unpack(data, Path(a.dest or "."))
            elif answer == "pass":
                answer, why = "unmeasured", "it passed, and what it made did not come back"
    except (RuntimeError, subprocess.SubprocessError, OSError, tarfile.TarError, KeyboardInterrupt) as e:
        answer, why = "unmeasured", str(e)[-300:]
    finally:
        cleanup = []
        if sid:
            try:
                B.modal_call(["terminate", sid], timeout=180)
            except (RuntimeError, subprocess.SubprocessError) as e:
                cleanup.append(str(e)[-200:])   # its own time limit still ends it
        end = time.time()
        hours = (end - t0) / 3600
        usd = round(hours * q["usd_hour"], 4) if q.get("measured") and sid else 0.0 if not sid else None
        receipt = {"id": jid, "owner": owner, "goal": st["goal"], "why": answer, "machine": st["machine"], "spot": False, "hours": round(hours, 3), "usd": usd,
                   "usd_hour": q.get("usd_hour") if sid else 0.0, "price_source": q.get("source", ""), "measured": bool(q.get("measured")), "started": int(t0), "ended": int(end),
                   "cleanup_errors": cleanup, "grants": [], "host": "bare", "job": {**st["job"], "answer": answer, "why": why, "start_s": start_s, "run_s": run_s}}
        with open(B.box_dir() / "receipts.jsonl", "a") as f:
            f.write(json.dumps(receipt) + "\n")
        st.update({"state": "ended", "receipt": receipt})
        B.save(st)
    result = {"answer": answer, "why": why, "id": jid, "stage": a.stage, "image": pinned(img), "commit": sha, "start_s": start_s, "run_s": run_s, "usd": usd, "files": files, "log": str(log)}
    B.say(f"verdict=box_job_done id={jid} answer={answer} start_s={start_s} run_s={run_s} usd={usd} why={why or '-'}")
    print(json.dumps(result))
    return EXIT[answer]


# ── Runners ─────────────────────────────────────────────────────────────────

RUNNER_LABEL = "amux-land"
# One job, then the end. Nothing taken within the idle time also ends it. The registration works once, comes on stdin,
# and is gone from the machine before a job starts. The image's own hook refuses every job but a dispatched land.yml.
RUNNER = """set -u
read -r reg
export ACTIONS_RUNNER_INPUT_JITCONFIG="$reg" HOME=/home/runner RUSTUP_HOME=/home/runner/.rustup CARGO_HOME=/home/runner/.cargo
grep -q land_runner_job_refused "${ACTIONS_RUNNER_HOOK_JOB_STARTED:?no guard}" || { echo verdict=box_runner_no_guard; exit 3; }
chown runner /home/runner /home/runner/land-state 2>/dev/null
setpriv --reuid=runner --regid=runner --init-groups bash -c 'cd /home/runner && exec ./run.sh' > /tmp/runner.log 2>&1 &
p=$!; unset ACTIONS_RUNNER_INPUT_JITCONFIG reg
for i in $(seq 1 IDLE_S); do
  grep -q "Running job:" /tmp/runner.log && break
  kill -0 $p 2>/dev/null || break
  sleep 1
done
if ! grep -q "Running job:" /tmp/runner.log; then kill $p 2>/dev/null; tail -5 /tmp/runner.log; echo verdict=box_runner_idle; exit 0; fi
echo "verdict=box_runner_took_job waited_s=$i"
wait $p; rc=$?; tail -5 /tmp/runner.log; exit $rc"""


def registration(name, slug):
    """GitHub's one-time registration for one runner, asked with the owner's sign-in as scripts/land-runner/provision.py does."""
    env = {k: v for k, v in os.environ.items() if k not in ("GH_TOKEN", "GITHUB_TOKEN")}
    r = subprocess.run(["gh", "api", "-X", "POST", f"repos/{slug}/actions/runners/generate-jitconfig", "-f", f"name={name}", "-F", "runner_group_id=1",
                        "-f", f"labels[]={RUNNER_LABEL}", "-f", "work_folder=_work", "--jq", ".encoded_jit_config"], capture_output=True, text=True, timeout=60, env=env)
    if r.returncode != 0 or not r.stdout.strip():
        raise SystemExit(f"amux box runner: GitHub gave no registration: {(r.stderr or r.stdout).strip()[-200:]}")
    return r.stdout.strip()


def cmd_runner(a, B):
    if a.count > 1:   # each is a process of its own, so one that dies takes no other with it
        me = [sys.executable, str(Path(B.__file__).resolve()), "runner", "--image", a.image, "--size", a.size, "--ttl", a.ttl, "--idle", str(a.idle)]
        kids = [subprocess.Popen(me) for _ in range(min(a.count, 8))]
        return max(k.wait() for k in kids)
    name = f"amux-box-{secrets.token_hex(4)}"
    img = images(B).get(a.image)
    if not img:
        raise SystemExit(f"amux box runner: no image named {a.image}")
    reg = registration(name, "mixpeek/amux")
    job = argparse.Namespace(image=a.image, dir="", ref="", size=a.size, gpu="", ttl=a.ttl, stage="land-runner", owner="", log="", dest="", out=[],
                             volume=[], env=[], put=[], dry_run=False, save_image="", command=[RUNNER.replace("IDLE_S", str(max(30, min(a.idle, 1800))))])
    return cmd_job(job, B, stdin=(reg + "\n").encode())


def main(argv, B):
    p = argparse.ArgumentParser(prog="amux box", description=__doc__.split("\n\n")[0])
    sub = p.add_subparsers(dest="cmd", required=True)
    i = sub.add_parser("image").add_subparsers(dest="what", required=True)
    c = i.add_parser("connect")
    c.add_argument("ref")
    c.add_argument("--name", default="")
    i.add_parser("ls").add_argument("--json", action="store_true")
    for w in ("preload", "rm"):
        i.add_parser(w).add_argument("name")
    j = sub.add_parser("job")
    j.add_argument("--image", required=True)
    j.add_argument("--dir", default="", help="a git repository; the job gets --ref of it, never the working tree")
    j.add_argument("--ref", default="HEAD")
    j.add_argument("--size", default="m")
    j.add_argument("--gpu", default="")
    j.add_argument("--ttl", default="30m")
    j.add_argument("--stage", default="")
    j.add_argument("--owner", default="")
    j.add_argument("--log", default="")
    j.add_argument("--dest", default="", help="where --out files land here")
    for f in ("--out", "--volume", "--env", "--put"):
        j.add_argument(f, action="append", default=[])
    j.add_argument("--dry-run", action="store_true")
    j.add_argument("--save-image", default="", help="keep the machine's files after a pass, as an image of this name")
    r = sub.add_parser("runner")
    r.add_argument("--image", required=True)
    r.add_argument("--count", type=int, default=1)
    r.add_argument("--size", default="l")
    r.add_argument("--ttl", default="60m")
    r.add_argument("--idle", type=int, default=300, metavar="SECONDS", help="end when no check came in this long")
    cut = argv.index("--") if "--" in argv else len(argv)
    a = p.parse_args(argv[:cut])
    a.command = argv[cut + 1:]
    return {"image": cmd_image, "job": cmd_job, "runner": cmd_runner}[a.cmd](a, B)
