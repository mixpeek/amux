#!/usr/bin/env python3
"""amux plan asks the server and shows its answer (the server's own rules: crates/amux-server/src/api/pipeline_runs_tests.rs)."""
import json, os, subprocess, sys, tempfile, threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
calls, world = [], {"open": 1}
RUN = {"id": "run-1", "title": "Close November", "text": "Totals match", "at": 1, "stages": [
    {"id": "book", "name": "Workbook", "state": "passed", "check": {"by": "file", "path": "nov.xlsx"}},
    {"id": "tie", "name": "Totals match", "state": "waiting", "check": {"by": "command", "run": "./tie-out.sh"}, "say": "rent is 100 short"}]}


class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass

    def answer(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = json.loads(self.rfile.read(n)) if n else None
        calls.append((self.command, self.path, self.headers.get("X-Amux-Session"), body))
        out, code = dict(RUN), 200
        if self.command == "GET" and "?" in self.path:
            out = {"measured": True, "runs": [RUN] * world["open"]}
        elif self.path.endswith("/events") and body["stage"] == "tie":
            out, code = {"ok": False, "error": "Totals match is checked by amux; a worker's word does not close it"}, 409
        elif self.command == "POST" and self.path.endswith("/runs"):
            out["put_back"] = ["Checks"]
        b = json.dumps(out).encode()
        self.send_response(code), self.send_header("Content-Length", str(len(b))), self.end_headers()
        self.wfile.write(b)
    do_GET = do_POST = do_PATCH = answer


srv = HTTPServer(("127.0.0.1", 0), H)
threading.Thread(target=srv.serve_forever, daemon=True).start()
n = 0
# A home of its own whose endpoint is this server: the CLI follows that file before anything else.
HOME = Path(tempfile.mkdtemp(prefix="cli-plan-"))
(HOME / ".amux").mkdir()
(HOME / ".amux" / "endpoint.json").write_text(json.dumps({"canonical_url": f"http://127.0.0.1:{srv.server_port}"}))


def plan(*args, stdin="", session="books"):
    calls.clear()
    env = {**os.environ, "HOME": str(HOME), "CC_HOME": str(HOME / ".amux"), "AMUX_API": f"http://127.0.0.1:{srv.server_port}", "AMUX_SESSION": session, "AMUX_CURL_RESTART_WAIT": "0"}
    for k in ("AMUX_URL", "AMUX_WORKER"):
        env.pop(k, None)
    r = subprocess.run(["bash", str(ROOT / "amux"), "plan", *args], input=stdin, capture_output=True, text=True, env=env, timeout=60)
    return r.returncode, r.stdout + r.stderr


def ok(what, cond, more=""):
    global n
    n += 1
    if not cond:
        print("FAIL", what, more), sys.exit(1)


rc, out = plan()
ok("it shows every stage, and why one waits", rc == 0 and "[x] book" in out and "[~] tie" in out and "rent is 100 short" in out and "./tie-out.sh" in out, out)
ok("it asks as the worker, for its own open work", calls[0][:3] == ("GET", "/api/pipelines/runs?worker=books&open=1", "books"), calls)
rc, out = plan("set", "code", 'Fix the "button"', "--request", "MSG-7")
ok("a template is set out with its title as given", calls[0][3] == {"template": "code", "title": 'Fix the "button"', "request": "MSG-7"}, calls)
ok("what was put back is said", "put back, because this work must pass them: Checks" in out, out)
mine = {"title": "x `date` $(id)", "stages": [{"id": "a", "name": "A", "check": {"by": "judge"}}]}
plan("set", "--stdin", stdin=json.dumps(mine))
ok("stages from stdin arrive untouched", calls[0][3] == mine, calls)
rc, out = plan("pass", "tie", "looks right")
ok("a refusal is shown in the server's words, and fails", rc != 0 and "a worker's word does not close it" in out, out)
ok("with one open, it needs no name", calls[-1][1] == "/api/pipelines/runs/run-1/events" and calls[-1][3] == {"kind": "passed", "stage": "tie", "say": "looks right"}, calls)
plan("check")
ok("it can ask for a look now", calls[-1][:2] == ("POST", "/api/pipelines/runs/run-1/check"), calls)
world["open"] = 2
rc, out = plan("stop", "not needed")
ok("with two open, it asks which", rc != 0 and "you have 2 open" in out and all(c[0] == "GET" for c in calls), out)
plan("stop", "not needed", "--run", "run-1")
ok("and takes a name", calls[0][:2] == ("PATCH", "/api/pipelines/runs/run-1") and calls[0][3] == {"stop": "not needed"}, calls)
ok("outside a worker it says so", plan(session="")[0] != 0 and not calls)
ok("the help shows a plan that is JSON", json.loads("{" + plan("help")[1].split("JSON'")[1].split("{", 1)[1].split("\n  JSON")[0]))
print(f"PASS {n} checks (amux plan)")
