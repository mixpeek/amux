"""caddy-aws-alb.caddy with a real Caddy and the real door: what a request through the load balancer
turns into by the time amux, or an app, sees it. Needs CADDY_BIN; without it this prints "not run" and
exits 2, so a missing binary never reads as a pass.

  CADDY_BIN=/usr/bin/caddy python3 cloud/desktop/test_caddy_aws_alb.py
"""
import http.client, http.server, json, os, re, socket, ssl, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
CADDY = os.environ.get("CADDY_BIN", "")
if not os.access(CADDY, os.X_OK):
    print("not run: set CADDY_BIN to a caddy binary"); sys.exit(2)
import test_door_alb as T  # noqa: E402
from cryptography.hazmat.primitives import serialization  # noqa: E402
from cryptography.hazmat.primitives.asymmetric import ec  # noqa: E402

NAME, LINK = "amux.example.test", "0a" * 16
key = ec.generate_private_key(ec.SECP256R1())
pem = key.public_key().public_bytes(serialization.Encoding.PEM, serialization.PublicFormat.SubjectPublicKeyInfo)


def port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


class Echo(http.server.ThreadingHTTPServer):
    """amux (or the apps listener): answers with the request it got."""
    daemon_threads = True

    def __init__(self, name):
        class H(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a): pass

            def do_GET(self):
                if self.path == "/health" or self.path == "/api/identity":
                    code, b = T.amux(self)
                else:
                    code, b = 200, json.dumps({"at": name, "path": self.path, "h": {k.lower(): v for k, v in self.headers.items()}}).encode()
                self.send_response(code); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
            do_POST = do_GET
        super().__init__(("127.0.0.1", 0), H)
        threading.Thread(target=self.serve_forever, daemon=True).start()


keys = T.Stand(lambda r: (200, pem) if r.path == "/" + T.KID else (404, b"no"))
dash, apps = Echo("amux"), Echo("apps")
door = T.Door(keys.url, "http://127.0.0.1:%d" % dash.server_address[1], peers="127.0.0.0/8")   # the load balancer is this machine
tmp = tempfile.mkdtemp(); short = tempfile.mkdtemp(dir="/tmp"); web, app = port(), port()   # a socket path has a length limit


def render(text, trusted="127.0.0.0/8"):
    text = text.replace("@DOMAIN@", NAME).replace("@ALB@", trusted)
    text = text.replace("127.0.0.1:8890", "127.0.0.1:%d" % door.port)
    for real, stand in (("8824", dash), ("8825", apps)):
        text = text.replace("https://127.0.0.1:%s" % real, "127.0.0.1:%d" % stand.server_address[1])
    text = re.sub(r"\n *transport http \{\s*tls_insecure_skip_verify\s*\}", "", text)   # the stand-ins speak plain HTTP
    text = text.replace("/etc/caddy/", tmp + "/").replace("/var/log/caddy/", tmp + "/")
    return re.sub(r":443\b", ":%d" % web, re.sub(r":8443\b", ":%d" % app, text))


def start(trusted):
    for f, to in (("caddy-aws-alb.caddy", "Caddyfile"), ("caddy-public-links.caddy", "amux-public-links.caddy"),
                  ("caddy-apps-origin.caddy", "amux-apps-origin.caddy"), ("caddy-errors.caddy", "amux-errors.caddy")):
        with open(os.path.join(HERE, f)) as src, open(os.path.join(tmp, to), "w") as out:
            out.write(render(src.read(), trusted))
    s = open(tmp + "/Caddyfile").read()
    assert "admin unix//var/lib/caddy/admin.sock" in s, "any process here could reconfigure Caddy at localhost:2019"
    s = s.replace("unix//var/lib/caddy/admin.sock", "unix/%s/a.sock" % short)
    s = s.replace("{\n", "{\n  skip_install_trust\n  storage file_system %s/store\n" % tmp, 1)
    s = s.replace("\n%s {" % NAME, "\nhttps://%s:%d {" % (NAME, web), 1)
    open(tmp + "/Caddyfile", "w").write(s)
    p = subprocess.Popen([CADDY, "run", "--config", tmp + "/Caddyfile", "--adapter", "caddyfile"], stdout=open(tmp + "/caddy.log", "w"), stderr=subprocess.STDOUT)
    for _ in range(100):
        try:
            ask(web, "/_door/health", host="127.0.0.1"); return p   # whatever it answers, it is up
        except (OSError, http.client.HTTPException):
            time.sleep(0.1)
    p.kill(); print(open(tmp + "/caddy.log").read()[-3000:]); sys.exit("caddy did not start")


def ask(p, path, token=None, headers=None, host=None, method="GET", sni=None):
    """As the load balancer connects: TLS, no server name, the certificate not checked."""
    ctx = ssl.create_default_context(); ctx.check_hostname, ctx.verify_mode = False, ssl.CERT_NONE
    raw = ctx.wrap_socket(socket.create_connection(("127.0.0.1", p), timeout=10), server_hostname=sni)
    c = http.client.HTTPConnection("127.0.0.1", p); c.sock = raw
    h = {"Host": host or (NAME if p == web else "%s:%d" % (NAME, app)), **(headers or {})}
    if token:
        h["X-Amzn-Oidc-Data"] = token
    c.request(method, path, headers=h); r = c.getresponse(); b = r.read(); c.close()
    return r.status, b.decode(errors="replace"), r.headers


FORGED = {"X-Amux-Member": "dana-token", "X-Amux-Front-Door-Owner": T.PROOF, "X-Amux-Viewer": "owner", "X-Door-User": "forged@x.com", "X-Door-Person": "forged@x.com",
          "X-Amux-Worker": "forged", "X-Amux-Worker-Token": "forged", "Cookie": "amux_member=forged; AWSELBAuthSessionCookie-0=lb", "Authorization": "Bearer forged",
          "X-Amzn-Oidc-Accesstoken": "access-token", "X-Amzn-Oidc-Identity": "sub", "X-Forwarded-Host": "evil.example", "Forwarded": "host=evil.example"}
n = 0


def check(what, ok, got):
    global n
    if not ok:
        print("FAIL %s: %s" % (what, str(got)[:900])); sys.exit(1)
    n += 1


caddy = start("127.0.0.0/8")
try:
    mode = os.stat(short + "/a.sock").st_mode & 0o777
    check("only Caddy's own user can reconfigure it", mode & 0o077 == 0, oct(mode))
    owner, member = T.statement(key), T.statement(key, {"email": T.MEMBER})
    for p, path in ((web, "/api/sessions"), (web, "/"), (app, "/app/%s/" % LINK), (web, "/PUB/sign/"), (web, "/invite/x"), (web, "/api/x?y=/pub/sign")):
        for tok, h in ((None, {}), (None, FORGED), (T.statement(ec.generate_private_key(ec.SECP256R1())), FORGED)):
            s, b, _ = ask(p, path, tok, h); check("no proof, no entry: %s" % path, s == 401 and '"at"' not in b, (s, b))
    s, b, _ = ask(web, "/api/sessions", owner, FORGED); h = json.loads(b)["h"]
    check("the owner arrives with the door's proof and an empty member cookie", h.get("x-amux-front-door-owner") == T.PROOF and h.get("cookie") == "amux_member=", h)
    check("nothing the client claimed, and no statement or token, reaches amux",
          not any(k.startswith("x-amzn-oidc") for k in h) and "forged" not in b and "evil.example" not in b and "access-token" not in b
          and not {"authorization", "x-amux-member", "x-door-user", "x-door-person", "x-amux-viewer", "x-amux-worker"} & set(h), h)
    check("amux is told the public host", h.get("host") == NAME and h.get("x-forwarded-host") == NAME, h)
    s, b, _ = ask(web, "/api/sessions", member, FORGED); h = json.loads(b)["h"]
    check("a member arrives with their own token and no owner proof", h.get("cookie") == "amux_member=dana-token" and not h.get("x-amux-front-door-owner"), h)
    s, b, _ = ask(web, "/api/x", member, {"X-Amux-Session": "lane"}); check("a lane is prefixed with the person", json.loads(b)["h"]["x-amux-session"] == T.MEMBER + "/lane", b)
    s, b, _ = ask(app, "/app/%s/x" % LINK, member, FORGED); h = json.loads(b)["h"]
    check("the apps origin learns the person from the door alone", h.get("x-door-person") == T.MEMBER and "forged@x.com" not in b, h)
    check("the apps origin gets no statement, token or identity", not any(k.startswith("x-amzn-oidc") for k in h) and not {"x-amux-viewer", "x-amux-member", "authorization"} & set(h), h)
    s, b, _ = ask(app, "/api/sessions", owner); check("the apps port serves apps only", s == 404, (s, b))
    s, b, _ = ask(web, "/pub/%s/" % LINK, owner, FORGED); h = json.loads(b)["h"]
    check("a public path takes no identity from the client", s == 200 and "forged" not in b and "cookie" not in h and not any(k.startswith(("x-amzn-oidc", "x-door")) for k in h) and "x-amux-viewer" not in h, h)
    for path, sent, kept in (("/pub/%s/api/auth/me" % LINK, "Bearer app-token", True), ("/pub/%s/api/auth/me" % LINK, "Basic b3duZXI6eA==", False),
                             ("/pub/%s/" % LINK, "Bearer app-token", False), ("/pub/%s/x/api/y" % LINK, "Bearer app-token", False), ("/pub/sign/api/open", "Bearer app-token", False)):
        s, b, _ = ask(web, path, None, {**FORGED, "Authorization": sent}); h = json.loads(b)["h"]
        check("only an app's API gets a token, and only a bearer one: %s %s" % (path, sent), h.get("authorization") == (sent if kept else None) and "forged" not in b and "cookie" not in h, h)
    for path, to in (("/a/%s" % LINK, "/pub/%s/?" % LINK), ("/a/%s/" % LINK, "/pub/%s/?" % LINK), ("/a/%s/x/y.css?v=2" % LINK, "/pub/%s/x/y.css?v=2" % LINK)):
        s, b, h = ask(web, path); got = {k.lower(): v for k, v in dict(h).items()}.get("location"); check("the short link leads to the public one: %s" % path, s == 302 and got == to, (s, got))
    for path in ("/a/", "/a/demo", "/a/%sf/" % LINK, "/a/%s/%%0d%%0aX:1" % LINK, "/x/a/%s/" % LINK):
        s, b, _ = ask(web, path); check("a short link by exact id only: %s" % path, s in (400, 401, 404), (s, b))
    for path in ("/pub/", "/pub/x", "/pub/sign-in", "/pub/..%2fapi/sessions", "/pub//api/sessions", "/%70ub/sign"):
        s, b, _ = ask(web, path); check("public by exact path only: %s" % path, s in (401, 400, 404) or json.loads(b)["path"].startswith("/pub/sign"), (s, b))
    s, b, _ = ask(web, "/_door/health", host="10.0.1.5"); check("the health check asks by address", s == 200, (s, b))
    s, b, _ = ask(web, "/api/sessions", owner, host="10.0.1.5"); check("any other host name reaches nothing", s == 404, (s, b))
    s, b, _ = ask(web, "/api/x", owner, {"X-Amux-Peer": "6.6.6.6"}); check("the peer is Caddy's word, not the client's", s == 200 and "6.6.6.6" not in b and "x-amux-peer" not in b, (s, b))
    s, b, _ = ask(web, "/_door/login"); check("no password form", s == 404, (s, b))
    s, b, rh = ask(web, "/_door/logout"); check("sign out goes to the provider", s == 302 and rh["Location"] == T.LOGOUT, (s, dict(rh)))
    s, b, _ = ask(web, "/api/x", T.statement(key, {"email": T.STRANGER}), {"X-Forwarded-For": "6.6.6.6, 198.51.100.7"})
    check("a stranger is refused", s == 403, (s, b))
    last = json.loads(door.verdicts().strip().splitlines()[-1])
    check("the address is the one the load balancer appended", last["ip"] == "198.51.100.7", last)
    time.sleep(0.3); logged = open(tmp + "/amux-access.log").read()
    check("requests are logged", '"door_user":"%s"' % T.MEMBER in logged, logged[:600])
    check("no statement or token is written to the log", owner[:60] not in logged and member[:60] not in logged and "access-token" not in logged, "found in the log")
    caddy.terminate(); caddy.wait(timeout=20)
    # Now the load balancer is somewhere else, and this machine is any other machine: a worker calling Caddy.
    caddy = start("10.99.0.0/16")
    said = door.verdicts()
    for p, path in ((web, "/api/sessions"), (web, "/"), (web, "/_door/check"), (web, "/_door/health"), (web, "/pub/%s/" % LINK), (web, "/pub/sign/"), (app, "/app/%s/" % LINK)):
        for h in ({}, {"X-Forwarded-For": "10.99.1.5", "X-Real-IP": "10.99.1.5", "X-Amux-Peer": "10.99.1.5"}):
            s, b, _ = ask(p, path, owner, h); check("a true statement from outside the load balancer's subnets: %s" % path, s == 403 and '"at"' not in b, (s, b))
    s, b, _ = ask(web, "/_door/health", host="10.0.1.5"); check("by address too", s == 403, (s, b))
    check("Caddy stopped them before the door was asked", door.verdicts() == said, door.verdicts()[len(said):])
finally:
    caddy.kill(); door.stop()
print("PASS %d checks (%s)" % (n, subprocess.run([CADDY, "version"], capture_output=True, text=True).stdout.split()[0]))
