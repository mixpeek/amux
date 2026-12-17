#!/usr/bin/env python3
"""The amux keyboard in the iPhone simulator, dictating into ANOTHER app's text
field, transcribed by an amux server (owner, 2026-12-17, MSG-155286).

    ios/test/sim-keyboard-dictation.py --server <amux-server binary> [--device <udid>] [--shots <folder>]

Turns the keyboard on through iOS Settings, opens it in Reminders, and follows
the hand-off a person does (KeyboardDictationUITests). What is "said" is a file
made with `say`; no microphone is opened. The server is a throwaway one on this
checkout, so it needs a transcription engine on this Mac (local Whisper).

Checks: the words arrive in Reminders; the dictionary overrode them; the server
kept the take with source ios_keyboard and its audio; a take made while the
server is down is kept on the phone and stored exactly once when it is back.
"""
import argparse, os, sys
from simlib import Checks, GROUP, Server, Sim, scratch, sh, wait

SAID = "Ship the pricing page today and tell the research worker when it is live."
SUITE = "KeyboardDictationUITests/"
ap = argparse.ArgumentParser()
ap.add_argument("--server", default=os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs"))
ap.add_argument("--device", default=os.environ.get("AMUX_SIM_DEVICE", ""))
ap.add_argument("--derived", default="")
ap.add_argument("--shots", default="")
ap.add_argument("--no-build", action="store_true")
args = ap.parse_args()
check, home = Checks(), scratch("sim-keyboard")
# The layout model is off: this is about hearing, the dictionary and delivery.
server = Server(args.server, home, AMUX_DICTATION_FORMAT_TIMEOUT_S="0")
sim = Sim(home, args.device, args.derived)


def history():
    return server.call("/api/dictation/history?limit=50")[1]["items"]


try:
    sim.build_and_install(not args.no_build)
    assert server.up(), "the server did not start: " + server.log
    server.call("/api/dictation/dict", {"word": "pricing page", "correct": "Pricing-Page v2"})
    group = sim.container(GROUP)
    check("the app and its keyboard share an App Group", os.path.isdir(group), group or "no group container: the build has no entitlements")
    sim.use_server(server.url)
    data = sim.container("data")
    clip, heard = os.path.join(home, "clip.aiff"), os.path.join(data, "Documents", "simtest", "clip.m4a")
    # `say` run from an Intel python under Rosetta writes an empty file; arm64 first.
    if sh("arch", "-arm64", "say", "-o", clip, SAID).returncode != 0:
        sh("say", "-o", clip, SAID)
    os.makedirs(os.path.dirname(heard), exist_ok=True)
    assert sh("afconvert", "-f", "m4af", "-d", "aac", clip, heard).returncode == 0, "no clip"

    ok, why, _ = sim.ui(SUITE + "test1TurnItOnInSettings", "settings", args.shots, KEYBOARD_E2E="1")
    if check("the keyboard is turned on in iOS Settings, with Full Access", ok, why):
        ok, why, out = sim.ui(SUITE + "test2DictateIntoAnotherApp", "dictate", args.shots, KEYBOARD_E2E="1", KEYBOARD_WANT="Pricing-Page v2")
        check("dictated on the amux keyboard, the words are in another app's field, with the dictionary applied", ok, why)
        print("     typed:", next((l.split("=", 1)[1] for l in out.splitlines() if l.startswith("KEYBOARD_TYPED=")), "-"))
        h = history()
        audio = os.path.join(home, "dictation-audio")
        check("the server kept the take, named as the keyboard's, with its audio",
              len(h) == 1 and h[0]["source"] == "ios_keyboard" and os.path.isdir(audio) and len(os.listdir(audio)) == 1, h)
        for row in h:
            print("     row:", {k: row[k] for k in ("id", "source", "text", "raw_text", "words", "dur_ms")})
        n = len(h)
        server.down()
        ok, why, _ = sim.ui(SUITE + "test3ATakeWithNoServerIsKept", "offline", args.shots, KEYBOARD_E2E="1")
        check("with the server down the keyboard says the take is saved", ok, why)
        kept = os.path.join(data, "Library", "Application Support", "keyboard-takes")
        files = os.listdir(kept) if os.path.isdir(kept) else []
        check("and its audio is on the phone", len(files) == 1, files)
        check("the server is back", server.up())
        sim.ui(SUITE + "test4OpeningAmuxSendsWhatWaited", "resend", args.shots, KEYBOARD_E2E="1")
        wait(lambda: len(history()) > n, 60)
        left = os.listdir(kept) if os.path.isdir(kept) else []
        check("opening amux sends it, once", len(history()) == n + 1 and not left, (len(history()), left))
finally:
    sim.close()
    server.down()
print("sim-keyboard-dictation:", "PASS" if not check.fails else "%d FAILED" % check.fails, "of %d checks" % check.ran, "files:", home)
sys.exit(1 if check.fails or check.ran < 8 else 0)
