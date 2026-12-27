#!/usr/bin/env python3
"""The iPhone app asks for every permission on its first launch, as "Amux", and
the dashboard then gets the phone's location (owner, 2026-12-26: "Could not get
your location: User denied Geolocation ... make sure all permissions are
requested on install").

    ios/test/sim-permissions.py --server <amux-server binary> [--device <udid>] [--shots <folder>] [--no-build --derived <dir>]

A fresh install on a simulator. PermissionSetupUITests answers iOS's own
questions; then the dashboard asks for the position the simulator is set to. The
simulator has no Bluetooth radio and no motion coprocessor, so those two
questions are not shown here.
"""
import argparse, json, os, sys, time
from simlib import BUNDLE, Checks, Server, Sim, scratch, sh, wait

ap = argparse.ArgumentParser()
ap.add_argument("--server", default=os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs"))
ap.add_argument("--device", default=os.environ.get("AMUX_SIM_DEVICE", ""))
ap.add_argument("--derived", default="")
ap.add_argument("--shots", default="")
ap.add_argument("--no-build", action="store_true")
args = ap.parse_args()
check, home = Checks(), scratch("sim-permissions")
server, sim = Server(args.server, home), Sim(home, args.device, args.derived)


def js(code, secs=30):
    """JavaScript in the dashboard (SimTestHarness)."""
    d = os.path.join(sim.container("data"), "Documents", "simtest")
    os.makedirs(d, exist_ok=True)
    out = os.path.join(d, "out.json")
    if os.path.exists(out):
        os.remove(out)
    with open(os.path.join(d, "cmd.tmp"), "w") as f:
        f.write(code)
    os.replace(os.path.join(d, "cmd.tmp"), os.path.join(d, "cmd.js"))
    if not wait(lambda: os.path.exists(out), secs, 0.3):
        return "no answer from the app"
    r = json.load(open(out))
    return str(r.get("value") if r.get("ok") else r.get("error"))


GET = ("return await new Promise(r => navigator.geolocation.getCurrentPosition(p => r('at ' + p.coords.latitude.toFixed(3) + ',' + p.coords.longitude.toFixed(3)),"
       " e => r('error ' + e.code + ' ' + e.message), {timeout: 15000}))")
try:
    sim.build_and_install(not args.no_build)
    assert server.up(), "the server did not start: " + server.log
    sim.use_server(server.url)
    sh("xcrun", "simctl", "location", sim.dev, "set", "40.7128,-74.0060")
    ok, why, _ = sim.ui("PermissionSetupUITests/testTheFirstLaunchAsksForEverythingUnderTheNameAmux", "setup", args.shots)
    check("the first launch asks for everything as Amux, and the switches work", ok, why)
    sh("xcrun", "simctl", "launch", sim.dev, BUNDLE)
    wait(lambda: js("return String(typeof _mapMeStart)", 5) == "function", 90)
    got = js(GET)
    check("the dashboard gets the phone's location with no second question", got.startswith("at 40.71"), got)
    got = js("return (await navigator.permissions.query({name: 'geolocation'})).state")
    check("and reads the permission as granted", got == "granted", got)
    sh("xcrun", "simctl", "terminate", sim.dev, BUNDLE)
    sh("xcrun", "simctl", "spawn", sim.dev, "defaults", "write", BUNDLE, "permissionOff.location", "-bool", "true")
    sh("xcrun", "simctl", "launch", sim.dev, BUNDLE)
    wait(lambda: js("return String(typeof _mapMeStart)", 5) == "function", 90)
    got = js(GET)
    check("with Amux's own switch off, the page is refused and told where the switch is", got.startswith("error 1") and "Settings > Permissions" in got, got)
finally:
    server.down()
    sim.close()
print("PASS: sim-permissions, %d checks" % check.ran if not check.fails else "sim-permissions: %d of %d checks FAILED (%s)" % (check.fails, check.ran, home))
sys.exit(1 if check.fails else 0)
