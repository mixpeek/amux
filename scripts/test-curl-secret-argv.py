#!/usr/bin/env python3
"""test-curl-secret-argv.py [amux]: no credential reaches curl's command line.

mixpeek-funnel, 2026-12-19: an interrupted `amux subscribe --dry-run` printed the
worker's auth header, because the CLI passed it to curl as an argument and
anything that lists a stalled process prints its argv (so does `ps`, for every
process on the Mac). This runs the real CLI against a server that accepts the
request and never answers, then for each credential path checks:
  - while the request hangs, no process's argv holds the secret;
  - the server still received the header with the secret (it is sent, not dropped);
  - after an interrupt (SIGINT to the process group, as Ctrl-C does) the
    output holds no secret.
"""
import http.server, json, os, shutil, signal, socketserver, subprocess, sys, tempfile, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
AMUX = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "amux")
fails = []


def ok(m):
    print("ok   " + m)


def bad(m):
    print("FAIL " + m)
    fails.append(m[:80])


seen = []  # (path, {header: value}) for each request the server received


class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _any(self):
        n = int(self.headers.get("Content-Length") or 0)
        if n:
            self.rfile.read(n)
        seen.append((self.path, {k.lower(): v for k, v in self.headers.items()}))
        if self.path.startswith(("/api/subscriptions", "/api/lookup/bulk")):
            time.sleep(60)  # the stall: accepted, never answered
            return
        body = b"{}"
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    do_GET = do_POST = do_PATCH = _any


class S(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True


srv = S(("127.0.0.1", 0), H)
port = srv.server_address[1]
threading.Thread(target=srv.serve_forever, daemon=True).start()
tmp = tempfile.mkdtemp(prefix="curl-secret-")


def case(name, secret, header, argv, env_extra):
    home = os.path.join(tmp, name)
    os.makedirs(os.path.join(home, ".amux"))
    with open(os.path.join(home, ".amux", "endpoint.json"), "w") as f:
        json.dump({"canonical_port": port}, f)
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("AMUX_", "CC_", "GIT_", "TRACEPARENT")) and k not in ("TMUX", "TMUX_PANE")}
    env.update(HOME=home, AMUX_URL="http://localhost:%d" % port, AMUX_API="http://localhost:%d" % port,
               AMUX_CURL_RESTART_WAIT="0", AMUX_TRACE="off")
    env.update(env_extra(home))
    seen.clear()
    p = subprocess.Popen([AMUX] + argv, env=env, cwd=home, stdin=subprocess.DEVNULL,
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True)
    deadline = time.time() + 30
    while time.time() < deadline and not any(path.startswith(("/api/subscriptions", "/api/lookup")) for path, _ in seen):
        time.sleep(0.1)
    hit = [h for path, h in seen if path.startswith(("/api/subscriptions", "/api/lookup"))]
    if not hit:
        bad("%s: the request never reached the server" % name)
    else:
        if hit[0].get(header) == secret or secret in (hit[0].get(header) or ""):
            ok("%s: the server receives %s" % (name, header))
        else:
            bad("%s: the server got no %s (%s)" % (name, header, sorted(hit[0])))
        ps = subprocess.run(["ps", "-A", "-ww", "-o", "args="], capture_output=True, text=True).stdout
        if secret in ps:
            bad("%s: the secret is on a command line: %s" % (name, [l for l in ps.splitlines() if secret in l][0][:160]))
        else:
            ok("%s: no command line holds the secret while the request hangs" % name)
    try:
        os.killpg(p.pid, signal.SIGINT)
    except OSError:
        pass
    try:
        out = p.communicate(timeout=20)[0].decode(errors="replace")
    except subprocess.TimeoutExpired:
        os.killpg(p.pid, signal.SIGKILL)
        out = p.communicate()[0].decode(errors="replace")
    if secret in out:
        bad("%s: the interrupted command printed the secret" % name)
    else:
        ok("%s: the interrupted command prints no secret (%d bytes of output)" % (name, len(out)))


def owner_token(home):
    with open(os.path.join(home, ".amux", "auth_token"), "w") as f:
        f.write("owner-bearer-SECRET-2\n")
    return {}


def delegate(home):
    owner_token(home)
    with open(os.path.join(home, "f.txt"), "w") as f:
        f.write("hello\n")
    return {"AMUX_SESSION": "lane-d"}


# A call that skips _curl and hands curl a credential header itself is the same
# leak by another road. The CLI has none; keep it that way.
import re
raw = [(i + 1, l.strip()) for i, l in enumerate(open(AMUX, errors="replace"))
       if re.search(r'(^|[^_])curl [^|]*-H "?[^"]*(token|authorization|cookie|step-up|front-door)[^"]*\$', l, re.I)
       and not l.lstrip().startswith("#")]
if raw:
    bad("a raw curl passes a credential header on its command line: line %d" % raw[0][0])
else:
    ok("no raw curl in the CLI passes a credential header itself")

try:
    case("worker-token", "wtok-SECRET-1", "x-amux-worker-token", ["subscribe", "--dry-run", "a worker goes idle"],
         lambda h: {"AMUX_WORKER_TOKEN": "wtok-SECRET-1", "AMUX_SESSION": "lane-w"})
    case("owner-bearer", "owner-bearer-SECRET-2", "authorization", ["subscribe", "--dry-run", "a worker goes idle"], owner_token)
    case("caller-header", "owner-bearer-SECRET-2", "authorization",
         ["delegate", "read", "--question", "what is in it", "f.txt"], delegate)
finally:
    srv.shutdown()
    shutil.rmtree(tmp, ignore_errors=True)

print(("PASS: curl secret argv" if not fails else "FAIL: curl secret argv (%s)" % "; ".join(fails)))
sys.exit(1 if fails else 0)
