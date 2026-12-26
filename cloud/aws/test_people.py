#!/usr/bin/env python3
"""cloud/aws/server/people.py against a stand-in for Cognito and for amux. Run: python3 cloud/aws/test_people.py"""
import importlib.util, json, os, re, shutil, socket, tempfile, threading, time, unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("people", Path(__file__).resolve().parent / "server/people.py")
P = importlib.util.module_from_spec(spec); spec.loader.exec_module(P)


class Cognito:
    def __init__(self): self.u, self.calls = {}, []
    def list_users(self, UserPoolId, Limit, PaginationToken="0"):
        k = sorted(self.u); i = int(PaginationToken); r = {"Users": [self.u[x] for x in k[i:i + 2]]}   # two a page: every page is read
        return {**r, "PaginationToken": str(i + 2)} if i + 2 < len(k) else r
    def add(self, name, email, status, enabled=True):
        self.u[name] = {"Username": name, "UserStatus": status, "Enabled": enabled, "Attributes": [{"Name": "email", "Value": email}]}
    def admin_create_user(self, UserPoolId, Username, TemporaryPassword, MessageAction, UserAttributes):
        assert MessageAction == "SUPPRESS" and len(TemporaryPassword) >= 14 and all(re.search(p, TemporaryPassword) for p in ("[a-z]", "[A-Z]", "[0-9]", "[^\\w]"))
        self.add(Username, Username, "FORCE_CHANGE_PASSWORD")
    def admin_enable_user(self, UserPoolId, Username): self.u[Username]["Enabled"] = True
    def admin_disable_user(self, UserPoolId, Username): self.u[Username]["Enabled"] = False
    def admin_delete_user(self, UserPoolId, Username): del self.u[Username]; self.calls.append(("gone", Username))
    def admin_user_global_sign_out(self, UserPoolId, Username): self.calls.append(("out", Username))


class Tests(unittest.TestCase):
    def setUp(self):
        self.t = Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, self.t, True); (self.t / "door").mkdir()
        P.FILE, P.DOOR = str(self.t / "people.json"), str(self.t / "door")
        (self.t / "door/alb.json").write_text(json.dumps({"owners": ["Boss@acme.example"], "company": {"name": "Acme", "domains": ["acme.example"]}}))
        (self.t / "door/front-door-owner").write_text("proof\n"); (self.t / "door/members").write_text("old@other.example tok_of_the_old_person\n"); os.chmod(self.t / "door/members", 0o600)
        self.c, self.scopes, self.n = Cognito(), {}, 0; self.who = {"old@other.example": {"level": "group", "name": "ops"}}
        self.p = P.People("pool", self.c, self.amux)

    def amux(self, m, path, body, h):
        if path == "/api/org/invites":
            assert h["X-Amux-Front-Door-Owner"] == "proof"
            self.n += 1; t = "token_%017d" % self.n; self.scopes[t] = {"level": body["scope_level"], "name": body.get("scope_name", "")}; return 201, {"token": t}
        if path.startswith("/invite/"): self.who[body["email"]] = self.scopes[path.split("/")[-1]]; return 303, {}
        if path == "/api/org/members": return 200, [{"email": e, "scope_level": s["level"], "scope_name": s["name"]} for e, s in self.who.items()]
        if path.startswith("/api/groups/"): return 200, {"department": "x"} if "/ops/" in path or "/turnover/" in path else {}
        if path == "/api/identity": return 200, {"is_local_member": True, "access_scope": self.scopes[h["Cookie"].split("=")[1]]}
        raise AssertionError(path)

    def no(self, why, **d):
        with self.assertRaises(P.No) as e: self.p.answer(d)
        self.assertIn(why, str(e.exception))
    def door(self): return dict(x.split() for x in (self.t / "door/members").read_text().splitlines())
    def state(self, e): return next(x for x in self.p.answer({"op": "list"})["people"] if x["email"] == e)["state"]

    def test_a_person_with_a_password_is_added_once_and_shown_it_once(self):
        r = self.p.answer({"op": "add", "email": " Sam@Broker.example ", "scope": "group:ops", "by": "boss"})
        pw = r["one_time_password"]; self.assertEqual((r["email"], len(pw), r["how"]), ("sam@broker.example", 20, "password"))
        self.assertIn("sam@broker.example", self.door()); self.assertIn("old@other.example", self.door()); self.assertEqual(self.state("sam@broker.example"), "invited")
        self.assertNotIn(pw, Path(P.FILE).read_text()); self.assertEqual(os.stat(P.FILE).st_mode & 0o777, 0o600)
        self.no("here already", op="add", email="sam@broker.example", scope="global", by="boss")

    def test_a_colleague_at_the_company_gets_no_password(self):
        r = self.p.answer({"op": "add", "email": "pat@acme.example", "scope": "global", "by": "boss"})
        self.assertEqual((r["how"], "one_time_password" in r, self.c.u), ("company", False, {}))
        self.no("their company resets it", op="reset", email="pat@acme.example", by="boss")

    def test_turning_someone_off_ends_what_they_have_open_everywhere(self):
        self.p.answer({"op": "add", "email": "sam@broker.example", "scope": "group:ops", "by": "boss"}); self.c.add("Acme_1", "sam@broker.example", "EXTERNAL_PROVIDER")
        self.p.answer({"op": "off", "email": "sam@broker.example", "by": "boss"})
        self.assertNotIn("sam@broker.example", self.door()); self.assertEqual(sorted(self.c.calls), [("out", "Acme_1"), ("out", "sam@broker.example")])
        self.assertFalse(any(u["Enabled"] for u in self.c.u.values())); self.assertEqual(self.state("sam@broker.example"), "off")
        self.no("turn them on first", op="reset", email="sam@broker.example", by="boss")
        self.p.answer({"op": "on", "email": "sam@broker.example", "by": "boss"}); self.assertIn("sam@broker.example", self.door()); self.assertTrue(self.c.u["sam@broker.example"]["Enabled"])

    def test_a_lost_phone_means_a_new_password_and_a_new_authenticator(self):
        self.p.answer({"op": "add", "email": "sam@broker.example", "scope": "group:ops", "by": "boss"}); self.c.u["sam@broker.example"]["UserStatus"] = "CONFIRMED"; self.assertEqual(self.state("sam@broker.example"), "active")
        self.assertEqual(len(self.p.answer({"op": "reset", "email": "sam@broker.example", "by": "boss"})["one_time_password"]), 20)
        self.assertEqual(self.c.calls, [("out", "sam@broker.example"), ("gone", "sam@broker.example")]); self.assertEqual(self.state("sam@broker.example"), "invited")

    def test_access_changes_and_someone_the_setup_added_comes_back_with_theirs(self):
        self.p.answer({"op": "off", "email": "old@other.example", "by": "boss"}); self.no("turn them on first", op="access", email="old@other.example", scope="global", by="boss")
        self.p.answer({"op": "on", "email": "old@other.example", "by": "boss"}); self.assertEqual(self.who["old@other.example"], {"level": "group", "name": "ops"})
        self.p.answer({"op": "access", "email": "old@other.example", "scope": "group:turnover", "by": "boss"})
        self.assertEqual(next(x["scope"] for x in self.p.answer({"op": "list"})["people"] if x["email"] == "old@other.example"), "group:turnover"); self.assertIn("old@other.example", self.door())

    def test_turning_off_the_person_at_amux_ends_their_aws_roles_too(self):
        got = []
        class Iam:
            def attach_role_policy(self, **k): got.append(("on", k["RoleName"], k["PolicyArn"].split("/")[-1]))
            def detach_role_policy(self, **k): got.append(("off", k["RoleName"], k["PolicyArn"].split("/")[-1]))
        self.p = P.People("pool", self.c, self.amux, Iam(), "old@other.example r-look r-emergency")
        self.assertEqual([x["email"] for x in self.p.answer({"op": "list"})["people"] if x["support"]], ["old@other.example"])
        self.p.answer({"op": "add", "email": "sam@broker.example", "scope": "global", "by": "boss"}); self.p.answer({"op": "off", "email": "sam@broker.example", "by": "boss"}); self.assertEqual(got, [])
        self.p.answer({"op": "off", "email": "old@other.example", "by": "boss"}); self.assertEqual(got, [("on", "r-look", "AWSDenyAll"), ("on", "r-emergency", "AWSDenyAll")])
        self.p.answer({"op": "on", "email": "old@other.example", "by": "boss"}); self.assertEqual(got[2:], [("off", "r-look", "AWSDenyAll"), ("off", "r-emergency", "AWSDenyAll")])

    def test_a_refused_step_leaves_no_other_step_undone_and_is_tried_again(self):
        got, broken = [], {"r-look", "sign-out"}
        class Iam:
            def attach_role_policy(self, **k):
                if k["RoleName"] in broken: raise OSError("throttled")
                got.append(k["RoleName"])
            def detach_role_policy(self, **k):
                if k["RoleName"] in broken: raise OSError("throttled")
        self.p = P.People("pool", self.c, self.amux, Iam(), "old@other.example r-look r-emergency"); self.c.add("old", "old@other.example", "CONFIRMED")
        real = self.c.admin_user_global_sign_out
        def out(**k):
            if "sign-out" in broken: raise OSError("network")
            real(**k)
        self.c.admin_user_global_sign_out = out
        self.no("not fully off yet. Still open: AWS role r-look, open sign-ins", op="off", email="old@other.example", by="boss")
        row = lambda: next(x for x in self.p.answer({"op": "list"})["people"] if x["email"] == "old@other.example")
        self.assertEqual((got, self.door(), self.c.u["old"]["Enabled"]), (["r-emergency"], {}, False)); self.assertEqual(row()["unfinished"], ["AWS role r-look", "open sign-ins"])
        broken.clear(); self.p.finish(); self.assertIn("r-look", got); self.assertIn(("out", "old"), self.c.calls); self.assertEqual(row()["unfinished"], [])
        n = len(got); self.p.finish(); self.assertEqual(len(got), n)                       # done is done
        broken.add("r-emergency")                                                           # half on is off
        with self.assertRaises(OSError): self.p.answer({"op": "on", "email": "old@other.example", "by": "boss"})
        self.assertEqual((self.door(), self.c.u["old"]["Enabled"], row()["state"]), ({}, False, "off")); self.assertIn("AWS role r-emergency", row()["unfinished"])

    def test_someone_is_turned_off_while_amux_does_not_answer(self):
        ok, self.p.call = self.p.call, lambda *a: (0, {})
        self.p.answer({"op": "off", "email": "old@other.example", "by": "boss"}); self.assertEqual(self.door(), {}); self.p.call = ok

    def test_a_reset_that_stopped_half_way_can_be_made_again(self):
        self.p.answer({"op": "add", "email": "sam@broker.example", "scope": "group:ops", "by": "boss"}); real, self.c.admin_create_user = self.c.admin_create_user, lambda **k: (_ for _ in ()).throw(OSError("network"))
        with self.assertRaises(OSError): self.p.answer({"op": "reset", "email": "sam@broker.example", "by": "boss"})
        self.c.admin_create_user = real; self.assertEqual(self.p.answer({"op": "reset", "email": "sam@broker.example", "by": "boss"})["how"], "password")

    def test_a_failed_add_can_be_made_again(self):
        real, self.c.admin_create_user = self.c.admin_create_user, lambda **k: (_ for _ in ()).throw(OSError("network"))
        with self.assertRaises(OSError): self.p.answer({"op": "add", "email": "sam@broker.example", "scope": "group:ops", "by": "boss"})
        self.assertNotIn("sam@broker.example", self.door()); self.c.admin_create_user = real
        self.assertEqual(len(self.p.answer({"op": "add", "email": "sam@broker.example", "scope": "group:ops", "by": "boss"})["one_time_password"]), 20)

    def test_after_a_restore_whoever_cognito_has_off_is_off(self):
        self.p.answer({"op": "add", "email": "sam@broker.example", "scope": "group:ops", "by": "boss"}); self.c.add("old", "old@other.example", "CONFIRMED", enabled=False)
        self.p.reconcile(); self.assertEqual(list(self.door()), ["sam@broker.example"]); self.assertEqual(self.state("old@other.example"), "off")

    def test_an_owner_a_stranger_and_nonsense_are_refused(self):
        for op in ("add", "off", "reset"): self.no("owner", op=op, email="boss@ACME.example", scope="global", by="x")
        self.no("nobody here", op="off", email="who@x.example", by="x"); self.no("who is asking", op="off", email="old@other.example")
        for e in ("a b@x.example", "x@y", "x@y.example\nroot@z.example tok", "../x@y.example", "x@y.example:global", ""): self.no("not an email", op="add", email=e, scope="global", by="x")
        for s in ("", "worker:x", "group:../x", "group:Ops", "global extra"): self.no("access is", op="add", email="n@x.example", scope=s, by="x")
        self.no("no group named nowhere", op="add", email="n@x.example", scope="group:nowhere", by="x"); self.no("unknown request", op="call", email="n@x.example")
        self.assertEqual((self.door(), self.c.u), ({"old@other.example": "tok_of_the_old_person"}, {}))

    def test_one_hour_brings_only_so_many(self):
        for i in range(P.AN_HOUR): self.p.answer({"op": "add", "email": "p%d@x.example" % i, "scope": "global", "by": "x"})
        self.no("the limit", op="add", email="one@x.example", scope="global", by="x")

    def test_everyone_is_listed_however_they_came(self):
        for i in range(5): self.p.answer({"op": "add", "email": "p%d@x.example" % i, "scope": "global", "by": "boss"})
        r = self.p.answer({"op": "list"}); self.assertEqual(len(r["people"]), 7); self.assertEqual([x["email"] for x in r["people"] if x["owner"]], ["boss@acme.example"])

    @unittest.skipUnless(hasattr(socket, "SO_PEERCRED"), "Linux says who is calling")
    def test_only_amux_is_answered(self):
        for uid, want in ((os.getuid(), True), (os.getuid() + 1, False)):
            path = str(self.t / ("s%d" % uid)); s = socket.socket(socket.AF_UNIX); s.bind(path); s.listen(2)
            threading.Thread(target=P.serve, args=(self.p, s, uid), daemon=True).start()
            c = socket.socket(socket.AF_UNIX); c.connect(path); c.sendall(b'{"op":"list"}\n'); c.settimeout(5)
            try: got = c.recv(9999)
            except ConnectionResetError: got = b""   # hung up on with the request unread: Linux says so with a reset
            self.assertEqual(bool(got), want)


if __name__ == "__main__":
    unittest.main()
