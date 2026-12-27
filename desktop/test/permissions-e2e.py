#!/usr/bin/env python3
"""Every macOS permission is an on/off switch in Settings > This Mac (owner,
2026-12-26: "they should all be a toggle on/off and leverage Amux as the app in
Mac").

    desktop/test/permissions-e2e.py [path/to/Amux.app]

A quiet second copy of the app reads its permissions from a file and runs a
script in tccutil's place, so no grant on this Mac is read, asked for or
changed. Off must reset that one permission for this app's own bundle id and
nothing else; On must wait for macOS and follow it; a revoke macOS ignores must
be said, never shown as off. The probe (the one real read) runs last.
"""
import json, os, signal, subprocess, sys, tempfile, time, urllib.parse

HERE = os.path.dirname(os.path.abspath(__file__))
APP = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app"))
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-perm-e2e-")
CFG, LOG, ST, PERMS, CALLS, TOOL = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json", "perms.json", "calls", "tccutil"))
IDS = ["accessibility", "screen", "fulldisk", "microphone", "camera", "location", "bluetooth", "automation", "notifications"]
SERVICE = {"accessibility": "Accessibility", "screen": "ScreenCapture", "fulldisk": "SystemPolicyAllFiles", "microphone": "Microphone",
           "camera": "Camera", "bluetooth": "BluetoothAlways", "automation": "AppleEvents"}
fails = 0


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"))
    fails += 0 if ok else 1


def log():
    return open(LOG, errors="replace").read() if os.path.exists(LOG) else ""


def calls():
    return open(CALLS).read().splitlines() if os.path.exists(CALLS) else []


def send(u):
    subprocess.run([os.path.join(TMP, "wsctl"), "send", str(p.pid), u], capture_output=True)


def state():
    before = os.stat(ST).st_mtime_ns if os.path.exists(ST) else 0
    send("amux://test/state")
    end = time.time() + 120  # a Mac at load 200 is still launching the app well past 15 s
    while time.time() < end and (not os.path.exists(ST) or os.stat(ST).st_mtime_ns == before):
        time.sleep(0.05)
    return json.load(open(ST))


def rows():
    return {r["id"]: r for r in state()["mac_settings"]["permissions"]}


def wait(f, s=20):
    end = time.time() + s
    while time.time() < end:
        v = f()
        if v:
            return v
        time.sleep(0.3)
    return f()


def grant(**kw):
    d = json.load(open(PERMS)); d.update(kw)
    json.dump(d, open(PERMS + ".new", "w")); os.replace(PERMS + ".new", PERMS)


def flip(name, on):
    send("amux://test/settings-action?" + urllib.parse.urlencode({"action": "permission", "name": name, "value": "1" if on else "0"}))


assert subprocess.run(["xcrun", "swiftc", "-o", os.path.join(TMP, "wsctl"), os.path.join(HERE, "wsctl.swift")]).returncode == 0
json.dump({i: "on" for i in IDS}, open(PERMS, "w"))
# The stand-in does what tccutil does, except for Camera, where it claims success and changes nothing,
# and Bluetooth, where it fails.
open(TOOL, "w").write(f"""#!/usr/bin/env python3
import json, os, sys
open({CALLS!r}, "a").write(" ".join(sys.argv[1:]) + "\\n")
ids = {{v: k for k, v in {SERVICE!r}.items()}}
i = ids[sys.argv[2]]
if i == "bluetooth": sys.exit("tccutil: Failed to reset")
if i != "camera":
    d = json.load(open({PERMS!r})); d[i] = "not set up"
    json.dump(d, open({PERMS!r} + ".t", "w")); os.replace({PERMS!r} + ".t", {PERMS!r})
""")
os.chmod(TOOL, 0o755)
bundle = subprocess.run(["/usr/libexec/PlistBuddy", "-c", "Print :CFBundleIdentifier", os.path.join(APP, "Contents", "Info.plist")],
                        capture_output=True, text=True).stdout.strip()
dead = "https://localhost:9"
json.dump({"connections": [{"name": "none", "url": dead}], "lastUrl": dead, "cleanExit": True, "launch": "last", "computerUse": False,
           "windows": [{"url": dead, "frame": "{{60, 60}, {900, 600}}"}]}, open(CFG, "w"))
p = subprocess.Popen([BIN], env=dict(os.environ, AMUX_HOME=os.path.join(TMP, "home"), AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1",
                                     AMUX_DESKTOP_TEST_STATE=ST, AMUX_DESKTOP_TEST_PERMISSIONS=PERMS, AMUX_DESKTOP_TEST_TCCUTIL=TOOL),
                     stdout=open(LOG, "a"), stderr=subprocess.STDOUT)
try:
    wait(lambda: "verdict=windows_restored" in log(), 60)
    r = wait(lambda: (lambda x: x if all(v["state"] == "on" for v in x.values()) else None)(rows())) or rows()
    check("a row for each permission, Full Disk Access included, all on", list(r) == IDS and all(v["state"] == "on" for v in r.values()), r)
    check("the app's own page draws a switch for each", state()["settings_permission_rows"] == len(IDS))

    for i in ("accessibility", "screen", "fulldisk", "microphone", "automation"):
        n = len(calls())
        flip(i, False)
        ok = wait(lambda: rows()[i]["state"] != "on")
        check(f"{i} turns off", ok, rows()[i])
        check(f"  by resetting {SERVICE[i]} for {bundle} alone", calls()[n:] == [f"reset {SERVICE[i]} {bundle}"], calls()[n:])
    r = rows()
    check("the permissions not touched stay on", all(r[i]["state"] == "on" for i in ("camera", "location", "bluetooth", "notifications")), r)

    flip("fulldisk", True)
    w = wait(lambda: rows()["fulldisk"]["note"] and rows()["fulldisk"])
    check("turning on waits for the owner's click in System Settings, and says so", w and w["state"] != "on" and "System Settings" in w["note"], w)
    grant(fulldisk="on")
    w = wait(lambda: rows()["fulldisk"]["state"] == "on" and rows()["fulldisk"])
    check("and follows it once macOS allows it", w and not w["note"], rows()["fulldisk"])

    for i, how in (("camera", "a revoke that changed nothing"), ("bluetooth", "a revoke that failed")):
        flip(i, False)
        w = wait(lambda: rows()[i]["note"] and rows()[i])
        check(f"{how} still shows on, with what to do", w and w["state"] == "on" and "Turn off" in w["note"], rows()[i])
        check("  and is logged", f"verdict=permission_revoke_failed id={i}" in log(), log()[-400:])
        grant(**{i: "off"})
        check("  and follows System Settings", wait(lambda: rows()[i]["state"] == "off" and not rows()[i]["note"]), rows()[i])

    n = len(calls())
    flip("notifications", False)
    check("notifications turns off in amux's own setting", wait(lambda: rows()["notifications"]["state"] == "off")
          and json.load(open(CFG)).get("notifications") is False, rows()["notifications"])
    flip("notifications", True)
    check("and on again", wait(lambda: rows()["notifications"]["state"] == "on") and json.load(open(CFG)).get("notifications") is True, rows()["notifications"])
    flip("location", False)
    check("location turns off in amux's own setting", wait(lambda: rows()["location"]["state"] == "off")
          and json.load(open(CFG)).get("location") is False, rows()["location"])
    flip("location", True)
    check("and on again", wait(lambda: rows()["location"]["state"] == "on") and json.load(open(CFG)).get("location") is True, rows()["location"])
    check("with no tccutil call", len(calls()) == n, calls()[n:])
    check("a test copy is not walked through the first launch", "permission_setup" not in log())

    send("amux://test/settings-action?action=toggle&name=computerUse&value=1")
    check("computer use turns on", wait(lambda: state()["mac_settings"]["toggles"]["computerUse"] is True))
    send("amux://test/settings-action?action=toggle&name=computerUse&value=0")
    check("and off", wait(lambda: state()["mac_settings"]["toggles"]["computerUse"] is False))
finally:
    p.send_signal(signal.SIGTERM)
    try:
        p.wait(15)
    except subprocess.TimeoutExpired:
        p.kill()

out = subprocess.run([BIN], env=dict(os.environ, AMUX_PERMISSION_PROBE="1"), capture_output=True, text=True, timeout=60)
try:
    got = json.loads(out.stdout)
except ValueError:
    got = out.stdout + out.stderr
check("the probe prints what macOS says and exits", isinstance(got, dict) and set(got) == set(IDS) - {"location", "automation", "notifications"}, got)
print("PASS: permissions, all checks passed" if fails == 0 else f"permissions: {fails} check(s) FAILED (log {LOG})")
sys.exit(1 if fails else 0)
