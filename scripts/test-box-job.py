#!/usr/bin/env python3
"""A job on a bare machine answers pass, fail or unmeasured, and an image is pinned (scripts/amux-box-job.py).

Modal is a stand-in here: job-create, exec and terminate run on this machine in a scratch folder.
"""
import contextlib, importlib.util, io, json, os, signal, subprocess, sys, tarfile, tempfile, urllib.error
from email.message import Message
from pathlib import Path

HERE = Path(__file__).resolve().parent
tmp = Path(tempfile.mkdtemp(prefix="box-job-"))
os.environ.update(AMUX_BOX_DIR=str(tmp / "boxes"), AMUX_BOX_SCOPE="0", AMUX_SESSION="lane-a", AMUX_BOX_FLEET_USD_DAY_MAX="50",
                  COPYFILE_DISABLE="1")   # macOS tar adds a file of its own beside each one
for k in ("AMUX_BOX_PLACE", "AMUX_BOX_MODAL_RATES", "AMUX_BOX_CAP_CHECK"):
    os.environ.pop(k, None)


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    m = importlib.util.module_from_spec(spec)
    sys.modules[name] = m
    spec.loader.exec_module(m)
    return m


B, J = load("amux_box", "amux-box.py"), load("amux_box_job", "amux-box-job.py")
n = 0


def ok(what, cond, more=""):
    global n
    n += 1
    if not cond:
        print(f"FAIL {what} {more}")
        sys.exit(1)


def refused(f, *a):
    try:
        with contextlib.redirect_stdout(io.StringIO()):
            f(*a)
    except SystemExit as e:
        return str(e)
    return ""


# ── images ──
D1, D2, D3 = ("sha256:" + c * 64 for c in "abc")
ok("a name with no host is Docker Hub's", J.split_ref("python:3.13") == ("registry-1.docker.io", "library/python", "3.13", ""))
ok("a digest needs no tag", J.split_ref(f"ghcr.io/o/n@{D1}") == ("ghcr.io", "o/n", "", D1))
ok("a registry with a port keeps it", J.split_ref("localhost:5000/n")[0:3] == ("localhost:5000", "n", "latest"))
for bad in ("ghcr.io/o/n@sha256:short", "ghcr.io/O/../n", "ghcr.io/o/n;rm"):
    ok(f"{bad} is refused", "not an image reference" in refused(J.split_ref, bad))


class Reply(io.BytesIO):
    def __init__(self, body, headers=None):
        super().__init__(json.dumps(body).encode())
        self.headers = headers or {}


def reg(platforms, top=D1, private=False, seen=None):
    def fetch(req, timeout=0):
        url = req.full_url
        if seen is not None:
            seen.append(url)
        if "token" in url:
            if private:
                raise urllib.error.HTTPError(url, 403, "no", Message(), None)
            return Reply({"token": "t"})
        if not req.headers.get("Authorization"):
            h = Message()
            h["WWW-Authenticate"] = 'Bearer realm="https://ghcr.io/token",service="ghcr.io"'
            raise urllib.error.HTTPError(url, 401, "sign in", h, None)
        if url.endswith(D3):
            return Reply({"layers": [{"size": 7}, {"size": 5}]})
        return Reply({"manifests": [{"digest": D3, "platform": {"os": "linux", "architecture": a}} for a in platforms]}, {"Docker-Content-Digest": top})
    return fetch


got = J.look_up("ghcr.io/o/n:main", reg(["arm64", "amd64"]))
ok("an image is pinned to the digest its tag has now, with its size", got == {"ref": "ghcr.io/o/n", "tag": "main", "digest": D1, "bytes": 12}, got)
ok("one with no linux/amd64 version is refused", "no linux/amd64" in refused(J.look_up, "ghcr.io/o/n", reg(["arm64"])))
ok("a private one says so", "private images are not supported yet" in refused(J.look_up, "ghcr.io/o/n", reg(["amd64"], private=True)))

digest = [D1]
J.look_up = lambda ref: {"ref": ref.split(":")[0], "tag": "main", "digest": digest[0], "bytes": 12}


def cli(*argv):
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        rc = J.main(list(argv), B)
    return rc, out.getvalue()


calls, world = [], {}


def modal(args, stdin="", timeout=0):
    calls.append((args[0], json.loads(stdin) if stdin else args[1:]))
    if world.get("fail") == args[0]:
        raise RuntimeError("no capacity")
    return {"job-image": {"image_id": "im-1", "secs": 3}, "job-create": {"sandbox_id": "sb-1", "image_id": "im-1"},
            "freeze": {"image_id": "im-frozen", "secs": 9}}.get(args[0], {})


B.modal_call = modal
B.helper("sandbox").proved = lambda *_: True   # scripts/test-box-sandbox.py proves places
B.modal_python = lambda: ["bash", str(tmp / "exec.sh")]
B.modal_helper = lambda: "helper"
J.WORK, J.MARK = str(tmp / "machine"), str(tmp / "mark")
(tmp / "exec.sh").write_text('shift 4; [ -f "$0.dead" ] && case "$1" in cat*) exit 1;; esac; exec bash -c "$1"\n')
J.public_url = lambda repo: ""

cli("image", "connect", "ghcr.io/o/n:main", "--name", "img")
cli("image", "preload", "img")
ok("a preloaded image says where it is ready", "ready in: modal" in cli("image", "ls")[1])
digest[0] = D2
cli("image", "connect", "ghcr.io/o/n:main", "--name", "img")
now = J.images(B)["img"]
ok("a moved tag is a new version, the old one still listed and nothing called warm", [v["digest"] for v in now["versions"]] == [D2, D1] and now["places"] == {})
ok("a name cannot be taken over by another image", "already" in refused(J.main, ["image", "connect", "ghcr.io/x/y", "--name", "img"], B))

# ── jobs ──
repo = tmp / "repo"
repo.mkdir()
g = lambda *a: subprocess.run(["git", "-C", str(repo), "-c", "user.name=t", "-c", "user.email=t@t", *a], check=True, capture_output=True)
g("init", "-q")
(repo / "f").write_text("committed")
g("add", "."), g("commit", "-qm", "one")
(repo / "f").write_text("a draft nobody committed")


def job(cmd, *extra):
    calls.clear()
    subprocess.run(["rm", "-rf", J.WORK])
    rc, out = cli("job", "--image", "img", "--dir", str(repo), "--dest", str(tmp / "got"), *extra, "--", cmd)
    return rc, json.loads(out.strip().splitlines()[-1]), out


rc, r, out = job("cat f; mkdir -p o; echo made > o/x", "--out", "o", "--stage", "check")
ok("a job that passes exits 0", (rc, r["answer"]) == (0, "pass"), out)
ok("it ran the commit, never the draft in the folder", Path(r["log"]).read_text().strip() == "committed")
ok("what it made came back", (tmp / "got" / "o" / "x").read_text() == "made\n" and r["files"] == 1, (r, os.listdir(tmp / "got")))
sent = dict(calls)["job-create"]
ok("the machine is asked for by digest and is sent nothing of ours", sent["ref"].endswith(D2) and set(sent) == {"id", "ref", "ttl_s", "cpu", "memory_mb", "gpu", "volumes", "tags"}, sent)
ok("the machine is ended", ("terminate", ["sb-1"]) in calls)
last = json.loads((tmp / "boxes" / "receipts.jsonl").read_text().splitlines()[-1])
ok("the receipt has the stage, digest, commit and price", last["job"]["stage"] == "check" and last["job"]["digest"] == D2 and last["job"]["commit"] == r["commit"] and last["measured"], last)
ok("an ended job is not a running box", json.loads((tmp / "boxes" / f"{r['id']}.json").read_text())["state"] == "ended")

side = tmp / "side"
side.mkdir()
(side / "a.txt").write_text("beside"), (side / "server.env").write_text("X=1"), (side / "link").symlink_to("/etc/passwd")
rc, r, out = job("cat extra/a.txt; ls -a extra", "--put", f"{side}:extra")
seen = Path(r["log"]).read_text()
ok("files can be sent beside the commit, without a link or a file that looks like a credential", rc == 0 and "beside" in seen and "server.env" not in seen and "link" not in seen, (seen, out))
ok("and only into the work folder", "--put" in refused(J.main, ["job", "--image", "img", "--put", f"{side}:../up", "--", "true"], B))
ok("a job that fails exits 1 and says its code", job("exit 7")[:1] == (1,) and job("exit 7")[1]["why"] == "exit 7")
(tmp / "exec.sh.dead").write_text("")
rc, r, _ = job("true")
ok("a machine that died is unmeasured, never a pass", (rc, r["answer"]) == (4, "unmeasured"))
(tmp / "exec.sh.dead").unlink()
world["fail"] = "job-create"
rc, r, _ = job("true")
ok("one that never started is unmeasured and cost nothing", (rc, r["answer"], r["usd"]) == (4, "unmeasured", 0.0), r)
world.clear()
ok("a pass whose files did not come back is unmeasured", job("true", "--out", "nothing-here")[1]["answer"] == "unmeasured")
rc, r, _ = job(f"kill -TERM {os.getpid()}; sleep 1")
ok("told to stop, it still ends its machine", r["answer"] == "unmeasured" and ("terminate", ["sb-1"]) in calls, r)
signal.signal(signal.SIGTERM, signal.SIG_DFL)

# ── a machine kept as an image, and machines that take one land check ──
git_main = lambda *x: subprocess.run(["git", "-C", str(repo), *x], check=True, capture_output=True, text=True).stdout.strip()
main_was = subprocess.run(["git", "-C", str(repo), "rev-parse", "-q", "--verify", "origin/main"], capture_output=True, text=True).stdout.strip()
git_main("update-ref", "refs/remotes/origin/main", "HEAD")
rc, r, _ = job("true", "--save-image", "warm")
kept = J.images(B).get("warm") or {}
ok("a pass on main is kept as an image, with the commit it holds", rc == 0 and kept.get("commit") == r["commit"] and kept["places"]["modal"]["image_id"] == "im-frozen", kept)
ok("frozen before the machine ends", [c[0] for c in calls][-2:] == ["freeze", "terminate"], calls[-3:])
calls.clear()
job("exit 1", "--save-image", "warm2")
ok("a failure is never kept", "warm2" not in J.images(B) and "freeze" not in dict(calls))
git_main("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "not on main")
ok("a commit that is not on main is never kept: every land would run what it left", "origin/main" in refused(J.main, ["job", "--image", "img", "--dir", str(repo), "--save-image", "warm", "--", "true"], B))
git_main("reset", "-q", "--hard", "HEAD^")
ok("nor with files sent beside it", "--save-image" in refused(J.main, ["job", "--image", "img", "--dir", str(repo), "--put", str(side), "--save-image", "warm", "--", "true"], B))
ok("nor over an image from a registry", "registry" in refused(J.main, ["job", "--image", "warm", "--dir", str(repo), "--save-image", "img", "--", "true"], B))
if main_was:
    git_main("update-ref", "refs/remotes/origin/main", main_was)

# a workspace: put away between stages, taken up by the next, one worker's own
rc, r, _ = job("echo stage-one > note", "--workspace", "w1", "--size", "s")
ws = J.images(B).get("ws-w1") or {}
ok("a stage's files are put away when it ends", rc == 0 and ws.get("workspace_of") == "lane-a", ws)
calls.clear()
rc, r, _ = job("true", "--workspace", "w1")
ok("the next stage starts from them, and sends no commit again", dict(calls)["job-create"].get("image_id") == "im-frozen" and r["commit"] == "", (calls, r))
ok("nobody else may", "belongs to lane-a" in refused(J.main, ["job", "--image", "img", "--owner", "lane-b", "--workspace", "w1", "--", "true"], B)
   and "unfinished work" in refused(J.main, ["job", "--image", "ws-w1", "--owner", "lane-b", "--", "true"], B))
ok("and it never becomes an image others start from", "unfinished work" in refused(J.main, ["job", "--image", "ws-w1", "--dir", str(repo), "--save-image", "warm3", "--", "true"], B))

# an image is named by what went into it, and the nearest one is where a step starts
(repo / "Cargo.lock").write_text("v1"), g("add", "."), g("commit", "-qm", "lock")
k1 = J.contents_key(str(repo), "HEAD", "p")
c1 = git_main("rev-parse", "HEAD")
(repo / "f").write_text("other"), g("add", "."), g("commit", "-qm", "code")
ok("a change to the code keeps the key", J.contents_key(str(repo), "HEAD", "p") == k1 and J.contents_key(str(repo), "HEAD", "q") != k1)
c2 = git_main("rev-parse", "HEAD")
(repo / "Cargo.lock").write_text("v2"), g("add", "."), g("commit", "-qm", "lock 2")
k2 = J.contents_key(str(repo), "HEAD", "p")
ok("a change to its dependencies is another image", k2 != k1)
v = lambda c, k, i: {"commit": c, "key": k, "image_id": i}
have = {"made_from": "p", "versions": [v(c1, k1, "old"), v(c2, k1, "near"), {"commit": c2}]}
ok("the nearest with the same tools is used", J.closest(have, str(repo), c2)["image_id"] == "near")
have["versions"].append(v(git_main("rev-parse", "HEAD"), k2, "tools"))
ok("the same tools outrank fewer files", J.closest(have, str(repo), "HEAD")["image_id"] == "tools")

# the line: as many machines as wait for one, never more than the money allows, and an honest count
import time
os.environ["AMUX_HOME"] = str(tmp / "ahome")
line = J.the_line(B)
(line / "one").mkdir(parents=True)
for i, d in enumerate([{"pid": os.getpid()}, {"pid": os.getpid()}, {"pid": os.getpid(), "claimed": 1}, {"pid": 2 ** 22 + 1}]):
    (line / "one" / f"{i}").write_text(json.dumps({"at": time.time() - 600, **d}))
ok("a check that was taken, or whose land is gone, waits for nobody", len(J.waiting(line)) == 2)
began, plain = [], subprocess.Popen
J.subprocess.Popen = lambda argv, **k: began.append(argv)
look = lambda *x: (began.clear(), cli("pool", *x), len(began))[2]
ok("no pool on this machine: no count is written", J.count_runners(B, line) is None and not (line / "runners").exists())
(line / "runners").write_text("2")
ok("one for each that waits", look() == 2)
ok("never more than asked for", look("--max", "1") == 1)
ok("never past the day's money", look("--usd-day", "0.9") == 1 and look("--usd-day", "0") == 0)
ok("a dry run starts nothing", look("--dry-run") == 0)
J.subprocess.Popen = plain
rec = lambda s, pid: B.save({"id": f"box-job-r-{s}{pid}", "owner": "x", "goal": "", "machine": "", "ttl_s": 99, "zone": "", "project": "", "spot": False, "quote": {}, "provider": "modal", "state": s, "pid": pid, "created": 1, "expires": time.time() + 99, "job": {"stage": "land-runner"}})
rec("running", os.getpid()), rec("running", 2 ** 22 + 1), rec("creating", os.getpid())
ok("the count is the standing machines and ours that are up", J.count_runners(B, line) == (2, 3) and (line / "runners").read_text() == "3\n")
ok("asked again it does not grow", J.count_runners(B, line) == (2, 3))
(line / "runners").write_text("4")
ok("a number somebody wrote is the new standing number", J.count_runners(B, line) == (4, 5))
for f in (tmp / "boxes").glob("box-job-r-*.json"):
    f.unlink()
ok("a machine that ended is no longer counted", J.count_runners(B, line) == (4, 4))

got = {}
J.registration = lambda name, slug: got.update(name=name, slug=slug) or "ONE-TIME-REG"
real, J.cmd_job = J.cmd_job, lambda a, B, stdin=b"", started=None, again=None: got.update(a=a, stdin=stdin, again=again) or 0
J.main(["runner", "--image", "warm", "--idle", "120"], B)
J.cmd_job = real
ok("a runner's registration goes in on stdin and nowhere else", got["stdin"] == b"ONE-TIME-REG\n" and "ONE-TIME" not in json.dumps(vars(got["a"])), got)
J.cmd_job = lambda a, B, stdin=b"", started=None, again=None: got.update(again=again) or 0
J.main(["runner", "--image", "warm", "--jobs", "2"], B)
J.cmd_job = real
ok("a machine that took one takes the next while some wait, and no more than it may", (got["again"](b"box_runner_took_job box_runner_done"), got["again"](b"box_runner_took_job box_runner_done")) == (b"ONE-TIME-REG\n", b""))
J.cmd_job = lambda a, B, stdin=b"", started=None, again=None: got.update(again=again) or 0
J.main(["runner", "--image", "warm", "--jobs", "5"], B)
J.cmd_job = real
ok("one that waited for nothing ends", got["again"](b"box_runner_done box_runner_idle") == b"")
ok("it ends when no check comes, and never runs without the guard", "seq 1 120" in got["a"].command[0] and "land_runner_job_refused" in got["a"].command[0])
ok("its script is a script", subprocess.run(["bash", "-n"], input=got["a"].command[0], text=True).returncode == 0)

for k in ("OPENAI_API_KEY", "GH_TOKEN", "DB_PASSWORD"):
    ok(f"{k} is refused", "carries no credential" in refused(J.main, ["job", "--image", "img", "--env", f"{k}=x", "--", "true"], B))
ok("a volume may not cover the work folder", "--volume" in refused(J.main, ["job", "--image", "img", "--volume", f"v:{J.WORK}", "--", "true"], B))
os.environ["AMUX_BOX_FLEET_USD_DAY_MAX"] = "0.01"
calls.clear()
ok("over the day's limit nothing is started", cli("job", "--image", "img", "--", "true")[0] == 3 and not calls)

evil = io.BytesIO()
with tarfile.open(fileobj=evil, mode="w") as t:
    for name, kind in (("../out", tarfile.REGTYPE), ("/abs", tarfile.REGTYPE), ("link", tarfile.SYMTYPE), ("fine", tarfile.REGTYPE)):
        i = tarfile.TarInfo(name)
        i.type, i.linkname = kind, "/etc/passwd"
        t.addfile(i, io.BytesIO(b""))
ok("files from a machine cannot leave their folder", J.unpack(evil.getvalue(), tmp / "u") == 1 and [p.name for p in (tmp / "u").iterdir()] == ["fine"] and not (tmp / "out").exists())
print(f"PASS {n} checks (jobs on a bare machine: the commit, the answer, the end, the price; images pinned)")
