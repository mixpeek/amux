"""Dictation in any app: the key you hold, a shortcut that starts and stops a
take, muting other sound, and putting back what a take changed (Athena
research items 6 and 7, MSG-159163).

    desktop/test/dictbar-keys-e2e.py [path/to/Amux.app]

A quiet copy of the app with the bar on. The microphone is a spoken file, and
two files stand in for this Mac's sound output and its Globe key setting
(AMUX_DESKTOP_TEST_AUDIO_OUT, AMUX_DESKTOP_TEST_FN_USAGE), so the test never
mutes the owner's speakers or changes his keyboard settings. Key presses are
sent as the events another app would see (amux://test/dictbar?op=key).

Checks: 🌐 dictates by default and holds off the Globe key's own action for the
take, then puts it back; Settings > This Mac shows the Dictation section and
switching the hold key there reaches the app; with Right ⌥ chosen, 🌐 does
nothing and Right ⌥ dictates; with muting on, the output is muted while a take
runs and unmuted after; an output you had muted stays muted; a shortcut amux or
the app in front already uses is refused with the reason, a free one is kept and
starts and stops a take; an app killed mid-take has its sound and Globe key put
back at the next launch. Needs macOS 26 (on-device speech).
"""
import json, os, re, signal, socket, ssl, subprocess, sys, tempfile, time, urllib.parse, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-dictbar-keys-e2e-")
CFG, LOG, ST = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
SPEECH = os.path.join(TMP, "take.aiff")
OUT, FN = os.path.join(TMP, "output.json"), os.path.join(TMP, "fn-usage")
SAID = "Send the draft to the design worker."
FN_FLAG, ROPT_FLAGS, RELEASED = 0x800000, 0x80040, 0x100
fails = 0


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True)


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"))
    fails += 0 if ok else 1


def log():
    return open(LOG, errors="replace").read() if os.path.exists(LOG) else ""


if sh("arch", "-arm64", "say", "-o", SPEECH, SAID).returncode != 0:
    sh("say", "-o", SPEECH, SAID)
assert os.path.getsize(SPEECH) > 20000, "say wrote no speech"
WSCTL = os.path.join(TMP, "wsctl")
assert sh("xcrun", "swiftc", "-O", "-o", WSCTL, os.path.join(HERE, "wsctl.swift")).returncode == 0
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
SERVER = os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs")
_s = socket.socket(); _s.bind(("127.0.0.1", 0)); PORT = _s.getsockname()[1]; _s.close()
url = f"https://localhost:{PORT}"
SHOME = os.path.join(TMP, "home"); os.makedirs(os.path.join(SHOME, "tmux"))
_env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE", "AMUX_SESSION", "AMUX_WORKER")}
_env.update(AMUX_HOME=SHOME, AMUX_RS_PORT=str(PORT), AMUX_ISOLATED="1", AMUX_NO_SELF_ADOPT="1", TMUX_TMPDIR=os.path.join(SHOME, "tmux"),
            AMUX_DASHBOARD_DIR=os.path.join(REPO, "crates", "amux-dashboard", "static"))
server = subprocess.Popen([SERVER], env=_env, stdout=open(os.path.join(TMP, "server.log"), "w"), stderr=subprocess.STDOUT)
_ctx = ssl.create_default_context(); _ctx.check_hostname, _ctx.verify_mode = False, ssl.CERT_NONE
for _ in range(120):
    try:
        if urllib.request.urlopen(url + "/health", context=_ctx, timeout=2).status == 200:
            break
    except OSError:
        pass
    time.sleep(0.5)

json.dump({"connections": [{"name": "localhost", "url": url}], "lastUrl": url, "cleanExit": True,
           "windows": [{"url": url + "/#view=board", "frame": "{{80, 80}, {1200, 800}}"}]}, open(CFG, "w"))
json.dump({"uid": "test-speakers", "muted": False, "volume": 0.5}, open(OUT, "w"))
open(FN, "w").write("2")   # Keyboard > Press 🌐 key to: Show Emoji & Symbols
APPENV = dict(_env, AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=ST, AMUX_DESKTOP_DICTATION_FILE=SPEECH,
              AMUX_DESKTOP_TEST_DICTBAR="1", AMUX_DICTATION_OUTBOX=os.path.join(TMP, "outbox"),
              AMUX_DESKTOP_TEST_AUDIO_OUT=OUT, AMUX_DESKTOP_TEST_FN_USAGE=FN)
p = None


def launch():
    global p
    if os.path.exists(ST + ".dictbar"):
        os.remove(ST + ".dictbar")
    p = subprocess.Popen([BIN], env=APPENV, stdout=open(LOG, "a"), stderr=subprocess.STDOUT)
    time.sleep(6)


def hook(h, wait=0.6):
    sh(WSCTL, "send", str(p.pid), "amux://test/" + h)
    time.sleep(wait)


def bar(op=None, wait=0.6, **kw):
    """Sends op, then reads the state the app writes 0.3 s after it (never an older one)."""
    if op:
        if os.path.exists(ST + ".dictbar"):
            os.remove(ST + ".dictbar")
        hook("dictbar?" + urllib.parse.urlencode(dict(op=op, **kw)), wait)
    for _ in range(40):
        try:
            return json.load(open(ST + ".dictbar"))
        except (OSError, ValueError):
            time.sleep(0.1)
    return {}


def key(code, flags, wait=0.6):
    return bar("key", wait, code=code, flags=flags)


def setting(name, value):
    hook("settings-action?" + urllib.parse.urlencode({"action": "dictation", "name": name, "value": value}), 0.8)
    return bar("state", 0.1)


def output():
    return json.load(open(OUT))


def fn():
    return open(FN).read().strip()


def js(code, timeout=15):
    out = ST + ".js"
    if os.path.exists(out):
        os.remove(out)
    hook("js-pane?in=settings&code=" + urllib.parse.quote(code), 0)
    end = time.time() + timeout
    while time.time() < end and not os.path.exists(out):
        time.sleep(0.05)
    return open(out).read() if os.path.exists(out) else "no answer"


def wait_text(prev):
    end = time.time() + 15
    while time.time() < end:
        st = bar("state", 0.2)
        if st.get("text") and st.get("text") != prev and not st.get("running"):
            return st
    return bar("state", 0)


def started(st):
    """The state once the take runs: on a busy Mac the recognizer opens after the first read."""
    end = time.time() + 8
    while not st.get("running") and time.time() < end:
        st = bar("state", 0.2)
    return st


def heard(st):
    got = re.findall(r"[a-z]+", (st.get("text") or "").lower())
    return sum(1 for w in re.findall(r"[a-z]+", SAID.lower()) if w in got) >= 4


try:
    launch()
    st = bar("state")
    check("a new Mac holds 🌐 to dictate, with no shortcut and no muting", st.get("hold_key") == "fn" and not st.get("toggle_key") and st.get("mute_output") is False, st)
    check("hovering says fn", "fn" in bar("hover", on="1").get("label", ""), bar("state").get("label"))
    bar("hover", on="0")

    # 🌐 held: a take, with the Globe key's own action held off until after.
    # 🌐🌐 (on by default) holds that action off all the time, so it is off here.
    setting("doubleTap", "0")
    check("with 🌐🌐 off, the Globe key keeps its own action between takes", fn() == "2", fn())
    st = started(key(63, FN_FLAG))
    check("holding 🌐 dictates", st.get("running") is True, st)
    check("and holds off the Globe key's own action (emoji picker) for the take", fn() == "0" and st.get("restore", {}).get("fnUsage") == 2, (fn(), st.get("restore")))
    check("with muting off, the sound is left alone", output()["muted"] is False, output())
    time.sleep(3)
    key(63, RELEASED, 0)
    st = wait_text("")
    check("letting go types the words", heard(st), st.get("text"))
    time.sleep(1.0)
    check("and the Globe key's action comes back after the release", fn() == "2", fn())
    first = st.get("text")

    # Settings > This Mac: the Dictation section, and the hold key changed there.
    hook("menu?title=" + urllib.parse.quote("Settings…"), 2.5)
    end = time.time() + 20
    shown = {}
    while time.time() < end:
        r = js("const h = document.getElementById('mac-dict-hold'); return JSON.stringify(h ? {hold: h.value, keys: [...h.options].map(o => o.value),"
               " mute: document.getElementById('mac-dict-mute').checked, chord: document.getElementById('mac-dict-chord').value} : {})")
        try:
            shown = json.loads(r)
        except ValueError:
            shown = {}
        if shown:
            break
        time.sleep(0.5)
    check("This Mac shows Dictation in any app, set to fn", shown.get("hold") == "fn" and shown.get("keys") == ["fn", "right-option", "right-command"]
          and shown.get("mute") is False and shown.get("chord") == "", shown)
    js("const h = document.getElementById('mac-dict-hold'); h.value = 'right-option'; h.dispatchEvent(new Event('change')); return 1")
    time.sleep(1.2)
    st = bar("state", 0.1)
    check("choosing Right Option there reaches the app", st.get("hold_key") == "right-option" and "verdict=global_dictation_setting name=holdKey" in log(), st)
    js("document.getElementById('mac-dict-mute').click(); return 1")
    time.sleep(1.2)
    st = bar("state", 0.1)
    check("and the mute switch too", st.get("mute_output") is True, st)
    check("the page redraws from the app's answer", js("return document.getElementById('mac-dict-hold').value + ' ' + document.getElementById('mac-dict-mute').checked") == "right-option true",
          js("return document.getElementById('mac-dict-hold').value"))
    check("hovering the bar now says right ⌥", "right ⌥" in bar("hover", on="1").get("label", ""), bar("state").get("label"))
    bar("hover", on="0")

    # Right ⌥: 🌐 no longer dictates; Right ⌥ does, with the sound muted.
    st = key(63, FN_FLAG)
    check("🌐 no longer dictates", st.get("running") is False, st)
    key(63, RELEASED, 0.3)
    st = started(key(61, ROPT_FLAGS))
    check("holding Right ⌥ dictates", st.get("running") is True, st)
    check("other sound is muted while it runs", output()["muted"] is True and st.get("restore", {}).get("mute", {}).get("uid") == "test-speakers", (output(), st.get("restore")))
    check("and the Globe key is left alone (it is not the hold key)", fn() == "2", fn())
    time.sleep(3)
    key(61, RELEASED, 0)
    st = wait_text(first)
    check("letting go types the words", heard(st), st.get("text"))
    check("and the sound comes back", output()["muted"] is False and not st.get("restore", {}).get("mute"), (output(), st.get("restore")))
    left_opt = key(58, 0x80020)
    check("the left ⌥ is not the right one", left_opt.get("running") is False, left_opt)
    key(58, RELEASED, 0.3)

    # An output you muted yourself stays muted.
    json.dump({"uid": "test-speakers", "muted": True, "volume": 0.5}, open(OUT, "w"))
    key(61, ROPT_FLAGS); time.sleep(2.5); key(61, RELEASED, 0)
    st = wait_text(st.get("text"))
    check("a take leaves an output you had muted muted", output()["muted"] is True and "result=already_muted" in log(), output())
    json.dump({"uid": "test-speakers", "muted": False, "volume": 0.5}, open(OUT, "w"))

    # The toggle shortcut: refused when taken, kept when free.
    st = setting("toggleChord", "opt+Space")
    check("⌥Space is refused: amux uses it for Quick Ask", not st.get("toggle_key") and "Quick Ask" in st.get("chord_note", ""), st)
    st = setting("toggleChord", "cmd+KeyC")
    check("⌘C is refused: it belongs to the app in front", not st.get("toggle_key") and "app in front" in st.get("chord_note", ""), st)
    st = setting("toggleChord", "KeyD")
    check("a plain letter is refused", not st.get("toggle_key") and "⌃, ⌥ or ⌘" in st.get("chord_note", ""), st)
    note = js("return document.getElementById('mac-dict-chord-note').textContent")
    check("Settings says why", "⌃, ⌥ or ⌘" in note, note)
    st = setting("toggleChord", "ctrl+opt+shift+KeyD")
    check("⌃⌥⇧D is kept", st.get("toggle_key") == "ctrl+opt+shift+KeyD" and st.get("chord_note") == "", st)
    shown = js("return document.getElementById('mac-dict-chord').value")
    check("and shown as ⌃⌥⇧D", shown == "⌃⌥⇧D", shown)
    prev = st.get("text")
    st = started(bar("toggle", 1.0))
    check("the shortcut starts a take", st.get("running") is True, st)
    time.sleep(2.5)
    bar("toggle", 0)
    st = wait_text(prev)
    check("and pressed again ends it with the words", heard(st), st.get("text"))

    # Killed mid-take: what it changed is put back at the next launch.
    setting("holdKey", "fn")
    key(63, FN_FLAG, 1.0)
    check("a 🌐 take with muting on mutes and holds the Globe key", output()["muted"] is True and fn() == "0", (output(), fn()))
    p.send_signal(signal.SIGKILL)
    p.wait(5)
    check("killed mid-take, both are still changed", output()["muted"] is True and fn() == "0", (output(), fn()))
    launch()
    check("the next launch puts the sound back", output()["muted"] is False, output())
    # The page's Hotkeys rule turned 🌐🌐 back on, which holds the key again.
    setting("doubleTap", "0")
    check("and the Globe key's action", fn() == "2", fn())
    check("and says so", "verdict=dictation_output_mute op=adopt result=restored how=mute" in log()
          and "verdict=dictation_globe_action op=adopt result=restored to=2" in log(), log()[-600:])
    for line in log().splitlines():
        if re.search(r"verdict=(dictation_output_mute|dictation_globe_action|global_dictation_setting|global_dictation_toggle)", line):
            print("   ", line.strip()[-160:])
finally:
    if p:
        p.terminate()
        try:
            p.wait(5)
        except subprocess.TimeoutExpired:
            p.kill()
    server.terminate()
print("dictbar-keys-e2e:", "PASS" if fails == 0 else f"{fails} FAILED", "log:", LOG)
sys.exit(1 if fails else 0)
