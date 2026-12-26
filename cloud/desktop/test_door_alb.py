"""The door behind an AWS load balancer (door.py, "AWS load balancer mode"): only the load balancer's
own signed statement lets anyone in. The statement is built here the way AWS documents it: ES256, a raw
r || s signature, base64url WITH padding, the claims about the signer in the header. The keys come
from a stand-in for AWS's key endpoint, and amux itself is a stand-in that knows one member. Nothing here
leaves this machine.

  python3 -m unittest cloud/desktop/test_door_alb.py      (needs python3-cryptography)
"""
import base64, hashlib, hmac, http.server, json, os, socket, subprocess, sys, tempfile, threading, time, unittest
import urllib.error, urllib.request

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.asymmetric.utils import decode_dss_signature

HERE = os.path.dirname(os.path.abspath(__file__))
ARN = "arn:aws:elasticloadbalancing:us-east-2:123456789012:loadbalancer/app/example/50dc6c495c0c9188"
CLIENT, ISSUER = "exampleclientid1", "https://cognito-idp.us-east-2.amazonaws.com/us-east-2_Example"
LOGOUT = "https://example.auth.us-east-2.amazoncognito.com/logout?client_id=exampleclientid1&logout_uri=https%3A%2F%2Famux.example.com%2F"
OWNER, MEMBER, REVOKED, STRANGER = "owner@example.com", "dana@example.com", "gone@example.com", "nobody@example.com"
KID, KID2 = "5b7f1c1e-7c2b-4c5a-9f57-0a1b2c3d4e5f", "00000000-1111-2222-3333-444444444444"
PROOF = "owner-proof-secret"
OWN = "51cb05c0-d0c1-705a-faaa-13b1bc810609"   # how Cognito names a person of its own
PEER, CIDRS = "10.9.1.7", ["10.9.1.0/24", "10.9.2.0/24"]   # the load balancer, and the subnets it may be in
# The real door, with one thing changed from outside: where it looks for AWS's keys. The door itself has
# no such setting (test_the_key_address_is_aws_and_nothing_sets_it). The Caddy test also widens the peers,
# since there the load balancer has to be this machine.
RUN = """import ipaddress, os, sys
import door
door.ALB_KEYS_URL = sys.argv[1] + "/%(kid)s"
if sys.argv[2]:
    real, nets = door.alb_config, [ipaddress.ip_network(sys.argv[2])]
    door.alb_config = lambda: {**real(), "alb_cidrs": nets}
sys.argv = ["door.py", "serve"]
door.main()"""


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):
        return None


OPEN = urllib.request.build_opener(NoRedirect)


def b64(b, pad=True):
    s = base64.urlsafe_b64encode(b).decode()
    return s if pad else s.rstrip("=")


def statement(key, claims=None, head=None, pad=True, drop=(), signer=None):
    now = int(time.time())
    h = {"alg": "ES256", "kid": KID, "signer": ARN, "iss": ISSUER, "client": CLIENT, "exp": now + 120, **(head or {})}
    c = {"sub": "abc", "email": OWNER, "email_verified": "true", "username": OWN, "exp": now + 120, "iss": ISSUER, **(claims or {})}
    for k in drop:
        h.pop(k, None), c.pop(k, None)
    msg = "%s.%s" % (b64(json.dumps(h).encode(), pad), b64(json.dumps(c).encode(), pad))
    if signer:
        return "%s.%s" % (msg, b64(signer(msg.encode()), pad))
    r, s = decode_dss_signature(key.sign(msg.encode(), ec.ECDSA(hashes.SHA256())))
    return "%s.%s" % (msg, b64(r.to_bytes(32, "big") + s.to_bytes(32, "big"), pad))


class Stand(http.server.ThreadingHTTPServer):
    """One stand-in server: `answers` maps a path to (status, body), and `asked` lists the paths."""
    daemon_threads = True

    def __init__(self, answer):
        self.asked, self.answer = [], answer

        class H(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_GET(self):
                self.server.asked.append(self.path)
                code, body = self.server.answer(self)
                self.send_response(code)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
        super().__init__(("127.0.0.1", 0), H)
        self.url = "http://127.0.0.1:%d" % self.server_address[1]
        threading.Thread(target=self.serve_forever, daemon=True).start()


def amux(req):
    if req.path == "/health":
        return 200, b'{"commit":"abc123"}'
    ok = req.headers.get("Cookie") == "amux_member=dana-token"
    return 200, json.dumps({"is_local_member": ok}).encode()


class Door:
    def __init__(self, keys_url, amux_url, cfg="default", mode="alb", extra=None, peers=""):
        self.tmp = tempfile.mkdtemp()
        s = socket.socket(); s.bind(("127.0.0.1", 0)); self.port = s.getsockname()[1]; s.close()
        etc = self.etc = os.path.join(self.tmp, "etc"); os.makedirs(etc)

        def put(n, t):
            with open(os.path.join(etc, n), "w") as f:
                f.write(t)
        put("secret", "door-test-secret"); put("proof", PROOF); put("joined", "")
        put("members", "%s dana-token\n%s old-token\n" % (MEMBER, REVOKED))
        # A password account left on the host: it must open nothing in this mode.
        put("users", subprocess.run([sys.executable, os.path.join(HERE, "door.py"), "hash", "left@example.com"],
                                    input="left-password-1\n", capture_output=True, text=True, check=True).stdout)
        if cfg == "default":
            cfg = {"alb_arn": ARN, "client_id": CLIENT, "issuer": ISSUER, "region": "us-east-2", "logout_url": LOGOUT,
                   "alb_cidrs": CIDRS, "owners": ["Owner@Example.com"]}
        if cfg is not None:
            put("alb.json", cfg if isinstance(cfg, str) else json.dumps(cfg))
        e = lambda n: os.path.join(etc, n)
        self.env = dict(os.environ, DOOR_PORT=str(self.port), DOOR_USERS=e("users"), DOOR_SECRET=e("secret"), DOOR_MEMBERS=e("members"),
                        DOOR_JOINED=e("joined"), DOOR_FLEET_ENV=e("none"), DOOR_ENTRY=e("none"), DOOR_ACTIVITY=e("activity.json"),
                        DOOR_UPDATE_STATUS=e("status.json"), DOOR_TOTP=e("totp"), DOOR_ALLOWLIST=e("allowlist.json"), DOOR_OWNER_PROOF=e("proof"),
                        DOOR_AMUX_URL=amux_url, DOOR_ALB=e("alb.json"), DOOR_MODE=mode)
        self.env.update(extra or {})
        self.log = os.path.join(self.tmp, "door.log")
        with open(self.log, "w") as out:
            self.proc = subprocess.Popen([sys.executable, "-c", RUN, keys_url, peers], cwd=HERE, env=self.env, stdout=out, stderr=subprocess.STDOUT)
        for _ in range(200):
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=0.2).close(); break
            except OSError:
                time.sleep(0.05)

    def stop(self):
        self.proc.terminate(); self.proc.wait(timeout=10)

    def verdicts(self):
        with open(self.log) as f:
            return f.read()

    def get(self, path="/_door/check", token=None, headers=None, data=None, uri="/api/sessions", method="GET"):
        h = {"X-Real-IP": "203.0.113.5", "X-Amux-Peer": PEER, "X-Forwarded-Uri": uri, "X-Forwarded-Method": method, **(headers or {})}
        if token is not None:
            h["X-Amzn-Oidc-Data"] = token
        r = urllib.request.Request("http://127.0.0.1:%d%s" % (self.port, path), data=data, headers=h)
        try:
            with OPEN.open(r, timeout=15) as resp:
                return resp.status, resp.headers, resp.read().decode(errors="replace")
        except urllib.error.HTTPError as e:
            return e.code, e.headers, e.read().decode(errors="replace")


class Base(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.key, cls.rogue = ec.generate_private_key(ec.SECP256R1()), ec.generate_private_key(ec.SECP256R1())
        pem = cls.pem = cls.key.public_key().public_bytes(serialization.Encoding.PEM, serialization.PublicFormat.SubjectPublicKeyInfo)
        cls.keys = Stand(lambda r: (200, pem) if r.path == "/" + KID else (404, b"no"))
        cls.amux = Stand(amux)
        cls.d = Door(cls.keys.url, cls.amux.url)

    @classmethod
    def tearDownClass(cls):
        cls.d.stop(); cls.keys.shutdown(); cls.amux.shutdown()

    def refused(self, token, code=401, reason=None, **kw):
        for path in ("/_door/check", "/_door/ipcheck"):
            status, h, body = self.d.get(path, token, **kw)
            self.assertEqual(status, code, "%s: %s" % (path, body))
            for name in ("X-Amux-Member", "X-Amux-Front-Door-Owner", "X-Door-User", "X-Door-Person", "WWW-Authenticate"):
                self.assertIsNone(h.get(name), "%s answered %s" % (path, name))
            self.assertNotIn(PROOF, body)
        if reason:
            self.assertIn(reason, self.d.verdicts().strip().splitlines()[-1])


class Good(Base):
    def test_the_owner_and_a_member_come_in_as_themselves(self):
        status, h, _ = self.d.get(token=statement(self.key))
        self.assertEqual(status, 200)
        self.assertEqual((h["X-Door-User"], h["X-Amux-Member"], h["X-Amux-Front-Door-Owner"], h["X-Door-Person"]), (OWNER, "", PROOF, "owner"))
        # Verified as a boolean, the address in another case, no padding: all things a provider may send.
        status, h, _ = self.d.get(token=statement(self.key, {"email": "Dana@Example.com", "email_verified": True}, pad=False))
        self.assertEqual(status, 200)
        self.assertEqual((h["X-Door-User"], h["X-Amux-Member"], h["X-Amux-Front-Door-Owner"], h["X-Door-Person"]), (MEMBER, "dana-token", "", MEMBER))
        self.assertIsNone(h["Set-Cookie"], "this door hands out no session of its own")

    def test_the_apps_origin_asks_for_the_same_statement_and_gets_no_secret(self):
        status, h, _ = self.d.get("/_door/ipcheck", statement(self.key))
        self.assertEqual((status, h["X-Door-Person"]), (200, "owner"))
        self.assertIsNone(h.get("X-Amux-Front-Door-Owner"))
        status, h, _ = self.d.get("/_door/ipcheck", statement(self.key, {"email": MEMBER}))
        self.assertEqual((status, h["X-Door-Person"], h.get("X-Amux-Member")), (200, MEMBER, None))

    def test_the_padding_is_really_there_and_the_key_is_fetched_once(self):
        t = statement(self.key, {"name": "a"})
        self.assertTrue(any("=" in p for p in t.split(".")), "the load balancer pads; a test that never does proves nothing")
        self.keys.asked.clear()
        d = Door(self.keys.url, self.amux.url)
        try:
            out = []
            ts = [threading.Thread(target=lambda: out.append(d.get(token=t)[0])) for _ in range(20)]
            [x.start() for x in ts]; [x.join() for x in ts]
            self.assertEqual(out, [200] * 20)
            self.assertEqual(self.keys.asked, ["/" + KID])
        finally:
            d.stop()


class Refused(Base):
    def test_no_statement_and_the_old_ways_in(self):
        self.refused(None, reason="no statement")
        basic = {"Authorization": "Basic " + base64.b64encode(b"left@example.com:left-password-1").decode()}
        self.refused(None, headers=basic)
        # A valid cookie of the password door, made with this host's own secret.
        made = subprocess.run([sys.executable, "-c", "import door; print(door.make_cookie('left@example.com')); print(door.device_cookie('left@example.com')[1].split(';')[0])"],
                              env=dict(self.d.env, DOOR_MODE="", DOOR_ALB="/none"), cwd=HERE, capture_output=True, text=True, check=True).stdout.split()
        self.refused(None, headers={"Cookie": "amux_door=%s; amux_door_view=%s; %s" % (made[0], made[0], made[1])})
        self.refused(None, headers={"Cookie": "amux_door_view=" + made[0]}, uri="/api/file/raw-path/x")
        for path in ("/_door/login", "/_door/join?invite=x", "/_door/enter?t=x", "/_door/refresh", "/_door/allowlist", "/_door/report", "/_door/status"):
            self.assertEqual(self.d.get(path)[0], 404, path)
        for path in ("/_door/login", "/_door/join", "/_door/allowlist"):
            status, h, _ = self.d.get(path, data=b"username=left@example.com&password=left-password-1&next=/")
            self.assertEqual((status, h.get("Set-Cookie")), (404, None), path)

    def test_a_statement_from_or_for_something_else(self):
        for head, why in (({"signer": ARN.replace("50dc", "50dd")}, "another load balancer"), ({"client": "anotherclient99"}, "another client"),
                          ({"iss": ISSUER + "2"}, "another issuer"), ({"exp": int(time.time()) - 1}, "expired"), ({"exp": "9999999999"}, "expired"),
                          ({"exp": True}, "expired"), ({"exp": float("nan")}, "expired"), ({"exp": None}, "expired")):
            self.refused(statement(self.key, head=head), reason=why)
        self.refused(statement(self.key, {"iss": ISSUER + "2"}), reason="another issuer in the claims")
        for field, why in (("signer", "another load balancer"), ("client", "another client"), ("exp", "expired"), ("kid", "key id"), ("alg", "alg")):
            self.refused(statement(self.key, drop=(field,)), reason=why)

    def test_the_algorithm_is_never_the_tokens_choice(self):
        t = statement(self.key, head={"alg": "none"}, signer=lambda m: b"")
        self.refused(t, reason="alg is not ES256")
        self.refused(t.rsplit(".", 1)[0] + ".", reason="alg is not ES256")
        # The classic: HMAC keyed with the public key, which anyone can fetch.
        self.refused(statement(self.key, head={"alg": "HS256"}, signer=lambda m: hmac.new(self.pem, m, hashlib.sha256).digest()), reason="alg is not ES256")
        self.refused(statement(self.key, signer=lambda m: hmac.new(self.pem, m, hashlib.sha256).digest()), reason="signature is not 64 bytes")
        # A signature in the other encoding, and the all-zero one.
        self.refused(statement(self.key, signer=lambda m: self.key.sign(m, ec.ECDSA(hashes.SHA256()))), reason="signature is not 64 bytes")
        self.refused(statement(self.key, signer=lambda m: b"\0" * 64), reason="bad signature")

    def test_a_changed_statement_or_another_key(self):
        self.refused(statement(self.rogue), reason="bad signature")
        h, c, s = statement(self.key, {"email": MEMBER}).split(".")
        other = b64(json.dumps({"email": OWNER, "email_verified": "true", "iss": ISSUER}).encode())
        self.refused("%s.%s.%s" % (h, other, s), reason="bad signature")
        self.refused("%s.%s.%s" % (h, c.rstrip("=") + ("" if c.endswith("=") else "="), s))   # the padding is part of what was signed
        for bad in ("", "a.b", "a.b.c.d", "!!.b.c", "e30.e30.e30", "W10.e30.e30", "x" * 20000):
            self.refused(bad)

    def test_two_statements_are_one_too_many(self):
        s = socket.create_connection(("127.0.0.1", self.d.port)); t = statement(self.key)
        s.sendall(("GET /_door/check HTTP/1.0\r\nX-Amux-Peer: 10.9.1.7\r\nX-Amzn-Oidc-Data: %s\r\nX-Amzn-Oidc-Data: %s\r\n\r\n" % (t, t)).encode())
        self.assertIn(b" 401 ", s.recv(200)); s.close()

    def test_a_true_statement_from_anywhere_but_the_load_balancer(self):
        t = statement(self.key)
        for peer in ("127.0.0.1", "::1", "10.9.3.7", "10.9.0.255", "203.0.113.5", "", "10.9.1.7, 127.0.0.1", "10.9.1.0/24", "localhost", "::ffff:10.9.1.7"):
            self.refused(t, code=403, reason="door_alb_peer_refused", headers={"X-Amux-Peer": peer})
        self.assertEqual(self.d.get(token=t, headers={"X-Amux-Peer": "10.9.2.200"})[0], 200, "its other subnet")
        for lines in ("", "X-Amux-Peer: 10.9.1.7\r\nX-Amux-Peer: 10.9.1.7\r\n"):   # not said, and said twice
            s = socket.create_connection(("127.0.0.1", self.d.port))
            s.sendall(("GET /_door/check HTTP/1.0\r\n%sX-Amzn-Oidc-Data: %s\r\n\r\n" % (lines, t)).encode())
            self.assertIn(b" 403 ", s.recv(200)); s.close()

    def test_the_key_address_is_aws_and_nothing_sets_it(self):
        out = subprocess.run([sys.executable, "-c", "import door; print(door.ALB_KEYS_URL % {'region': 'us-east-2', 'kid': 'K'})"], cwd=HERE, capture_output=True, text=True,
                             env=dict(self.d.env, DOOR_ALB_KEYS_URL="http://evil.example/%(kid)s", ALB_KEYS_URL="http://evil.example/")).stdout.strip()
        self.assertEqual(out, "https://public-keys.auth.elb.us-east-2.amazonaws.com/K")

    def test_the_person(self):
        for drop in (("email",), ("email_verified",)):
            self.refused(statement(self.key, drop=drop))
        for v in (False, "false", "True", 1, None, "yes"):
            self.refused(statement(self.key, {"email_verified": v}), reason="email is not verified")
        for v in (None, 5, "owner", "a@b\nX-Amux-Member: x", "owner@example.com, x@y.z", "<b>@x.com"):
            self.refused(statement(self.key, {"email": v}), reason="no email")
        self.refused(statement(self.key, {"email": STRANGER}), code=403, reason="door_alb_not_a_member")
        self.refused(statement(self.key, {"email": "left@example.com"}), code=403)
        self.refused(statement(self.key, {"email": REVOKED}), code=403, reason="door_member_revoked")
        status, h, body = self.d.get(token=statement(self.key, {"email": STRANGER}), headers={"Accept": "text/html"})
        self.assertEqual(status, 403)
        self.assertIn("href='/_door/logout'", body)

    def test_headers_a_client_adds_name_nobody(self):
        forged = {"X-Amux-Member": "dana-token", "X-Amux-Front-Door-Owner": PROOF, "X-Door-User": OWNER, "X-Door-Person": "owner"}
        self.refused(None, headers=forged)
        self.refused(statement(self.key, {"email": STRANGER}), code=403, headers=forged)
        # Let in as a member, every one of those names is still answered, so Caddy overwrites them all.
        status, h, _ = self.d.get(token=statement(self.key, {"email": MEMBER}), headers=forged)
        self.assertEqual((status, h["X-Door-User"], h["X-Amux-Member"], h["X-Amux-Front-Door-Owner"]), (200, MEMBER, "dana-token", ""))

    def test_another_site_changes_nothing(self):
        t = statement(self.key)
        for site in ("cross-site", "same-site"):
            self.assertEqual(self.d.get(token=t, headers={"Sec-Fetch-Site": site}, method="POST")[0], 403)
            self.assertEqual(self.d.get(token=t, headers={"Sec-Fetch-Site": site, "Upgrade": "websocket"})[0], 403)
            self.assertEqual(self.d.get(token=t, headers={"Sec-Fetch-Site": site})[0], 200)
        self.assertEqual(self.d.get(token=t, headers={"Sec-Fetch-Site": "same-origin"}, method="POST")[0], 200)

    def test_a_key_id_that_is_not_one(self):
        self.keys.asked.clear()
        for kid in ("../../evil", "http://evil.example/", KID.upper(), KID + "/x", KID + "\n", "", 7, None, [KID]):
            self.refused(statement(self.key, head={"kid": kid}), reason="key id")
        self.assertEqual(self.keys.asked, [], "a malformed key id reached the network")
        self.refused(statement(self.key, head={"kid": KID2}), reason="key fetch failed")


class Company(Base):
    """The customer's own identity provider, passed on by Cognito, may speak for its own domains and no other."""
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        cls.d.stop()
        cls.cfg = {"alb_arn": ARN, "client_id": CLIENT, "issuer": ISSUER, "region": "us-east-2", "logout_url": LOGOUT, "alb_cidrs": CIDRS, "owners": ["owner@provider.example"],
                   "company": {"name": "Company", "domains": ["Example.com"]}}
        cls.d = Door(cls.keys.url, cls.amux.url, cls.cfg)

    def test_its_own_people_come_in(self):
        self.assertEqual(self.d.get(token=statement(self.key, {"email": MEMBER, "username": "company_9f3"}))[0], 200)

    def test_it_cannot_sign_in_as_somebody_elses(self):
        for user in ("Company_x", "company_x", "COMPANY_owner@provider.example"):
            for mail in ("owner@provider.example", "x@example.com.evil.test", "x@sub.example.com", "x@notexample.com"):
                self.refused(statement(self.key, {"email": mail, "username": user}), reason="outside its own domains")
        # The same owner with an account of our own still comes in.
        self.assertEqual(self.d.get(token=statement(self.key, {"email": "owner@provider.example", "username": OWN}))[0], 200)

    def test_a_statement_that_does_not_say_who_signed_them_in(self):
        self.refused(statement(self.key, {"email": MEMBER}, drop=("username",)), reason="no username")
        self.refused(statement(self.key, {"email": MEMBER, "username": ["x"]}), reason="no username")

    def test_the_owner_never_comes_in_through_the_company(self):
        d = Door(self.keys.url, self.amux.url, dict(self.cfg, owners=["owner@example.com"]))
        try:
            status, h, body = d.get(token=statement(self.key, {"email": OWNER, "username": "Company_9f3"}), headers={"Accept": "text/html"})
            self.assertEqual((status, h.get("X-Amux-Front-Door-Owner")), (403, None)); self.assertIn("not with the company", str(body))
            self.assertIn("door_alb_owner_through_company", d.verdicts())
            self.assertEqual(d.get(token=statement(self.key, {"email": OWNER}))[1]["X-Door-Person"], "owner")
        finally:
            d.stop()

    def test_a_provider_this_server_was_not_told_about(self):
        for user in ("Other_9f3", "Companyx_9f3", "abc", OWN.upper() + "_x", OWN + "\n", "Company"):
            self.refused(statement(self.key, {"email": MEMBER, "username": user}), reason="does not know vouched")
        d = Door(self.keys.url, self.amux.url)   # no company at all: the pool was changed and this file was not
        try:
            self.assertEqual(d.get(token=statement(self.key, {"email": MEMBER, "username": "Company_9f3"}))[0], 401)
            self.assertEqual(d.get(token=statement(self.key, {"email": MEMBER}))[0], 200)
        finally:
            d.stop()

    def test_signing_out_ends_every_sign_in_of_that_person(self):
        asked, path = [], os.path.join(tempfile.mkdtemp(), "door")
        s = socket.socket(socket.AF_UNIX); s.bind(path); s.listen(4)

        def people():
            while True:
                c, _ = s.accept()
                with c:
                    asked.append(json.loads(c.makefile("rb").readline())); c.sendall(b'{"ok": true}\n')
        threading.Thread(target=people, daemon=True).start()
        d = Door(self.keys.url, self.amux.url, extra={"DOOR_PEOPLE": path}); gone = Door(self.keys.url, self.amux.url, extra={"DOOR_PEOPLE": path + "-none"})
        try:
            t = statement(self.key, {"email": MEMBER})
            self.assertEqual(d.get("/_door/logout", token=t)[0], 302); self.assertEqual(asked, [{"op": "signed_out", "email": MEMBER}])
            for kw in ({}, {"token": t[:-6] + "AAAA=="}, {"token": t, "headers": {"X-Amux-Peer": "127.0.0.1"}}, {"token": t, "headers": {"Sec-Fetch-Site": "cross-site"}}):
                self.assertEqual(d.get("/_door/logout", **kw)[0], 302, kw)
            self.assertEqual(len(asked), 1, "somebody who proved nothing, or another page, ended their sign-ins")
            self.assertEqual(gone.get("/_door/logout", token=t)[0], 302); self.assertIn("door_alb_signed_out_here_only", gone.verdicts())
        finally:
            d.stop(); gone.stop()

    def test_an_unverified_company_address(self):
        self.refused(statement(self.key, {"email": MEMBER, "username": "Company_x", "email_verified": "false"}), reason="not verified")

    def test_a_company_with_no_domains_closes_the_door(self):
        for co in ({"name": "Company"}, {"name": "Company", "domains": []}, {"name": "Company", "domains": ["*"]}, {"name": "", "domains": ["example.com"]}, "Company", {"name": "Company", "domains": "example.com"}):
            d = Door(self.keys.url, self.amux.url, dict(self.cfg, company=co))
            try:
                self.assertEqual(d.get(token=statement(self.key, {"email": MEMBER}))[0], 503, co)
            finally:
                d.stop()


class Closed(Base):
    def with_door(self, *a, **k):
        d = Door(*a, **k); self.addCleanup(d.stop); return d

    def test_the_key_endpoint_down_wrong_or_slow(self):
        s = socket.socket(); s.bind(("127.0.0.1", 0)); down = "http://127.0.0.1:%d" % s.getsockname()[1]; s.close()
        d = self.with_door(down, self.amux.url)
        self.assertEqual(d.get(token=statement(self.key))[0], 401)
        self.assertIn("key fetch failed", d.verdicts())
        rsa_like = Stand(lambda r: (200, b"-----BEGIN PUBLIC KEY-----\nnot a key\n-----END PUBLIC KEY-----\n"))
        self.assertEqual(self.with_door(rsa_like.url, self.amux.url).get(token=statement(self.key))[0], 401)
        p384 = ec.generate_private_key(ec.SECP384R1()).public_key().public_bytes(serialization.Encoding.PEM, serialization.PublicFormat.SubjectPublicKeyInfo)
        d = self.with_door(Stand(lambda r: (200, p384)).url, self.amux.url)
        self.assertEqual(d.get(token=statement(self.key))[0], 401)
        self.assertIn("not a P-256 key", d.verdicts())
        d = self.with_door(Stand(lambda r: (time.sleep(8), (200, self.pem))[1]).url, self.amux.url)
        t0 = time.time()
        self.assertEqual(d.get(token=statement(self.key))[0], 401)
        self.assertLess(time.time() - t0, 6, "a slow key endpoint held the request")

    def test_the_key_fetches_are_bounded(self):
        keys = Stand(lambda r: (404, b"no")); d = self.with_door(keys.url, self.amux.url)
        for i in range(60):
            self.assertEqual(d.get(token=statement(self.key, head={"kid": "%08x-0000-0000-0000-000000000000" % i}))[0], 401)
        self.assertEqual(len(keys.asked), 20)

    def test_a_config_that_is_missing_or_wrong_closes_the_door(self):
        good = {"alb_arn": ARN, "client_id": CLIENT, "issuer": ISSUER, "region": "us-east-2", "logout_url": LOGOUT, "alb_cidrs": CIDRS, "owners": [OWNER]}
        bad = [None, "", "{", "[]", "{}"] + [{k: v for k, v in good.items() if k != gone} for gone in good]
        bad += [{**good, "owners": []}, {**good, "owners": "x@y.z"}, {**good, "owners": ["x"]}, {**good, "alb_arn": "*"}, {**good, "region": "us-west-2"},
                {**good, "region": "evil.example/x"}, {**good, "issuer": "http://x"}, {**good, "client_id": ""},
                {**good, "alb_cidrs": []}, {**good, "alb_cidrs": "10.9.1.0/24"}, {**good, "alb_cidrs": ["0.0.0.0/0"]}, {**good, "alb_cidrs": ["127.0.0.1/32"]}, {**good, "alb_cidrs": ["x"]}]
        for cfg in bad:
            d = Door(self.keys.url, self.amux.url, cfg=cfg)
            try:
                self.assertEqual(d.get(token=statement(self.key))[0], 503, cfg)
                self.assertEqual(d.get("/_door/ipcheck", statement(self.key))[0], 503, cfg)
                self.assertEqual(d.get("/_door/health")[0], 503, cfg)
                self.assertEqual(d.get("/_door/login")[0], 404, cfg)
                self.assertEqual(d.get("/_door/login", data=b"username=left@example.com&password=left-password-1")[0], 404, cfg)
                self.assertIn("door_alb_config_invalid", d.verdicts())
            finally:
                d.stop()
        # The file alone turns the mode on, whatever the unit says.
        d = self.with_door(self.keys.url, self.amux.url, cfg="{", mode="")
        self.assertEqual((d.get()[0], d.get("/_door/login")[0]), (503, 404))

    def test_the_owner_waits_for_the_proof_and_is_never_guessed(self):
        d = self.with_door(self.keys.url, self.amux.url, extra={"DOOR_OWNER_PROOF": "/none"})
        self.assertEqual(d.get(token=statement(self.key))[0], 503)
        self.assertIn("door_alb_owner_proof_missing", d.verdicts())

    def test_health_logout_and_the_check_command(self):
        self.assertEqual(self.d.get("/_door/health")[0], 200)
        down = self.with_door(self.keys.url, "http://127.0.0.1:9")
        self.assertEqual(down.get("/_door/health")[0], 503)
        status, h, _ = self.d.get("/_door/logout")
        self.assertEqual((status, h["Location"]), (302, LOGOUT))
        gone = h.get_all("Set-Cookie")
        self.assertEqual([c.split("=")[0] for c in gone], ["AWSELBAuthSessionCookie-%d" % i for i in range(4)])
        self.assertTrue(all("Max-Age=0" in c and "Path=/;" in c for c in gone))
        run = lambda env: subprocess.run([sys.executable, os.path.join(HERE, "door.py"), "alb-check"], env=env, capture_output=True, text=True)
        self.assertIn("alb-check ok", run(self.d.env).stdout)
        self.assertNotEqual(run(dict(self.d.env, DOOR_ALB="/none")).returncode, 0)


class Off(Base):
    def test_a_host_without_the_load_balancer_ignores_the_statement(self):
        d = Door(self.keys.url, self.amux.url, cfg=None, mode="")
        try:
            self.assertEqual(d.get(token=statement(self.key))[0], 401)
            self.assertEqual(d.get("/_door/login")[0], 200, "the password form is still there")
            status, h, _ = d.get("/_door/ipcheck")
            self.assertEqual((status, h["X-Door-Person"]), (200, ""))
        finally:
            d.stop()


if __name__ == "__main__":
    unittest.main()
