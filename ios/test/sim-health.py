#!/usr/bin/env python3
"""Apple Health from the iPhone simulator to a plain file on this Mac (owner,
2026-12-17, MSG-155286: "pull anything from my health data, my Apple Health
data, into Amux as just, like, a local file").

    ios/test/sim-health.py --server <amux-server binary> [--device <udid>] [--shots <folder>]

Turns Apple Health on in the app, allows everything on iOS's own sheet
(HealthAccessUITests), seeds made-up samples into the simulator's Health, syncs to
a throwaway server, and reads them back two ways: the API, as a worker, and the
files in <AMUX_HOME>/health/ with a plain open().
"""
import argparse, csv, json, os, stat, sys, time
from simlib import BUNDLE, Checks, Server, Sim, scratch, sh, wait

ap = argparse.ArgumentParser()
ap.add_argument("--server", default=os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs"))
ap.add_argument("--device", default=os.environ.get("AMUX_SIM_DEVICE", ""))
ap.add_argument("--derived", default="")
ap.add_argument("--shots", default="")
ap.add_argument("--no-build", action="store_true")
args = ap.parse_args()
check, home = Checks(), scratch("sim-health")
server, sim = Server(args.server, home), Sim(home, args.device, args.derived)


def health(action, secs=60, **more):
    """One command to the app's test hook (SimTestHarness.pollHealth)."""
    d = os.path.join(sim.container("data"), "Documents", "simtest")
    os.makedirs(d, exist_ok=True)
    out = os.path.join(d, "health-out.json")
    if os.path.exists(out):
        os.remove(out)
    with open(os.path.join(d, "health.json.tmp"), "w") as f:
        json.dump(dict(action=action, **more), f)
    os.replace(os.path.join(d, "health.json.tmp"), os.path.join(d, "health.json"))
    if not wait(lambda: os.path.exists(out), secs, 0.3):
        return {"error": "no answer from the app"}
    time.sleep(0.2)
    return json.load(open(out))


def rows(name):
    p = os.path.join(home, "health", name)
    return list(csv.DictReader(open(p))) if os.path.exists(p) else []


try:
    sim.build_and_install(not args.no_build)
    assert server.up(), "the server did not start: " + server.log
    sim.use_server(server.url)
    ok, why, out = sim.ui("HealthAccessUITests/testAllowEverything", "allow", args.shots, HEALTH_E2E="1")
    check("the app asks for Apple Health and iOS's sheet allows it", ok, why)
    sh("xcrun", "simctl", "launch", sim.dev, BUNDLE)
    on = wait(lambda: health("enable").get("status", {}).get("enabled"), 60)
    check("Apple Health is on in the app", on, health("status"))
    seeded = health("seed", steps=[1200, 300])
    check("made-up samples are in the simulator's Health", len(seeded.get("seeded", [])) == 7, seeded)
    st = {}
    for _ in range(12):
        st = health("sync", 120).get("status", {})
        if st.get("uploaded", 0) >= 7 and not st.get("pending"):
            break
        time.sleep(3)
    check("the app read and uploaded them", st.get("uploaded", 0) >= 7 and not st.get("error"), st)

    code, v = server.call("/api/healthkit/types", headers={"X-Amux-Session": "gainz"})
    got = {t["short"]: t["n"] for t in v.get("types", [])}
    want = {"StepCount": 2, "HeartRate": 1, "BloodGlucose": 1, "BodyMass": 1, "SleepAnalysis": 1, "Headache": 1}
    check("a worker reads every type through the API", code == 200 and got == want, (code, got))

    folder = os.path.join(home, "health")
    wait(lambda: os.path.exists(os.path.join(folder, "index.json")) and len(rows("StepCount.csv")) == 2, 20)
    print("     files:", sorted(os.listdir(folder)) if os.path.isdir(folder) else "none")
    steps = rows("StepCount.csv")
    check("the steps are in a plain file", sorted(float(r["value"]) for r in steps) == [300.0, 1200.0], steps)
    check("sleep says which stage", [r["label"] for r in rows("SleepAnalysis.csv")] == ["deep"], rows("SleepAnalysis.csv"))
    check("a type read from before the last year is there", [float(r["value"]) for r in rows("BodyMass.csv")] == [70.0], rows("BodyMass.csv"))
    check("blood glucose is there, in mg/dL", [(float(r["value"]), r["unit"]) for r in rows("BloodGlucose.csv")] == [(92.0, "mg/dL")], rows("BloodGlucose.csv"))
    total = sum(float(r["value"]) for r in rows("daily.csv") if r["type"] == "StepCount")
    check("daily.csv adds the day up", total == 1500.0, rows("daily.csv"))
    mode = stat.S_IMODE(os.stat(os.path.join(folder, "StepCount.csv")).st_mode) if steps else 0
    check("only this Mac's owner can open the files", mode == 0o600, oct(mode))

    # A long history reads in pages without taking the app down (2026-12-19:
    # a whole history in one query crashed the app on every launch).
    BIG = 4500
    seeded = health("seed", 300, heart=BIG)
    check("a long heart-rate history is in the simulator's Health", len(seeded.get("seeded", [])) == BIG, {k: v for k, v in seeded.items() if k != "seeded"})
    for _ in range(20):
        st = health("sync", 180).get("status", {})
        if st.get("uploaded", 0) >= 7 + BIG and not st.get("pending"):
            break
        time.sleep(3)
    code, v = server.call("/api/healthkit/types", headers={"X-Amux-Session": "gainz"})
    got = {t["short"]: t["n"] for t in v.get("types", [])}
    check("every reading of the long history arrived, read in pages", got.get("HeartRate") == BIG + 1, (st, got.get("HeartRate")))
    alive = health("status", 20)
    check("the app still answers after it", "error" not in alive and alive.get("status", {}).get("enabled"), alive)
finally:
    sim.close()
    server.down()
print("sim-health:", "PASS" if not check.fails else "%d FAILED" % check.fails, "of %d checks" % check.ran, "files:", home)
sys.exit(1 if check.fails or check.ran < 14 else 0)
