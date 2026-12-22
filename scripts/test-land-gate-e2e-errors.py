#!/usr/bin/env python3
"""The land gate keeps the error of a failing browser test (GitHub #569).

It used to read only the test names out of Playwright's JSON report and delete
the report, so a spec that failed in 13 of 14 gates left nobody a message, a
line or a screenshot. Stubs the Playwright run with a JSON report and checks:
the first error line and spec:line sit under the FAIL line and in the leg (the
receipt), the failed run's output folder is kept, a passing run's is removed,
and the log carries verdict=e2e_failure_kept."""
import json
import os
import sys
import tempfile
import types

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(HERE, "scripts"))
import land_gate as g  # noqa: E402

fails = 0


def check(cond, label):
    global fails
    print(("ok   " if cond else "FAIL ") + label)
    fails += 0 if cond else 1


scratch = tempfile.mkdtemp()
g.LOG = os.path.join(scratch, "land.log")
g.HOME = os.path.join(scratch, "home")
tree = os.path.join(scratch, "tree")
os.makedirs(os.path.join(tree, "node_modules"))
os.makedirs(os.path.join(tree, "e2e"))
SPEC = os.path.join(tree, "e2e", "board-drag.spec.ts")
NAME = "[desktop] board-drag.spec.ts > drags a card"


def report(failing):
    t = {"projectName": "desktop", "status": "unexpected" if failing else "expected", "results": []}
    if failing:
        for attempt in range(2):
            t["results"].append({
                "status": "failed",
                "error": {"message": "\x1b[31mError: expect(locator).toBeVisible() failed\x1b[39m\n\nLocator: #card\n",
                          "location": {"file": SPEC, "line": 42, "column": 7}},
                "errors": [{"message": "\x1b[31mError: expect(locator).toBeVisible() failed\n\nLocator: #card",
                            "location": {"file": SPEC, "line": 42, "column": 7}}],
                "attachments": [{"name": "screenshot", "path": "/out/board-drag/test-failed-%d.png" % attempt}],
            })
    return {"suites": [{"title": "board-drag.spec.ts", "specs": [
        {"title": "drags a card", "file": "board-drag.spec.ts", "line": 30, "tests": [t]}]}],
        "stats": {"expected": 0 if failing else 1, "unexpected": 1 if failing else 0}}


def fake_sh(failing):
    def sh(cmd, cwd=None, env=None, timeout=600, check=False):
        out = [c for c in cmd if c.startswith("--output=")]
        check_out.append(out[0][len("--output="):] if out else None)
        if out:
            os.makedirs(out[0][len("--output="):], exist_ok=True)
            open(os.path.join(out[0][len("--output="):], "trace.zip"), "w").write("x")
        json.dump(report(failing), open(env["PLAYWRIGHT_JSON_OUTPUT_NAME"], "w"))
        return types.SimpleNamespace(returncode=1 if failing else 0, stdout="", stderr="")
    return sh


check_out = []
g.sh = fake_sh(True)
res, stats, _ = g.playwright_once(tree, ["board-drag.spec.ts"], 60, {})
check(res is not None and res["unexpected"] == [NAME], "the failing test is named")
err = (res or {}).get("errors", {}).get(NAME, "")
check("expect(locator).toBeVisible() failed" in err, "its first error line is kept: %r" % err)
check("\x1b[" not in err, "terminal colour codes are stripped")
check("(at board-drag.spec.ts:42)" in err, "its spec:line is kept")
check(check_out and check_out[0] and os.path.isdir(check_out[0]), "Playwright is given an output folder, and a failed run's is kept")
check(res.get("output_dir") == check_out[0], "the kept folder is named in the result")
logtext = open(g.LOG).read() if os.path.exists(g.LOG) else ""
check("verdict=e2e_failure_kept failing=1 with_error=1" in logtext, "the log carries verdict=e2e_failure_kept")

# The leg carries it into the receipt and the rendered report.
g.link_node_modules = lambda repo, t: True
g.affected = lambda t, base: {"e2e": {"run": True, "specs": ["board-drag.spec.ts"]}}
g.e2e_server = lambda t, base: ({}, "prebuilt")
g.git = lambda *a, **k: ""
calls = []


def playwright(t, specs, timeout=0, server_env=None):
    calls.append(t)
    if t == "base":
        return {"expected": 1, "flaky": [], "unexpected": [], "errors": {}}, {}, 1.0
    return res, stats, 1.0


g.playwright = playwright
leg = g.e2e_leg(".", tree, "main", lambda: "base")
check(leg["verdict"] == "e2e_fail" and leg["failing"] == [NAME], "the failure blocks")
check(leg.get("errors", {}).get(NAME) == err, "the leg (written to the receipt) holds the error")
check(json.loads(json.dumps(leg)).get("errors", {}).get(NAME) == err, "the error survives the receipt's JSON")
text = g.render({"owner": {"verdict": "owner_not_needed"}, "revert": {"verdict": "revert_ok"},
                 "rust": {"verdict": "rust_not_affected"}, "e2e": leg, "review": {"verdict": "review_pass"}})
lines = text.splitlines()
i = next((k for k, l in enumerate(lines) if l.strip() == "FAIL      " + NAME), -1)
check(i >= 0 and i + 1 < len(lines) and "toBeVisible() failed (at board-drag.spec.ts:42)" in lines[i + 1],
      "the error and spec:line are printed under the FAIL line")
check("output kept" in text and check_out[0] in text, "the report names the kept output folder")

# A passing run's output folder is removed.
check_out.clear()
g.sh = fake_sh(False)
res2, _, _ = g.playwright_once(tree, ["board-drag.spec.ts"], 60, {})
check(res2 is not None and res2["expected"] == 1 and not res2["unexpected"], "a passing run passes")
check(check_out and check_out[0] and not os.path.exists(check_out[0]), "a passing run's output folder is removed")

# Old kept folders are pruned.
old = os.path.join(g.HOME, "e2e-output", "old")
os.makedirs(old)
os.utime(old, (1, 1))
g.e2e_output_dir()
check(not os.path.exists(old), "a kept folder past its days is pruned")

print("%d failure(s)" % fails)
sys.exit(1 if fails else 0)
