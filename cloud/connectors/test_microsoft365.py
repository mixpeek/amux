#!/usr/bin/env python3
"""microsoft365.py against a stand-in for Microsoft Graph that checks what the real one checks: the signed
certificate, one site, one mailbox, and that a token is not sent where it does not belong. It also slows down,
forgets its place and refuses, as the real one does. Run: python3 cloud/connectors/test_microsoft365.py"""
import base64, email, email.message, email.policy, http.server, importlib.util, json, os, shutil, socket, subprocess, sys, tempfile, threading, time, unittest, urllib.error, urllib.parse, urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("m365", HERE / "microsoft365.py")
M = importlib.util.module_from_spec(spec); spec.loader.exec_module(M)
TENANT, CLIENT, BOX, OTHER = "11111111-2222-3333-4444-555555555555", "app-1", "turnover@acme.example", "ceo@acme.example"


class Fake:
    """A tenant with one site, one library and two mailboxes, of which the app was given one."""
    def __init__(self, cert):
        self.cert, self.files, self.log, self.mail, self.sent, self.mode, self.n, self.sessions, self.jti = cert, {}, [], [], [], {}, 0, {}, set()
        fake = self

        class H(http.server.BaseHTTPRequestHandler):
            def go(self):
                n = int(self.headers.get("Content-Length") or 0); body = self.rfile.read(n) if n else b""
                u = urllib.parse.urlparse(self.path); path = urllib.parse.unquote(u.path); auth = self.headers.get("Authorization", "")
                fake.log.append((self.command, path, u.query, bool(auth)))
                code, d, h = fake.answer(self.command, path, u.query, body, auth, self.headers)
                b = d if isinstance(d, bytes) else json.dumps(d).encode()
                self.send_response(code); [self.send_header(k, v) for k, v in h.items()]; self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
            do_GET = do_POST = do_PUT = go
            def log_message(self, *a): pass
        self.srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H); threading.Thread(target=self.srv.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.srv.server_address[1]}"

    def add(self, path, data, item=None):
        self.n += 1; item = item or f"item{self.n}"
        self.files[item] = {"id": item, "path": path, "data": data, "seq": self.n, "gone": False}
        return self.files[item]

    def view(self, f, dl=False):
        d, _, name = f["path"].rpartition("/")
        if f["gone"]: return {"id": f["id"], "name": name, "deleted": {"state": "deleted"}}
        v = {"id": f["id"], "name": name, "size": len(f["data"]), "cTag": f"c{f['seq']}", "file": {}, "parentReference": {"path": f"/drives/d1/root:/{urllib.parse.quote(d)}"}}
        if dl: v["@microsoft.graph.downloadUrl"] = f"{self.url}/download/{f['id']}"
        return v

    def verify(self, form):
        from cryptography import x509
        from cryptography.hazmat.primitives import hashes
        from cryptography.hazmat.primitives.asymmetric import padding
        h, b, s = form["client_assertion"][0].split("."); un = lambda x: base64.urlsafe_b64decode(x + "=" * (-len(x) % 4))
        c = x509.load_pem_x509_certificate(self.cert); head, claims = json.loads(un(h)), json.loads(un(b))
        c.public_key().verify(un(s), f"{h}.{b}".encode(), padding.PSS(padding.MGF1(hashes.SHA256()), 32), hashes.SHA256())
        assert head["alg"] == "PS256" and un(head["x5t#S256"]) == c.fingerprint(hashes.SHA256()) and claims["iss"] == claims["sub"] == CLIENT
        assert claims["aud"].endswith(f"/{TENANT}/oauth2/v2.0/token") and claims["exp"] > time.time() and claims["jti"] not in self.jti
        self.jti.add(claims["jti"])

    def answer(self, m, path, qs, body, auth, headers):
        no = lambda c, t: (c, {"error": {"code": "x", "message": t}}, {})
        if path == f"/{TENANT}/oauth2/v2.0/token":
            try: self.verify(urllib.parse.parse_qs(body.decode()))
            except Exception as e: return 401, {"error": "invalid_client", "error_description": f"AADSTS700027 {type(e).__name__}"}, {}
            return 200, {"access_token": "tok", "expires_in": 3600}, {}
        if path.startswith("/download/"):
            assert not auth, "the token went to a download address"
            return 200, self.files[path.split("/")[-1]]["data"], {}
        if path.startswith("/session/"):
            assert not auth, "the token went to an upload address"
            s = self.sessions[path.split("/")[-1]]; s["data"] += body
            a, _, total = headers["Content-Range"][6:].partition("/")
            assert int(a.split("-")[0]) == len(s["data"]) - len(body)
            return (201, self.view(self.add(s["path"], s["data"])), {}) if len(s["data"]) == int(total) else (202, {}, {})
        if auth != "Bearer tok": return no(401, "no token")
        if self.mode.get("slow"):
            self.mode["slow"] -= 1; return 429, {"error": {"message": "slow down"}}, {"Retry-After": "0"}
        if path == "/g/sites/acme.example:/sites/Ops": return 200, {"id": "s1"}, {}
        if path.startswith("/g/sites/") and path != "/g/sites/s1/drives": return no(403, "Access denied")
        if path == "/g/sites/s1/drives": return 200, {"value": [{"id": "d0", "name": "Site Assets"}, {"id": "d1", "name": "Documents"}]}, {}
        if path.startswith("/g/drives/d1/"):
            rest = path[len("/g/drives/d1/"):]
            if rest.endswith("/content") and m == "PUT":
                if self.mode.get("full"): return no(507, "quota")
                if rest.startswith("items/"):
                    f = self.files[rest.split("/")[1]]; return 200, self.view(self.add(f["path"], body, f["id"])), {}
                p = rest[len("root:/"):-len(":/content")]
                while any(f["path"] == p and not f["gone"] for f in self.files.values()): p = p.replace(".", " 1.", 1)
                assert "conflictBehavior=rename" in qs
                return 201, self.view(self.add(p, body)), {}
            if rest.endswith("/createUploadSession"):
                k = f"u{len(self.sessions)}"; self.sessions[k] = {"path": rest[len("root:/"):-len(":/createUploadSession")], "data": b""}
                return 200, {"uploadUrl": f"{self.url}/session/{k}"}, {}
            if rest.endswith(":/delta") or rest == "deltaq":
                q = urllib.parse.parse_qs(qs); folder, since = (rest[len("root:/"):-len(":/delta")], 0) if rest != "deltaq" else (q["f"][0], int(q["s"][0]))
                if since and self.mode.pop("forgot", None): return no(410, "resync required")
                ch = sorted((f for f in self.files.values() if f["path"].startswith(folder + "/") and f["seq"] > since), key=lambda f: f["seq"])
                page, more = ch[:2], len(ch) > 2; last = page[-1]["seq"] if page else max(since, 1)
                link = f"{self.url}/g/drives/d1/deltaq?" + urllib.parse.urlencode({"f": folder, "s": last})
                return 200, {"value": [self.view(f, True) for f in page] + [self.view(f) for f in self.mode.get("extra", [])], ("@odata.nextLink" if more else "@odata.deltaLink"): link}, {}
            if rest.startswith("root:/"): return 200, {"name": rest.rstrip(":").split("/")[-1]}, {}
        if path.startswith("/g/users/"):
            box, rest = path[len("/g/users/"):].split("/", 1)
            if box != BOX: return no(403, "Access is denied. Check credentials and try again.")
            if rest == "mailFolders/inbox": return 200, {"displayName": "Inbox"}, {}
            if rest == "mailFolders/inbox/messages/delta":
                since = int((urllib.parse.parse_qs(qs).get("s") or ["0"])[0])
                return 200, {"value": self.mail[since:], "@odata.deltaLink": f"{self.url}/g/users/{BOX}/mailFolders/inbox/messages/delta?s={len(self.mail)}"}, {}
            if rest.endswith("/attachments"):
                return 200, {"value": [{"@odata.type": "#microsoft.graph.fileAttachment", "name": "../../evil.sh", "size": 3, "contentType": "text/plain", "contentBytes": base64.b64encode(b"abc").decode()},
                                       {"@odata.type": "#microsoft.graph.itemAttachment", "name": "a meeting", "size": 3}]}, {}
            if rest == "sendMail" or rest.endswith("/reply"):
                if self.mode.get("sendfail"): return no(self.mode["sendfail"], "nope")
                if headers["Content-Type"] == "text/plain":
                    if len(body) > 3 * 1024 * 1024: return no(413, "too large")
                    self.sent.append(("mime", base64.b64decode(body, validate=True))); return 202, {}, {}
                self.sent.append((rest, json.loads(body))); return 202, {}, {}
        return no(404, f"no such thing {path}")


class Tests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.k = Path(tempfile.mkdtemp())
        for n in ("good", "bad"):
            subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=amux", "-keyout", cls.k / f"{n}.key", "-out", cls.k / f"{n}.crt"], check=True, capture_output=True)
            (cls.k / f"{n}.pem").write_bytes((cls.k / f"{n}.key").read_bytes() + (cls.k / f"{n}.crt").read_bytes())

    def setUp(self):
        self.t = Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, self.t, True)
        self.f = Fake((self.k / "good.crt").read_bytes()); self.addCleanup(self.f.srv.shutdown)
        self.cfg = {"tenant": TENANT, "client_id": CLIENT, "certificate": str(self.k / "good.pem"), "site": "https://acme.example/sites/Ops", "state": str(self.t / "s.db"),
                    "login_url": self.f.url, "graph_url": self.f.url + "/g", "send_to": ["acme.example"], "transfer_hosts": [self.f.url[7:]], "must_not_read": [OTHER],
                    "folders": [{"way": "up", "here": str(self.t / "photos"), "there": "Violations", "settle": 0}, {"way": "down", "here": str(self.t / "sops"), "there": "SOPs"}],
                    "mailboxes": [{"address": BOX, "here": str(self.t / "mail"), "since": "2026-12-01T00:00:00Z"}]}
        (self.t / "photos/26-1").mkdir(parents=True)

    def c(self, **kw): return M.Connector({**self.cfg, **kw})
    def there(self): return {f["path"]: f["data"] for f in self.f.files.values() if not f["gone"]}

    def test_photos_go_up_once_a_new_version_replaces_ours_and_never_theirs(self):
        p = self.t / "photos/26-1/123_a.jpg"; p.write_bytes(b"one"); c = self.c()
        self.f.add("Violations/26-1/theirs.jpg", b"theirs"); (self.t / "photos/26-1/theirs.jpg").write_bytes(b"ours")
        self.assertTrue(c.once()); self.assertTrue(c.once())
        puts = [x for x in self.f.log if x[0] == "PUT"]; self.assertEqual(len(puts), 2, "unchanged files are not sent again")
        p.write_bytes(b"two"); c.once(); a = self.there()
        self.assertEqual((a["Violations/26-1/123_a.jpg"], a["Violations/26-1/theirs.jpg"], a["Violations/26-1/theirs 1.jpg"]), (b"two", b"theirs", b"ours"))
        p.unlink(); c.once(); self.assertIn("Violations/26-1/123_a.jpg", self.there(), "deleting here deletes nothing there")

    def test_a_link_a_hidden_file_and_a_half_written_one_stay_here(self):
        (self.t / "secret").write_text("key"); os.symlink(self.t / "secret", self.t / "photos/x.txt"); os.symlink(self.t, self.t / "photos/all")
        (self.t / "photos/.env").write_text("k"); (self.t / "photos/a.partial").write_text("k"); (self.t / "photos/~$b.docx").write_text("k")
        self.c().once(); self.assertEqual(self.there(), {})

    def test_a_large_file_goes_in_parts_without_the_token(self):
        big = os.urandom(M.PART + 5000); (self.t / "photos/v.mp4").write_bytes(big); self.assertTrue(self.c().once()); self.assertEqual(self.there()["Violations/v.mp4"], big)

    def test_a_folder_comes_down_with_its_changes_renames_and_deletions(self):
        a = self.f.add("SOPs/Turnover.docx", b"v1"); b = self.f.add("SOPs/Keys/Lock box.txt", b"k"); self.f.add("SOPs/x.txt", b"x"); self.f.add("Payroll/pay.xlsx", b"no")
        c = self.c(); self.assertTrue(c.once()); s = self.t / "sops"
        self.assertEqual({str(p.relative_to(s)): p.read_bytes() for p in s.rglob("*") if p.is_file()}, {"Turnover.docx": b"v1", "Keys/Lock box.txt": b"k", "x.txt": b"x"})
        self.f.add("SOPs/Turnover v2.docx", b"v2", a["id"]); b["gone"] = True; self.f.n += 1; b["seq"] = self.f.n; c.once()
        self.assertEqual(sorted(p.name for p in s.rglob("*") if p.is_file()), ["Turnover v2.docx", "x.txt"])
        self.f.mode["forgot"] = True; self.assertTrue(c.once(), "it reads the folder again when Microsoft forgets the place")

    def test_nothing_lands_outside_its_folder(self):
        c = self.c(); (self.t / "sops").mkdir(); os.symlink("/tmp", self.t / "sops/out")
        for x in ("../a", "/etc/a", "a/../../b", "a\\b", "", "out/a"): self.assertIsNone(M.inside(self.t / "sops", x), x)
        bad = self.f.add("SOPs/ok", b"x"); view = self.f.view(bad); view.update(id="evil", name="passwd", parentReference={"path": "/drives/d1/root:/SOPs/../../../etc"}); bad["gone"] = True
        self.f.mode["extra"] = []; self.f.answer_view = view
        real = self.f.view; self.f.view = lambda f, dl=False: view
        self.assertFalse(c.once()); self.f.view = real
        self.assertEqual([p.name for p in (self.t / "sops").iterdir()], ["out"])

    def test_mail_arrives_once_with_its_attachments_and_the_mailbox_is_not_changed(self):
        who = {"emailAddress": {"name": "Sam", "address": "sam@acme.example"}}
        self.f.mail.append({"id": "AAA/=1", "subject": "Keys", "from": who, "toRecipients": [who], "ccRecipients": [], "receivedDateTime": "2026-12-25T10:00:00Z", "body": {"content": "2B is ready"}, "hasAttachments": True})
        c = self.c(); c.once(); c.once(); got = list((self.t / "mail").glob("*.json")); self.assertEqual(len(got), 1)
        d = json.loads(got[0].read_text()); self.assertEqual((d["from"]["address"], d["text"], d["mailbox"]), ("sam@acme.example", "2B is ready", BOX))
        self.assertEqual(d["attachments"][1]["saved"], None); f = self.t / "mail" / d["attachments"][0]["saved"]
        self.assertEqual(f.read_bytes(), b"abc"); self.assertTrue(f.resolve().is_relative_to((self.t / "mail").resolve())); self.assertNotIn("/", f.name)
        self.assertFalse([x for x in self.f.log if x[0] != "GET" and "/users/" in x[1]], "only reads")

    def test_mail_goes_out_only_when_a_person_approved_it_once_and_to_their_own_domains(self):
        c = self.c(); m = {"id": "draft-0001", "mailbox": BOX, "to": ["pm@acme.example"], "subject": "Notice", "body": "Hello", "approved_by": "Dana Reyes"}
        self.assertEqual(c.send({**m, "approved_by": " "})[0], 403); self.assertEqual(c.send({**m, "mailbox": OTHER})[0], 400)
        for to in (["x@evil.example"], ["pm@acme.example", "Bob <b@evil.example>"], ["a@acme.example.evil.example"], ["pm@acme.example, x@evil.example"]):
            self.assertEqual(c.send({**m, "to": to})[0], 403, to)
        self.assertEqual(c.send({**m, "cc": ["x@evil.example"]})[0], 403); self.assertEqual(self.f.sent, [])
        self.assertEqual(c.send(m), (200, "sent")); self.assertEqual(c.send(m), (200, "already sent")); self.assertEqual(c.send({**m, "body": "Other"})[0], 409)
        self.assertEqual(len(self.f.sent), 1); self.assertEqual(self.f.sent[0][1]["message"]["toRecipients"][0]["emailAddress"]["address"], "pm@acme.example")
        self.f.mode["sendfail"] = 403; self.assertIn("refused", c.send({**m, "id": "draft-0002"})[1])
        self.f.mode["sendfail"] = 500; self.assertIn("unknown", c.send({**m, "id": "draft-0003"})[1])
        self.f.mode.clear(); self.assertEqual(c.send({**m, "id": "draft-0003"}), (409, "nobody knows whether it went: look in Sent Items"), "never sent again by itself"); self.assertEqual(len(self.f.sent), 1)
        self.assertEqual(c.send({**m, "id": "draft-0002"}), (200, "sent"), "a plain no may be tried again")

    def test_only_the_app_may_send(self):
        c = self.c(); key = "k" * 40; s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), M.handler(c, key)); threading.Thread(target=s.serve_forever, daemon=True).start(); self.addCleanup(s.shutdown)
        def post(tok, d):
            r = urllib.request.Request(f"http://127.0.0.1:{s.server_address[1]}/send", json.dumps(d).encode(), {"Authorization": "Bearer " + tok})
            try: return urllib.request.urlopen(r).status
            except urllib.error.HTTPError as e: return e.code
        m = {"id": "draft-0009", "mailbox": BOX, "to": ["pm@acme.example"], "body": "Hi", "approved_by": "Dana"}
        self.assertEqual((post("", m), post("wrong", m), len(self.f.sent)), (401, 401, 0)); self.assertEqual((post(key, m), len(self.f.sent)), (200, 1))

    def door(self, **kw):
        c = self.c(sign_from=BOX, sign_port=0, **kw); d = M.signing_door(c, "p" * 40); threading.Thread(target=d.serve_forever, daemon=True).start()
        self.addCleanup(d.server_close); self.addCleanup(d.shutdown); return d.server_address[1]

    def letter(self, to="sam@elsewhere.example", frm=BOX, pdf=b"%PDF-1", **heads):
        m = email.message.EmailMessage(policy=email.policy.SMTP); m["From"] = f"Dana Reyes <{frm}>"; m["To"] = to; m["Subject"] = "Dana Reyes sent you a lease to sign"; m["Message-ID"] = "<1@acme.example>"
        for k, v in heads.items(): m[k] = v
        m.set_content("Open it.\n.a line that starts with a dot\nZo\u00eb", cte="8bit"); m.add_attachment(pdf, maintype="application", subtype="pdf", filename="lease.pdf"); return m

    def post(self, port, m, frm=BOX, to="sam@elsewhere.example", password="p" * 40):
        """What the mail library in Signatures says, line by line: the first refusal, or how the message was answered."""
        with socket.create_connection(("127.0.0.1", port), 20) as s, s.makefile("rwb") as f:
            def say(line):
                if line: f.write(line + b"\r\n"); f.flush()
                while True:
                    a = f.readline()
                    if a[3:4] != b"-": return int(a[:3])
            say(b""); say(b"EHLO here")
            lines = [b"AUTH PLAIN " + base64.b64encode(b"\0signatures\0" + password.encode())] if password is not None else []
            for x in lines + [f"MAIL FROM:<{frm}> BODY=8BITMIME".encode(), f"RCPT TO:<{to}>".encode(), b"DATA"]:
                if (n := say(x)) >= 400: return n
            f.write(m.as_bytes().replace(b"\r\n.", b"\r\n..")); n = say(b"\r\n."); say(b"QUIT"); return n

    def test_signatures_sends_from_the_mailbox_what_a_person_sent(self):
        p = self.door(sign_to=["*"]); m = self.letter(); self.assertEqual(self.post(p, m), 250)
        kind, raw = self.f.sent[0]; got = email.message_from_bytes(raw, policy=email.policy.default); self.assertEqual((kind, len(self.f.sent)), ("mime", 1))
        self.assertEqual((got["From"], got["To"], got["Message-ID"]), (m["From"], m["To"], m["Message-ID"])); self.assertIn("\n.a line that starts with a dot\nZo\u00eb", got.get_body().get_content().replace("\r\n", "\n"))
        self.assertEqual([a.get_content() for a in got.iter_attachments()], [b"%PDF-1"])
        self.f.mode["sendfail"] = 500; self.assertEqual(self.post(p, m), 451, "it is tried again later"); self.f.mode.clear()
        self.assertEqual(self.post(p, self.letter(pdf=os.urandom(2_000_000))), 552, "Signatures sends the link instead"); self.assertEqual(self.post(p, self.letter(pdf=os.urandom(1_500_000))), 250)
        self.f.mode["sendfail"] = 413; self.assertEqual(self.post(p, m), 552)

    def test_the_signing_door_opens_to_its_password_and_sends_as_one_mailbox_to_one_address(self):
        p = self.door(sign_to=["elsewhere.example"]); ok = self.letter()
        self.assertEqual([self.post(p, ok, password=w) for w in ("wrong", "", None)], [535, 535, 530])
        self.assertEqual(self.post(p, ok, frm=OTHER), 550); self.assertEqual(self.post(p, self.letter(frm=OTHER)), 550)
        for h in ({"Cc": "x@evil.example"}, {"Bcc": "x@evil.example"}, {"Sender": OTHER}): self.assertEqual(self.post(p, self.letter(**h)), 550, h)
        self.assertEqual(self.post(p, self.letter(to="pm@elsewhere.example")), 550, "the header names someone else")
        self.assertEqual(self.post(p, self.letter(to="x@evil.example"), to="x@evil.example"), 550); self.assertEqual(self.f.sent, [])
        self.assertEqual(self.post(self.door(), ok), 550, "without sign_to, only send_to"); self.assertEqual(self.post(p, ok), 250)

    def test_check_says_what_works_and_that_it_cannot_read_anyone_else(self):
        rows = self.c().check(); self.assertTrue(all(r[1] for r in rows), rows); self.assertIn((f"cannot read {OTHER}", True, "refused (403)"), rows)
        self.assertFalse(dict((r[0], r[1]) for r in self.c(must_not_read=[BOX]).check())[f"cannot read {BOX}"], "a mailbox rule that is missing is said")
        rows = self.c(certificate=str(self.k / "bad.pem")).check(); self.assertFalse(rows[0][1]); self.assertIn("AADSTS", rows[0][2])
        rows = self.c(site="https://acme.example/sites/HR").check(); self.assertIn("403", rows[1][2])

    def test_it_waits_when_told_to_and_follows_no_link_out_of_microsoft(self):
        self.f.mode["slow"] = 3; self.assertTrue(self.c().once())
        with self.assertRaises(M.Refused): self.c().g.call("GET", "https://evil.example/steal")
        self.f.add("SOPs/a.txt", b"a"); c = self.c(transfer_hosts=[], state=str(self.t / "s2.db")); self.assertFalse(c.once()); self.assertFalse((self.t / "sops/a.txt").exists())

    def test_one_failure_does_not_stop_the_rest(self):
        self.f.mode["full"] = True; (self.t / "photos/a.jpg").write_bytes(b"1"); self.f.add("SOPs/a.txt", b"a"); c = self.c(); self.assertFalse(c.once())
        self.assertTrue((self.t / "sops/a.txt").exists()); self.assertFalse(c.last["files up Violations"]["ok"]); self.f.mode.clear(); self.assertTrue(c.once()); self.assertIn("Violations/a.jpg", self.there())


if __name__ == "__main__":
    unittest.main()
