#!/usr/bin/env python3
"""The people of one customer's amux server, kept where they sign in (Cognito) and where they are let in (amux and
its door), as one list. Team settings in amux asks this for everything it does to a person.

It runs as root, because only root on this server may use the server's AWS role. It answers one question per
connection on /run/amux-people/sock, from amux's own user alone, and an AI worker cannot reach it: a worker runs
where /run is not there (customer_isolation.rs).

    {"op": "list"}
    {"op": "add", "email": ..., "scope": "group:<name>" | "global", "by": <who asked>}
    {"op": "access", "email": ..., "scope": ..., "by": ...}
    {"op": "off" | "on" | "reset", "email": ..., "by": ...}

The door has a socket of its own, /run/amux-people/door, and one thing it may ask there when somebody signs out:

    {"op": "signed_out", "email": ...}

- A person is added with a password that works once, shown to whoever added them. Their first sign-in makes them
  choose their own and set up an authenticator app. Nobody signs in without that second factor.
- An address at the company's own domain gets no password: they sign in with their company's account.
- `off` ends what they have open as well as stopping new sign-ins. `reset` is for a lost phone: a new one-time
  password and a new authenticator. That password goes to the person's own mailbox and to nobody here: whoever asked
  for it could otherwise sign in as them.
- One of them may be the person at amux the customer agreed to let in (support.tf). They are marked as that, and turning
  them off also denies everything to the two AWS roles they have here, which stops a session they have open.
- An owner is never changed here, and there is a limit on how many people one hour may bring.

people.json is what was done here. bootstrap.sh reads it beside AMUX_MEMBERS, so the next setup keeps it.
"""
import json
import os
import re
import secrets
import socket
import struct
import subprocess
import sys
import time

FILE = os.environ.get("PEOPLE_FILE", "/etc/amux/people.json")
DOOR = os.environ.get("PEOPLE_DOOR", "/etc/amux-door")
AMUX = os.environ.get("PEOPLE_AMUX", "https://127.0.0.1:8824")
EMAIL = re.compile(r"[a-z0-9][a-z0-9._%+-]{0,63}@([a-z0-9-]+\.)+[a-z]{2,24}")
SCOPE = re.compile(r"global|group:[a-z0-9][a-z0-9_-]{0,63}")
AN_HOUR = 20
NOTHING = "arn:aws:iam::aws:policy/AWSDenyAll"


class No(Exception):
    pass


def say(verdict, **kw):
    print("verdict=" + verdict + " " + " ".join("%s=%s" % (k, json.dumps(str(v))) for k, v in kw.items()), flush=True)


def read(path, empty):
    try:
        with open(path) as f:
            return json.load(f)
    except FileNotFoundError:
        return empty


def write(path, text, mode, like=None):
    tmp = path + ".new"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, mode)
    with os.fdopen(fd, "w") as f:
        f.write(text)
    if like:
        st = os.stat(like)
        os.chown(tmp, st.st_uid, st.st_gid)
        os.chmod(tmp, st.st_mode & 0o777)
    os.replace(tmp, path)


def one_time():
    """Twenty characters from four kinds, which Cognito's rules ask for. No look-alikes: people read it out."""
    kinds = ["abcdefghjkmnpqrstuvwxyz", "ABCDEFGHJKLMNPQRSTUVWXYZ", "23456789", "-+=:"]
    out = [secrets.choice(k) for k in kinds] + [secrets.choice("".join(kinds)) for _ in range(16)]
    secrets.SystemRandom().shuffle(out)
    return "".join(out)


OPS = ("list", "add", "access", "off", "on", "reset")   # what amux may ask
DOOR_OPS = ("signed_out",)   # what the sign-in door may ask


class People:
    def __init__(self, pool, cognito, call, iam=None, support="", days=0):
        self.days = days   # how long a password made here works, as signin.tf set it; 0 when it was not said
        self.support, *self.roles = support.split() or [""]
        self.iam = iam
        self.pool, self.c, self.call = pool, cognito, call   # call(method, path, body, headers) -> (status, dict)

    # ── what is known ──
    def config(self):
        with open(os.path.join(DOOR, "alb.json")) as f:
            d = json.load(f)
        return {o.lower() for o in d["owners"]}, {x.lower() for x in (d.get("company") or {}).get("domains", [])}

    def tokens(self):
        try:
            with open(os.path.join(DOOR, "members")) as f:
                return dict(x.split()[:2] for x in f if len(x.split()) > 1)
        except FileNotFoundError:
            return {}

    def book(self):
        return read(FILE, {"people": {}})

    def users(self):
        """Everyone in the pool by address. Somebody who came through the company has a record of their own there."""
        out, tok = {}, None
        while True:
            r = self.c.list_users(UserPoolId=self.pool, Limit=60, **({"PaginationToken": tok} if tok else {}))
            for u in r["Users"]:
                a = {x["Name"]: x["Value"] for x in u.get("Attributes", [])}
                out.setdefault(a.get("email", "").lower(), []).append(u)
            tok = r.get("PaginationToken")
            if not tok:
                return out

    def proof(self):
        with open(os.path.join(DOOR, "front-door-owner")) as f:
            return {"X-Amux-Front-Door-Owner": f.read().strip()}

    def scopes(self):
        """What amux itself gives each person: the truth, also for those the setup added."""
        st, rows = self.call("GET", "/api/org/members", None, self.proof())
        if st != 200 or not isinstance(rows, list):
            raise No("amux did not say who its people are")
        return {str(m.get("email", "")).lower(): "global" if m.get("scope_level") == "global" else "%s:%s" % (m.get("scope_level"), m.get("scope_name")) for m in rows}

    def list(self):
        owners, domains = self.config()
        book, users, inside, scopes = self.book()["people"], self.users(), self.tokens(), self.scopes()
        rows = []
        for e in sorted(set(inside) | set(book) | owners):
            us, b = users.get(e, []), book.get(e, {})
            own = [u for u in us if u["UserStatus"] != "EXTERNAL_PROVIDER"]
            rows.append({"email": e, "owner": e in owners, "scope": scopes.get(e, b.get("scope", "")), "added_by": b.get("by", ""), "added_at": b.get("at", 0),
                         "unfinished": b.get("unfinished") or [], "support": bool(e) and e == self.support, "how": "company" if e.split("@")[1] in domains and not own else "password",
                         "state": "off" if b.get("off") or (us and not any(u["Enabled"] for u in us)) else
                         "invited" if own and own[0]["UserStatus"] == "FORCE_CHANGE_PASSWORD" or not us else "active"})
        return {"people": rows, "company_domains": sorted(domains)}

    def reconcile(self):
        """After a restore this disk is some hours old, and Cognito is not. Whoever is off there is off here too."""
        users = self.users()
        for e in list(self.tokens()):
            if users.get(e) and not any(u["Enabled"] for u in users[e]):
                self.off({"email": e, "by": "the restore: Cognito had them turned off"})

    # ── changes ──
    def check(self, d, new=False):
        e, by = str(d.get("email") or "").strip().lower(), str(d.get("by") or "").strip()[:200]
        if len(e) > 128 or not EMAIL.fullmatch(e):
            raise No("that is not an email address")
        if not by:
            raise No("who is asking was not said")
        if e in self.config()[0]:
            raise No("an owner is changed in the server's own settings, not here")
        if not new and e not in self.tokens() and e not in self.book()["people"]:
            raise No("nobody here has that address")
        return e, by

    def member(self, e, scope):
        """In amux, as an accepted invitation, and in the door's list. The same two steps as bootstrap.sh."""
        proof = self.proof()
        body = {"email": e, "scope_level": "global", "grant_host_access": True} if scope == "global" else {"email": e, "scope_level": "group", "scope_name": scope[6:]}
        if scope != "global":
            st, g = self.call("GET", "/api/groups/%s/config" % scope[6:], None, proof)
            if st != 200 or not (g.get("department") or g.get("goal")):
                raise No("amux has no group named %s" % scope[6:])
        st, r = self.call("POST", "/api/org/invites", body, proof)
        tok = str(r.get("token") or "")
        if st != 201 or not re.fullmatch(r"[A-Za-z0-9_-]{16,}", tok):
            raise No("amux did not accept that person: %s" % (r.get("error") or st))
        self.call("POST", "/invite/" + tok, {"email": e, "name": ""}, {"form": "1"})
        st, me = self.call("GET", "/api/identity", None, {"Cookie": "amux_member=" + tok})
        s = me.get("access_scope") or {}
        if not me.get("is_local_member") or (s.get("level") if s.get("level") == "global" else "%s:%s" % (s.get("level"), s.get("name"))) != scope:
            raise No("amux did not give that person the access asked for")
        self.door({**self.tokens(), e: tok})

    def door(self, rows):
        path = os.path.join(DOOR, "members")
        write(path, "".join("%s %s\n" % kv for kv in rows.items()), 0o600, like=path)

    def save(self, e, **kw):
        b = self.book()
        b["people"][e] = {**b["people"].get(e, {}), **kw}
        write(FILE, json.dumps(b, indent=1), 0o600)

    def own(self, e):
        return [u for u in self.users().get(e, []) if u["UserStatus"] != "EXTERNAL_PROVIDER"]

    def scope(self, d):
        s = str(d.get("scope") or "")
        if not SCOPE.fullmatch(s):
            raise No("access is global, or group:<name>")
        return s

    def access(self, d):
        e, by = self.check(d)
        scope = self.scope(d)
        if e not in self.tokens():
            raise No("turn them on first")
        self.member(e, scope)
        self.save(e, scope=scope, by=by, at=self.book()["people"].get(e, {}).get("at", 0))
        say("person_access", email=e, scope=scope, by=by)
        return {"email": e, "scope": scope}

    def add(self, d):
        e, by = self.check(d, new=True)
        scope = self.scope(d)
        book = self.book()["people"]
        if e in self.tokens() and not book.get(e, {}).get("off"):
            raise No("%s is here already" % e)
        if sum(1 for p in book.values() if p.get("at", 0) > time.time() - 3600) >= AN_HOUR:
            raise No("%d people were added in the last hour, which is the limit" % AN_HOUR)
        if e == self.support and book.get(e, {}).get("off"):
            raise No("they are turned off: turn them on instead")
        pw = None
        try:
            self.member(e, scope)
            if e.split("@")[1] not in self.config()[1]:
                pw = one_time()
                self.fresh(e, pw, mail=True)   # Cognito sends it to them: whoever adds a person never sees their password
        except Exception:   # no email went, so nobody was added: the same request can be made again
            self.door({k: v for k, v in self.tokens().items() if k != e})
            raise
        self.save(e, scope=scope, by=by, at=int(time.time()), off=False, unfinished=[])
        say("person_added", email=e, scope=scope, by=by, how="emailed" if pw else "company")
        return {"email": e, "how": "emailed" if pw else "company", **({"days": self.days} if pw else {})}

    def fresh(self, e, pw, mail=False):
        """A sign-in made anew: a password that works once, and no authenticator. Cognito goes on asking for one that was
        ever confirmed, even with the setting for it off, so a lost phone can only be answered by a new sign-in. Who they
        are here is their address, and that stays. With `mail`, Cognito sends the password to that address."""
        for u in self.own(e):
            self.c.admin_user_global_sign_out(UserPoolId=self.pool, Username=u["Username"])
            self.c.admin_delete_user(UserPoolId=self.pool, Username=u["Username"])
        how = {"DesiredDeliveryMediums": ["EMAIL"]} if mail else {"MessageAction": "SUPPRESS"}
        self.c.admin_create_user(UserPoolId=self.pool, Username=e, TemporaryPassword=pw, **how,
                                 UserAttributes=[{"Name": "email", "Value": e}, {"Name": "email_verified", "Value": "true"}])

    def end(self, e):
        """Everything that lets them in, each step on its own: one that AWS refuses must not spare the ones after it.
        Returns what is still open. The book remembers that, and `finish` tries again every minute until nothing is."""
        left = []

        def step(what, f, *a, **k):
            try:
                return f(*a, **k)
            except Exception as x:   # noqa: BLE001 - named, and tried again
                left.append(what)
                say("person_off_step_failed", email=e, step=what, why=getattr(x, "response", {}).get("Error", {}).get("Code", type(x).__name__))
        # The door first: it is asked about every request, so this is the moment they are out.
        step("the door", lambda: self.door({k: v for k, v in self.tokens().items() if k != e}))
        if e == self.support:
            for r in self.roles:
                step("AWS role " + r, self.iam.attach_role_policy, RoleName=r, PolicyArn=NOTHING)
        for u in (step("their sign-in", self.users) or {}).get(e, []):
            step("new sign-ins", self.c.admin_disable_user, UserPoolId=self.pool, Username=u["Username"])
            step("open sign-ins", self.c.admin_user_global_sign_out, UserPoolId=self.pool, Username=u["Username"])
        self.save(e, unfinished=left)
        return left

    def finish(self):
        for e, p in self.book()["people"].items():
            if p.get("off") and p.get("unfinished") and not self.end(e):
                say("person_off_finished", email=e)

    def off(self, d):
        e, by = self.check(d)
        try:
            scope = self.book()["people"].get(e, {}).get("scope") or self.scopes().get(e, "")
        except No:   # amux itself is not answering: that is no reason to leave them in
            scope = ""
        self.save(e, off=True, scope=scope, off_by=by, off_at=int(time.time()), unfinished=["everything"])
        left = self.end(e)
        say("person_off", email=e, by=by, left=", ".join(left) or "nothing")
        if left:
            raise No("%s is not fully off yet. Still open: %s. This server tries again every minute." % (e, ", ".join(left)))
        return {"email": e, "state": "off"}

    def on(self, d):
        e, by = self.check(d)
        p = self.book()["people"].get(e, {})
        if not p.get("off"):
            raise No("%s is not turned off" % e)
        if not p.get("scope"):
            raise No("their access is not known here: add them again")
        try:
            for u in self.users().get(e, []):
                self.c.admin_enable_user(UserPoolId=self.pool, Username=u["Username"])
            self.member(e, p["scope"])
            if e == self.support:
                for r in self.roles:
                    self.iam.detach_role_policy(RoleName=r, PolicyArn=NOTHING)
        except Exception:
            self.end(e)   # half on is off
            raise
        self.save(e, off=False, unfinished=[], by=by, at=int(time.time()))
        say("person_on", email=e, by=by)
        return {"email": e, "state": "on"}

    def reset(self, d):
        e, by = self.check(d)
        if e.split("@")[1] in self.config()[1] and not self.own(e):
            raise No("%s signs in with the company's account: their company resets it" % e)
        if e == self.support:   # support.tf made it, and its alarm knows it by its id
            raise No("amux makes the sign-in of its own support person, and resets it")
        if self.book()["people"].get(e, {}).get("off"):
            raise No("turn them on first")
        self.fresh(e, one_time(), mail=True)
        say("person_reset", email=e, by=by, password="sent to them")
        return {"email": e, "how": "emailed", "days": self.days}

    def signed_out(self, d):
        """They signed out in one browser: end every other sign-in they have open. For owners too, and no change to anyone."""
        e = str(d.get("email") or "").strip().lower()
        us = self.users().get(e, []) if EMAIL.fullmatch(e) else []
        for u in us:
            self.c.admin_user_global_sign_out(UserPoolId=self.pool, Username=u["Username"])
        say("person_signed_out", email=e, sign_ins=len(us))
        return {"email": e}

    def answer(self, d, ops=OPS):
        op = d.get("op") if isinstance(d, dict) else None
        if op not in ops:
            raise No("unknown request")
        if op == "list":
            return {"ok": True, **self.list()}
        return {"ok": True, **getattr(self, op)(d)}


def http(method, path, body, headers):
    """amux on this machine. Secrets go in on curl's stdin, never in its arguments."""
    form = headers.pop("form", None) if headers else None
    conf = ["url = \"%s%s\"" % (AMUX, path), "request = " + method] + ['header = "%s: %s"' % kv for kv in (headers or {}).items()]
    if body is not None and form:
        conf += ['data-urlencode = "%s=%s"' % kv for kv in body.items()]
    elif body is not None:
        conf += ['header = "Content-Type: application/json"', "data = " + json.dumps(json.dumps(body))]
    r = subprocess.run(["curl", "-sk", "-m", "15", "-w", "\n%{http_code}", "-K", "-"], input="\n".join(conf), capture_output=True, text=True)
    text, _, code = r.stdout.rpartition("\n")
    try:
        d = json.loads(text)
    except ValueError:
        d = {}
    return int(code or 0), d if isinstance(d, (dict, list)) else {}


def serve(people, *doors):
    """Each of `doors` is (socket, the one uid answered there, what it may ask)."""
    import threading
    lock = threading.Lock()

    def one(c, uid, ops):
        with c:
            c.settimeout(20)
            who = struct.unpack("3i", c.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[1]
            if who != uid:
                say("people_wrong_caller", uid=who)
                return
            data = b""
            try:
                while not data.endswith(b"\n") and len(data) < 8192:
                    got = c.recv(4096)
                    if not got:
                        break
                    data += got
                with lock:
                    out = people.answer(json.loads(data), ops)
            except No as e:
                out = {"ok": False, "error": str(e)}
            except (OSError, ValueError, KeyError) as e:
                say("people_failed", why=type(e).__name__)
                out = {"ok": False, "error": "that could not be done (%s)" % type(e).__name__}
            except Exception as e:   # noqa: BLE001 - AWS's own errors: named, never with what was sent
                code = getattr(e, "response", {}).get("Error", {}).get("Code", type(e).__name__)
                say("people_failed", why=code)
                out = {"ok": False, "error": "Cognito refused it (%s)" % code}
            c.sendall(json.dumps(out).encode() + b"\n")

    def again():
        while True:
            time.sleep(60)
            with lock:
                try:
                    people.finish()
                except Exception as e:   # noqa: BLE001 - said, and tried again
                    say("person_off_retry_failed", why=type(e).__name__)
    threading.Thread(target=again, daemon=True).start()

    def listen(sock, uid, ops):
        while True:
            c, _ = sock.accept()
            threading.Thread(target=one, args=(c, uid, ops), daemon=True).start()
    for d in doors[1:]:
        threading.Thread(target=listen, args=d, daemon=True).start()
    listen(*doors[0])


def open_doors(path, amux, door):
    """The two sockets, as `serve` takes them: amux's, and beside it the sign-in door's, which may ask one thing."""
    import pwd
    out = []
    for at, user, ops in ((path, amux, OPS), (os.path.join(os.path.dirname(path), "door"), door, DOOR_OPS)):
        try:
            os.unlink(at)
        except FileNotFoundError:
            pass
        who, s = pwd.getpwnam(user), socket.socket(socket.AF_UNIX)
        s.bind(at)
        os.chown(at, 0 if os.geteuid() == 0 else -1, who.pw_gid)
        os.chmod(at, 0o660)
        s.listen(8)
        out.append((s, who.pw_uid, ops))
    return out


def main():
    import boto3
    with open(os.path.join(DOOR, "alb.json")) as f:
        issuer = json.load(f)["issuer"]
    pool, region = issuer.rsplit("/", 1)[1], issuer.split(".")[1]

    doors = open_doors(sys.argv[1], os.environ.get("AMUX_USER", "amux"), "amux-door")
    people = People(pool, boto3.client("cognito-idp", region_name=region), http, boto3.client("iam"), os.environ.get("PEOPLE_SUPPORT", ""), int(os.environ.get("PEOPLE_PASSWORD_DAYS") or 0))
    try:
        people.reconcile()
    except Exception as e:   # noqa: BLE001 - said, and the service still answers
        say("people_not_reconciled", why=type(e).__name__)
    say("people_ready", pool=pool)
    serve(people, *doors)


if __name__ == "__main__":
    main()
