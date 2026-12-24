#!/usr/bin/env python3
"""The bar is the one dictation in amux too (owner, 2026-12-24: "there's still a
mixup ... when I do the dictation button it opens this ... make sure it pastes
on the cursor it selected wherever").

    desktop/test/dictbar-amux-e2e.py [path/to/Amux.app]

dictation-e2e.py's quiet copy, private server and spoken file, with the bar on
(AMUX_DESKTOP_TEST_DICTBAR=1) and amux told it is the app in front. Never the
owner's clipboard, keys or microphone.

Checks: a click on the bar, holding 🌐, 🌐🌐 and the page's own Dictate each run
the take on the bar and never open the page's pill; the words go in at the
caret, in the box that has it when the take ends; a cancelled take types
nothing; a password box is left to ⌘V; the take is in history under its worker
or as global; nothing was pasted through the clipboard. Needs macOS 26.
"""
import os, tempfile

os.environ["AMUX_DESKTOP_TEST_DICTBAR"] = "1"
os.environ["AMUX_DICTATION_OUTBOX"] = tempfile.mkdtemp(prefix="amux-dictbar-outbox-")
_base = os.path.join(os.path.dirname(os.path.abspath(__file__)), "dictation-e2e.py")
_setup, _cut, _ = open(_base).read().partition("\ntry:\n    end = time.time() + 60")
assert _cut, "dictation-e2e.py's setup moved"
exec(compile(_setup, _base, "exec"))


def bar(op="amux"):
    f = ST + ".dictbar"
    if os.path.exists(f):
        os.remove(f)
    hook("dictbar?op=" + op, 0)
    end = time.time() + 45
    while time.time() < end:
        try:
            return json.load(open(f))
        except (OSError, ValueError):   # not there yet, or half written
            time.sleep(0.05)
    raise SystemExit(f"FAIL: the bar gave no state for {op} in 45 s (log {LOG})")


def wait_value(was, s=15):
    end = time.time() + s
    while time.time() < end and value() == was:
        time.sleep(0.1)
    return value()


WANT = words(SAID)


def said(v):
    return sum(1 for w in WANT if w in words(v)) >= len(WANT) - 2


def running(label):
    st = bar()
    check(f"{label}: the bar runs the take", st["running"] and st["shows"] == "recording", st)
    check(f"{label}: the page's own pill stays shut", not pill()["open"], pill())


try:
    end = time.time() + 60
    while time.time() < end and js("return String(typeof window._dictBarInsert)") != "function":
        time.sleep(1)
    js("_hkLoad && _hkLoad(); return 'ok'")
    bar()

    # A click on the bar, words at the caret between two words.
    box("Notes:  end", caret=7)
    bar("press")
    running("a click")
    bar("press")
    v = wait_value("Notes:  end")
    check("a click: the words go in at the caret", said(v) and v.startswith("Notes: ") and v.endswith(" end"), repr(v))

    # Holding 🌐.
    box("Hold: ")
    hook("globe?down=1", 1.2)
    running("holding 🌐")
    hook("globe?down=0", 0)
    v = wait_value("Hold: ")
    check("holding 🌐: letting go puts the words in", said(v) and v.startswith("Hold: "), repr(v))

    # 🌐🌐 stays open, and one more tap ends it.
    time.sleep(1)
    box("Free: ")
    hook("globe?tap=2", 1.5)
    running("🌐🌐")
    hook("globe?tap=1", 0)
    v = wait_value("Free: ")
    check("🌐🌐: the next tap ends it and the words go in", said(v), repr(v))

    # The page's own Dictate, ended after moving to another box.
    time.sleep(1)
    box("First: ")
    js("_dictOpenPopup(); return 'ok'")
    time.sleep(1)
    running("the page's Dictate")
    js("const u = document.createElement('textarea'); u.id = 'dict-e2e-two'; u.style.cssText = 'position:fixed;top:300px;left:120px;width:500px;height:90px;z-index:99999';"
       " document.body.appendChild(u); u.value = 'Second: '; u.focus(); u.setSelectionRange(8, 8); return 'ok'")
    bar("press")
    two = lambda: js("return document.getElementById('dict-e2e-two').value")
    end = time.time() + 15
    while time.time() < end and two() == "Second: ":
        time.sleep(0.1)
    check("moving to another box mid-take: the words go where the caret is now", said(two()) and value() == "First: ", (two(), value()))

    # Thrown away.
    box("Esc: ")
    bar("press")
    bar("esc")
    time.sleep(2)
    check("a cancelled take types nothing", value() == "Esc: ", value())

    # A password box is not written by script.
    js("const s = document.createElement('input'); s.type = 'password'; s.id = 'dict-e2e-pw'; document.body.appendChild(s); s.focus(); return 'ok'")
    check("a password box is left to ⌘V", js("return _dictBarInsert('x')") == "paste" and js("return document.getElementById('dict-e2e-pw').value") == "")

    h = api("/api/dictation/history")["items"]
    check("the takes are in history as the bar's, in amux", len(h) >= 4 and all(i["source"] == "mac_global" for i in h), h[:1])
    check("nothing went through the clipboard", bar()["paste_asks"] == 0, bar())
    check("the page's recorder never ran", "verdict=dictation_native_started" not in log())
finally:
    p.send_signal(signal.SIGTERM)
    try:
        p.wait(10)
    except subprocess.TimeoutExpired:
        p.kill()
    server.terminate()
print("PASS: dictation bar in amux, all checks passed" if fails == 0 else f"dictation bar in amux: {fails} check(s) FAILED (log {LOG}, server {SLOG})")
sys.exit(1 if fails else 0)
