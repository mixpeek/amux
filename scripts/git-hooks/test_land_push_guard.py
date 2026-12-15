#!/usr/bin/env python3
"""Contract rule 5 (AH-380): the shared git guard refuses a worker push to main
on a lane whose landing the server owns, and fails open everywhere else.

A stub server answers GET /api/land/policy the way the real one does."""
import http.server
import json
import os
import subprocess
import sys
import threading

HOOK = os.path.join(os.path.dirname(os.path.abspath(__file__)), "git-shared-guard.py")
QUEUE = {"on": True, "mq": False}
ASKED = []


class Policy(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        ASKED.append(self.path)
        # The merge queue is a repository's declaration: with mq_tree set, only
        # a push whose tree is that repository is refused, as the server reads
        # land.conf from the tree it is sent.
        from urllib.parse import urlparse, parse_qs
        tree = (parse_qs(urlparse(self.path).query).get("tree") or [""])[0]
        mq = QUEUE["mq"] and (not QUEUE.get("mq_tree") or tree == QUEUE["mq_tree"])
        body = json.dumps({"queue": QUEUE["on"], "push_refused": QUEUE["on"] or mq}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *a):
        pass


def run(command, url, session="gs12-extra-1", cwd="/tmp"):
    env = dict(os.environ, AMUX_URL=url, AMUX_SESSION=session, AMUX_HOME="/nonexistent-amux-home")
    p = subprocess.run([sys.executable, HOOK],
                       input=json.dumps({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": cwd}),
                       capture_output=True, text=True, env=env, timeout=30)
    return "contract rule 5" in p.stdout


def main():
    srv = http.server.HTTPServer(("127.0.0.1", 0), Policy)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    url = "http://127.0.0.1:%d" % srv.server_address[1]
    fails = []

    def check(name, got, want):
        if got != want:
            fails.append(f"{name}: refused={got}, expected {want}")

    for cmd in ["git push origin HEAD:main", "git push -q origin abc123:refs/heads/main",
                "scripts/graft-push.sh --from abc a.txt"]:
        check(cmd, run(cmd, url), True)
    if not any("push=1" in p and "lane=gs12-extra-1" in p for p in ASKED):
        fails.append(f"the guard never asked the policy with push=1: {ASKED}")
    check("a feature branch push", run("git push origin feature-x", url), False)
    # A ref that only has main inside its name is not main (12-14).
    check("delete a per-host land-ahead ref", run("git push origin :refs/amux/land-ahead/main@mixpeek-dev", url), False)
    check("a branch named after main", run("git push origin HEAD:main-fix", url), False)
    check("force push to main", run("git push -f origin +HEAD:main", url), True)
    check("a non-push command", run("git log --oneline -3 main", url), False)
    check("no session", run("git push origin HEAD:main", url, session=""), False)
    QUEUE["on"] = False
    check("rule 5 off for the lane", run("git push origin HEAD:main", url), False)
    # A repository with landMergeQueue = enforce: queue stays false, the push
    # and the graft are still refused (mixpeek, 2026-11-29).
    QUEUE["mq"] = True
    for cmd in ["git push origin HEAD:main", "scripts/graft-push.sh --from abc a.txt"]:
        check("merge queue enforce: " + cmd, run(cmd, url), True)
    # The repository is the one the push runs in (mixpeek-research,
    # 2026-12-03): a lane whose cwd is in the enforcing repository pushes a
    # different repository with `git -C`, which has no land.conf.
    import tempfile
    with tempfile.TemporaryDirectory() as enforced, tempfile.TemporaryDirectory() as other:
        enforced, other = os.path.realpath(enforced), os.path.realpath(other)
        QUEUE["mq_tree"] = enforced
        check("enforce, push from its cwd", run("git push origin main", url, cwd=enforced), True)
        check("git -C another repository", run(f"git -C {other} push -u origin main", url, cwd=enforced), False)
        check("git -C quoted", run(f"git -C '{other}' push origin main", url, cwd=enforced), False)
        check("git -C the enforcing repository from elsewhere", run(f"git -C {enforced} push origin HEAD:main", url, cwd=other), True)
        check("git -C with a variable falls back to the cwd", run("git -C $R push origin main", url, cwd=enforced), True)
        check("a commit -C is not a directory", run(f"git -C {other} commit -C HEAD && git push origin main", url, cwd=enforced), True)
        QUEUE["mq_tree"] = None
    QUEUE["mq"] = False
    srv.shutdown()
    check("server down fails open", run("git push origin HEAD:main", "http://127.0.0.1:9"), False)
    for f in fails:
        print("FAIL", f)
    print("land push guard:", "ok" if not fails else f"{len(fails)} failure(s)")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
