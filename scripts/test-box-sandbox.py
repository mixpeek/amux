#!/usr/bin/env python3
"""Every provider keeps one contract, and a step goes to the cheapest allowed place that ends in time (scripts/amux-box-sandbox.py).

Docker and Google Cloud are stand-ins that record what they are asked; `here` runs for real in a scratch folder.
"""
import contextlib, importlib.util, io, json, os, sys, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
tmp = Path(tempfile.mkdtemp(prefix="box-sandbox-"))
os.environ.update(AMUX_BOX_DIR=str(tmp / "boxes"), AMUX_BOX_SCOPE="0", AMUX_SESSION="lane-a", AMUX_BOX_FLEET_USD_DAY_MAX="50", AMUX_HOME=str(tmp / "home"), COPYFILE_DISABLE="1")
for k in ("AMUX_BOX_PLACE", "AMUX_BOX_PLACES_ALLOWED", "AMUX_BOX_MODAL_RATES", "AMUX_BOX_CAP_CHECK", "AMUX_BOX_DOCKER_HOST"):
    os.environ.pop(k, None)
(tmp / "home/sessions").mkdir(parents=True), (tmp / "boxes").mkdir()


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    m = importlib.util.module_from_spec(spec)
    sys.modules[name] = m
    spec.loader.exec_module(m)
    return m


B = load("amux_box", "amux-box.py")
J, S = B.helper("job"), B.helper("sandbox")
n = 0


def ok(what, cond, more=""):
    global n
    n += 1
    if not cond:
        print(f"FAIL {what} {more}", file=sys.__stderr__)
        sys.exit(1)


def cli(*a):
    out = io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
        try:
            rc = J.main(list(a), B)
        except SystemExit as e:
            return str(e), out.getvalue()
    return rc, out.getvalue()


# ── the contract ──
for name, P in S.PROVIDERS.items():
    ok(f"{name} can price, start, run and end", all(callable(getattr(P, f, None)) for f in ("price", "start", "run", "end")))
    ok(f"{name} says it can save only when it can", ("save" in P.can) == hasattr(P, "save"), P.can)
layer = (HERE / "amux-box-job.py").read_text()
ok("nothing above the contract runs a provider by name", not any(x in layer for x in ("job-create", '"terminate"', '"freeze"', "gcloud", "docker exec")))

# ── here: this machine, for real ──
S.os.getloadavg = lambda: (0, 0, 0)
D = "sha256:" + "a" * 64
J.save_images(B, {"img": {"ref": "ghcr.io/o/n", "tag": "main", "digest": D, "bytes": 1, "versions": [], "places": {}}})
ok("a place that has not passed the checks is not used", "amux box prove here" in str(cli("job", "--image", "img", "--place", "here", "--", "true")[0]))
rows = S.prove(B, "here", "img", "")
ok("this machine passes them, for real", all(r[1] for r in rows) and len(rows) >= 7, rows)
src, S.code_of = S.code_of, lambda P: "changed"
ok("and must again when its code changes", "amux box prove here" in str(cli("job", "--image", "img", "--place", "here", "--", "true")[0]))
S.code_of = src


class Broken(S.Here):
    def run(self, sid, command, stdin=b"", timeout=600, log=None):
        return super().run(sid, command, stdin[:1000], timeout, log)   # loses most of what it is sent


S.PROVIDERS["here"] = Broken
ok("a provider that loses input fails them, and is not used", [r[0] for r in S.prove(B, "here", "img", "") if not r[1]] == ["a megabyte sent in arrives whole"] and "here" not in S.proofs(B))
S.PROVIDERS["here"] = S.Here
S.prove(B, "here", "img", "")
os.environ["SECRET_OF_OURS"] = "x"

# a connection that drops twice in the middle of a step
P, drops, plain = S.Here(B), [0], S.piped


def flaky(argv, stdin=b"", timeout=600, log=None, env=None, cwd=None):
    if log is not None and drops[0] < 2:
        drops[0] += 1
        plain(argv, stdin, 1.5, log, env, cwd)
        return 255, b"connection reset", False
    return plain(argv, stdin, timeout, log, env, cwd)


sid = P.start({"id": "box-job-drop"})["sandbox_id"]
S.piped, S.time.sleep = flaky, lambda s, z=time.sleep: z(min(s, 0.2))
with open(tmp / "drop.log", "wb") as f:
    S.launch(P, sid, f"for i in 1 2 3 4 5; do echo line $i; command sleep 1; done; echo 0 > {sid}/work.exit", sid + "/work", sid + "/work.exit")
    late, again = S.follow(P, sid, sid + "/work", sid + "/work.exit", f, time.time() + 40)
ok("a dropped connection is made again, and no line is lost or said twice", (late, again) == (False, 2) and (tmp / "drop.log").read_text() == "".join(f"line {i}\n" for i in range(1, 6)), (again, (tmp / "drop.log").read_text()))
S.piped = plain
P.end(sid)
rc, out = cli("job", "--image", "img", "--place", "here", "--log", str(tmp / "l"), "--", 'echo "home=$HOME secret=${SECRET_OF_OURS:-none}"; pwd; exit 3')
r = json.loads(out.strip().splitlines()[-1])
said = (tmp / "l").read_text()
ok("a step on this machine answers like any other", rc == 1 and r["why"] == "exit 3" and r["usd"] == 0 and r["place"] == "here", (rc, r))
ok("it gets a home and a folder of its own, and none of our settings", "secret=none" in said and str(Path.home()) + "\n" not in said and "box-job-" in said, said)
ok("the folder is gone afterwards", not any(Path(tempfile.gettempdir()).glob(r["id"] + ".*")))
S.os.getloadavg = lambda: (999, 9999, 999)
rc, out = cli("job", "--image", "img", "--place", "here", "--", "true")
ok("a busy machine takes no step, and says so", rc == 4 and "too busy" in out, out)
try:
    S.Here(B).end(str(Path.home()))
    ok("end refuses a folder that is not a step's", False)
except RuntimeError:
    ok("end refuses a folder that is not a step's", Path.home().exists())

# ── docker, here or on another machine ──
asked = []


def piped(argv, stdin=b"", timeout=600, log=None, env=None, cwd=None):
    asked.append(argv)
    said = b"0" if argv[-1].startswith("cat ") else b"ok"
    if log:
        log.write(said)
    return 0, said, False


real, S.piped, S.proved = S.piped, piped, lambda *_: True
(tmp / "boxes/places.json").write_text(json.dumps({"rack": {"provider": "docker", "settings": {"AMUX_BOX_DOCKER_HOST": "ssh://rack"}}, "shop": {"provider": "aws", "settings": {k: "x" for k in B.NEEDS["aws"]}}}))
rc, out = cli("job", "--image", "img", "--place", "rack", "--size", "l", "--", "true")
ok("a named Docker machine runs it", rc == 0 and all(a[:3] == ["docker", "-H", "ssh://rack"] for a in asked), asked[:2])
run = next(a for a in asked if "run" in a)
ok("by digest, with the limits asked for, removed when it ends, and nothing of the machine mounted", f"ghcr.io/o/n@{D}" in run and "--cpus=8" in run and "--memory=32768m" in run and "--rm" in run
   and not any(a in ("-v", "--volume", "--mount", "--privileged") or a.startswith("--volume=") for a in run), run)
ok("it is ended", asked[-1][3:5] == ["rm", "-f"], asked[-1])
ok("a place that only runs whole boxes says so", "whole boxes" in str(cli("job", "--image", "img", "--place", "shop", "--", "true")[0]))
ok("a place nobody made is named", "no place named nowhere" in str(cli("job", "--image", "img", "--place", "nowhere", "--", "true")[0]))
S.piped = real
B._PLACE.clear()

# ── choosing ──
now = int(time.time())


def ran(place, size, start, run, stage="rust", answer="pass"):
    return json.dumps({"ended": now - 60, "started": now - 99, "usd": 0, "job": {"stage": stage, "place": place, "size": size, "answer": answer, "start_s": start, "run_s": run}})


(tmp / "boxes/receipts.jsonl").write_text("\n".join([ran("modal", "m", 10, 1200), ran("modal", "l", 10, 600), ran("modal", "xl", 10, 500), ran("modal", "xl", 10, 5, answer="unmeasured"), "not json"]) + "\n")
with contextlib.redirect_stdout(io.StringIO()):
    pick = lambda **k: S.choose(B, "rust", {"image"}, k.pop("sizes", ["m", "l", "xl"]), k.pop("owner", "lane-a"), **k)
    ok("with no hurry, the cheapest", pick()[1] == "m", pick())
    ok("the cheapest that ends in time", pick(within_s=700)[1] == "l", pick(within_s=700))
    ok("nothing ends in time: the soonest", pick(within_s=60)[1] == "xl")
    ok("another run's same stage teaches this one", S.choose(B, "run-9.rust.1", {"image"}, ["m", "l", "xl"], "lane-a", 700)[1] == "l")
    ok("a run that never answered teaches nothing", next(r for r in pick()[2] if r["size"] == "xl")["run_s"] == 500)
    os.environ["AMUX_BOX_PLACES_ALLOWED"] = "modal,rack,here"
    p, _, rows = pick()
    ok("a machine already paid for is cheapest", p == "rack", rows)
    ok("this machine is never picked by itself", any(r["place"] == "here" and "never" in r["why_not"] for r in rows))
    ok("what a step needs rules places out", S.choose(B, "rust", {"image", "gpu"}, ["m"], "lane-a")[0] == "modal")
    (tmp / "home/sessions/client.env").write_text('AMUX_BOX_PLACE="rack"\n')
    ok("a worker bound to a place goes there and nowhere else", pick(owner="client", within_s=1)[0] == "rack" and len({r["place"] for r in pick(owner="client")[2]}) == 1)
ok("not even when another is named", "runs in rack" in str(cli("job", "--image", "img", "--owner", "client", "--place", "modal", "--", "true")[0]))
rc, out = cli("job", "--image", "img", "--place", "auto", "--size", "m,l", "--stage", "rust", "--explain", "--", "true")
ok("--explain says every way and runs nothing", rc == 0 and len(json.loads(out.strip().splitlines()[-1])["ways"]) >= 4, out)
have = J.images(B)
have["kept"] = {**have["img"], "ref": "modal/kept", "made_from": "ghcr.io/o/n@" + D, "places": {"modal": {"image_id": "im-9", "digest": D}}}
J.save_images(B, have)
ok("an image saved in one place runs there", json.loads(cli("job", "--image", "kept", "--place", "auto", "--explain", "--", "true")[1].strip().splitlines()[-1])["place"] == "modal")
ok("and is refused elsewhere, with what to use instead", "use ghcr.io/o/n there" in str(cli("job", "--image", "kept", "--place", "rack", "--", "true")[0]))
print(f"PASS {n} checks (one contract, four providers; the cheapest allowed place that ends in time)")
