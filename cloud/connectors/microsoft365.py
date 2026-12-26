#!/usr/bin/env python3
"""Microsoft 365 for one customer's amux server: their mailboxes in, their SharePoint site both ways, and mail
out once a person has approved it.

It runs as a user of its own (`amux-m365`), and only that user can read the certificate it signs in with. AI
workers never hold a Microsoft credential: they read the files and messages this puts in folders they can see,
and they cannot reach the one call that sends.

What it can touch is limited twice. Here, by the config: one site, the folders named in it, the mailboxes named
in it. And in the customer's tenant, by Microsoft: `Sites.Selected` on that one site, and Exchange role-based
access for applications on those mailboxes. README.md has the steps for their administrator.

- Files `up`: a new or changed local file is uploaded. Nothing in SharePoint is deleted or overwritten by a
  different file of the same name: the second one is kept beside it with a number.
- Files `down`: a folder in SharePoint is copied here, with changes and deletions.
- Mail `in`: each new message in a mailbox's Inbox becomes one JSON file, with its attachments beside it. The
  mailbox is not changed: nothing is marked read, moved or deleted.
- Mail `out`: POST /send on loopback, with the app's own key, naming the person who approved it. Only to
  `send_to` domains. The same id is never sent twice.
- Signatures: amux's own signing app sends its emails from `sign_from`, one of the mailboxes, through a mail server
  here that only this machine reaches and only its password opens. A person sent the document. `sign_to` is who may
  be asked to sign: domains, or "*" for anyone. Without it, `send_to`.

    microsoft365.py CONFIG check     what works and what does not, one line each
    microsoft365.py CONFIG once      one pass
    microsoft365.py CONFIG serve     a pass every `every` seconds, and the send API
"""
import base64
import hashlib
import hmac
import http.server
import json
import os
import re
import socketserver
import sqlite3
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from email import message_from_bytes
from email.utils import getaddresses
from pathlib import Path, PurePosixPath

GRAPH = "https://graph.microsoft.com/v1.0"
LOGIN = "https://login.microsoftonline.com"
SMALL = 4 * 1024 * 1024           # larger files go up in parts
PART = 10 * 320 * 1024            # Microsoft wants multiples of 320 KiB
BIG = 250 * 1024 * 1024
MAIL_MAX = 3 * 1024 * 1024 * 3 // 4   # as base64, 3 MB: larger files go to Graph another way, which needs a wider permission
SKIP = re.compile(r"(^|/)(\.|~\$)|\.(tmp|partial)$", re.I)


def say(verdict, warn=False, **kw):
    print(("WARN " if warn else "") + f"verdict=m365_{verdict} " + " ".join(f"{k}={json.dumps(v) if isinstance(v, str) else v}" for k, v in kw.items()), flush=True)


class Refused(Exception):
    """Microsoft answered no. `code` is its HTTP status."""
    def __init__(self, code, what):
        super().__init__(f"{code} {what}")
        self.code = code


def b64(b):
    return base64.urlsafe_b64encode(b).rstrip(b"=").decode()


class Graph:
    """Signed-in calls. The token lives in memory alone."""

    def __init__(self, cfg):
        self.cfg, self.login, self.graph = cfg, cfg.get("login_url", LOGIN), cfg.get("graph_url", GRAPH)
        self.tok, self.until, self.lock = "", 0, threading.Lock()

    def assertion(self, aud):
        """Signed with the certificate's key: no shared secret exists to leak."""
        from cryptography import x509
        from cryptography.hazmat.primitives import hashes, serialization
        from cryptography.hazmat.primitives.asymmetric import padding
        pem = Path(self.cfg["certificate"]).read_bytes()
        key, cert = serialization.load_pem_private_key(pem, None), x509.load_pem_x509_certificate(pem[pem.index(b"-----BEGIN CERTIFICATE"):])
        now = int(time.time())
        head = {"alg": "PS256", "typ": "JWT", "x5t#S256": b64(cert.fingerprint(hashes.SHA256()))}
        body = {"aud": aud, "iss": self.cfg["client_id"], "sub": self.cfg["client_id"], "jti": str(uuid.uuid4()), "nbf": now - 30, "exp": now + 300}
        msg = f"{b64(json.dumps(head).encode())}.{b64(json.dumps(body).encode())}"
        sig = key.sign(msg.encode(), padding.PSS(padding.MGF1(hashes.SHA256()), 32), hashes.SHA256())
        return f"{msg}.{b64(sig)}"

    def token(self):
        with self.lock:
            if time.time() < self.until - 120:
                return self.tok
            url = f"{self.login}/{self.cfg['tenant']}/oauth2/v2.0/token"
            form = {"client_id": self.cfg["client_id"], "scope": "https://graph.microsoft.com/.default", "grant_type": "client_credentials",
                    "client_assertion_type": "urn:ietf:params:oauth:client-assertion-type:jwt-bearer", "client_assertion": self.assertion(url)}
            d = json.loads(self.raw("POST", url, urllib.parse.urlencode(form).encode(), {"Content-Type": "application/x-www-form-urlencoded"})[1])
            self.tok, self.until = d["access_token"], time.time() + int(d.get("expires_in", 3600))
            return self.tok

    def raw(self, method, url, data=None, headers=None, tries=6):
        for n in range(tries):
            req = urllib.request.Request(url, data=data, method=method, headers=headers or {})
            try:
                with urllib.request.urlopen(req, timeout=120) as r:
                    return r.status, r.read(), r.headers
            except urllib.error.HTTPError as e:
                body = e.read()[:600].decode(errors="replace")
                if e.code in (429, 502, 503, 504) and n < tries - 1:   # it says how long to wait; asking sooner makes it longer
                    wait = min(float(e.headers.get("Retry-After") or 2 ** n), 300)
                    say("slowed", status=e.code, wait_s=wait)
                    time.sleep(wait)
                    continue
                m = re.search(r'"(?:message|error_description)"\s*:\s*"([^"]{1,300})', body)
                raise Refused(e.code, (m and m[1]) or body[:200]) from None
            except (urllib.error.URLError, TimeoutError, ConnectionError) as e:
                if n == tries - 1:
                    raise Refused(0, f"unreachable: {getattr(e, 'reason', e)}") from None
                time.sleep(2 ** n)

    def call(self, method, path, data=None, ctype="application/json", raw=False, headers=None):
        url = path if path.startswith("https://") or path.startswith(self.graph) else self.graph + path
        if not url.startswith(self.graph):   # a link in an answer never takes the token anywhere else
            raise Refused(0, "a link outside Microsoft Graph was not followed")
        h = {"Authorization": "Bearer " + self.token(), "Accept": "application/json", **(headers or {})}
        if data is not None:
            h["Content-Type"] = ctype
            data = data if isinstance(data, bytes) else json.dumps(data).encode()
        out = self.raw(method, url, data, h)[1]
        return out if raw else (json.loads(out) if out else {})


def quote(p):
    return urllib.parse.quote(str(p), safe="/")


def inside(root, rel):
    """`rel` under `root`, or None when it would land anywhere else."""
    p = PurePosixPath(rel)
    if p.is_absolute() or ".." in p.parts or not p.parts or "\\" in rel or "\0" in rel:
        return None
    root = Path(root).resolve()
    out = root.joinpath(*p.parts)
    return out if out.parent.resolve().is_relative_to(root) and not out.is_symlink() else None


def put(path, data, mode=0o640):
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name[:100]}.{os.getpid()}.partial")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, mode)
    with os.fdopen(fd, "wb") as f:
        f.write(data)
    os.replace(tmp, path)


class Connector:
    def __init__(self, cfg):
        self.cfg, self.g = cfg, Graph(cfg)
        self.mailboxes = [m["address"].lower() for m in cfg.get("mailboxes", [])]
        self.db = sqlite3.connect(cfg["state"], check_same_thread=False, timeout=30)
        self.db.executescript("""CREATE TABLE IF NOT EXISTS up (path TEXT PRIMARY KEY, sha TEXT, item TEXT, name TEXT, at INTEGER);
            CREATE TABLE IF NOT EXISTS down (item TEXT, folder TEXT, path TEXT, tag TEXT, PRIMARY KEY (item, folder));
            CREATE TABLE IF NOT EXISTS cursor (what TEXT PRIMARY KEY, link TEXT);
            CREATE TABLE IF NOT EXISTS mail (id TEXT PRIMARY KEY, mailbox TEXT, file TEXT, at INTEGER);
            CREATE TABLE IF NOT EXISTS sent (id TEXT PRIMARY KEY, state TEXT, mailbox TEXT, to_who TEXT, approved_by TEXT, sha TEXT, at INTEGER);""")
        self.db.commit()
        self.dblock, self._drive, self.last = threading.RLock(), None, {}

    def q(self, sql, *a):
        with self.dblock:
            r = self.db.execute(sql, a).fetchall()
            self.db.commit()
            return r

    # ── files ──
    def drive(self):
        """The one library this may use, found from the site's address and the library's name."""
        if not self._drive:
            u = urllib.parse.urlparse(self.cfg["site"])
            site = self.g.call("GET", f"/sites/{u.netloc}:{quote(u.path.rstrip('/'))}")
            want = self.cfg.get("library", "Documents")
            have = self.g.call("GET", f"/sites/{site['id']}/drives").get("value", [])
            hit = next((d for d in have if d["name"] == want), None)
            if not hit:
                raise Refused(404, f"no library named {want} on that site (there: {', '.join(d['name'] for d in have) or 'none'})")
            self._drive = hit["id"]
        return self._drive

    def up(self, f):
        root, n, bad = Path(f["here"]), 0, 0
        for p in sorted(root.rglob("*")) if root.is_dir() else []:
            rel = p.relative_to(root).as_posix()
            if p.is_symlink() or not p.is_file() or SKIP.search(rel) or inside(root, rel) is None:
                continue   # a link could name any file this user can read
            size = p.stat().st_size
            if time.time() - p.stat().st_mtime < f.get("settle", 5):
                continue   # still being written
            if size > BIG:
                bad += 1
                say("file_too_big", warn=True, file=rel, bytes=size)
                continue
            data = p.read_bytes()
            sha = hashlib.sha256(data).hexdigest()
            old = self.q("SELECT sha, item FROM up WHERE path=?", f["there"] + "/" + rel)
            if old and old[0][0] == sha:
                continue
            try:
                item = self.upload(f"{f['there'].strip('/')}/{rel}", data, old[0][1] if old else None)
            except Refused as e:
                bad += 1
                say("upload_refused", warn=True, file=rel, why=str(e))
                if e.code in (0, 401):
                    raise
                continue
            self.q("INSERT OR REPLACE INTO up VALUES (?,?,?,?,?)", f["there"] + "/" + rel, sha, item["id"], item["name"], int(time.time()))
            n += 1
        return {"up": n, "refused": bad}

    def upload(self, path, data, item):
        """A file of ours is replaced by its next version, which SharePoint keeps. Anything else with that name is not."""
        base = f"/drives/{self.drive()}/" + (f"items/{item}" if item else f"root:/{quote(path)}:")
        how = "replace" if item else "rename"
        if len(data) <= SMALL:
            return self.g.call("PUT", f"{base}/content?@microsoft.graph.conflictBehavior={how}", data, "application/octet-stream")
        s = self.g.call("POST", f"{base}/createUploadSession", {"item": {"@microsoft.graph.conflictBehavior": how}})
        self.theirs(s["uploadUrl"])
        for i in range(0, len(data), PART):   # the session's address carries its own permission; the token is not sent to it
            part = data[i:i + PART]
            out = self.g.raw("PUT", s["uploadUrl"], part, {"Content-Range": f"bytes {i}-{i + len(part) - 1}/{len(data)}"})[1]
        return json.loads(out)

    def down(self, f):
        root, there = Path(f["here"]), f["there"].strip("/")
        root.mkdir(parents=True, exist_ok=True)
        key = "down:" + there
        cur = self.q("SELECT link FROM cursor WHERE what=?", key)
        link = cur[0][0] if cur else f"/drives/{self.drive()}/root:/{quote(there)}:/delta"
        n = gone = bad = 0
        while True:
            try:
                page = self.g.call("GET", link)
            except Refused as e:
                if e.code != 410:
                    raise
                say("started_over", folder=there)   # Microsoft forgot where we were: read the folder again
                self.q("DELETE FROM cursor WHERE what=?", key)
                link = f"/drives/{self.drive()}/root:/{quote(there)}:/delta"
                continue
            for it in page.get("value", []):
                have = self.q("SELECT path, tag FROM down WHERE item=? AND folder=?", it["id"], there)
                if "deleted" in it:
                    if have:
                        p = inside(root, have[0][0])
                        if p and p.exists():
                            p.unlink()
                        self.q("DELETE FROM down WHERE item=? AND folder=?", it["id"], there)
                        gone += 1
                    continue
                if "file" not in it:
                    continue
                parent = urllib.parse.unquote(it.get("parentReference", {}).get("path", "")).partition("root:/")[2]
                rel = (parent[len(there):].strip("/") + "/" + it["name"]).strip("/")
                p = inside(root, rel) if parent == there or parent.startswith(there + "/") else None
                if not p or it.get("size", 0) > BIG:
                    bad += 1
                    say("file_not_copied", warn=True, file=it["name"], bytes=it.get("size"))
                    continue
                if have and have[0] == (rel, it.get("cTag")) and p.exists():
                    continue
                put(p, self.content(it))
                if have and have[0][0] != rel and (o := inside(root, have[0][0])) and o.exists():
                    o.unlink()   # renamed or moved over there
                self.q("INSERT OR REPLACE INTO down VALUES (?,?,?,?)", it["id"], there, rel, it.get("cTag"))
                n += 1
            if page.get("@odata.nextLink"):
                link = page["@odata.nextLink"]
                continue
            self.q("INSERT OR REPLACE INTO cursor VALUES (?,?)", key, page["@odata.deltaLink"])
            return {"down": n, "removed": gone, "refused": bad}

    def theirs(self, url):
        """Files travel to and from the site's own host, whatever address an answer names."""
        host = urllib.parse.urlparse(url).netloc
        if host not in [urllib.parse.urlparse(self.cfg["site"]).netloc, *self.cfg.get("transfer_hosts", [])]:
            raise Refused(0, f"a file on another host was not followed: {host}")
        return url

    def content(self, it):
        u = it.get("@microsoft.graph.downloadUrl")
        return self.g.raw("GET", self.theirs(u))[1] if u else self.g.call("GET", f"/drives/{self.drive()}/items/{it['id']}/content", raw=True)

    # ── mail in ──
    def mail(self, m):
        box, root = m["address"].lower(), Path(m["here"])
        root.mkdir(parents=True, exist_ok=True)
        key = "mail:" + box
        cur = self.q("SELECT link FROM cursor WHERE what=?", key)
        since = m.get("since") or time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - 86400))
        first = (f"/users/{quote(box)}/mailFolders/inbox/messages/delta?$select=subject,from,toRecipients,ccRecipients,receivedDateTime,"
                 f"body,hasAttachments,internetMessageId,conversationId&$filter=receivedDateTime+ge+{since}")
        link, n = cur[0][0] if cur else first, 0
        while True:
            try:
                page = self.g.call("GET", link, headers={"Prefer": 'outlook.body-content-type="text", odata.maxpagesize=50'})
            except Refused as e:
                if e.code != 410:
                    raise
                say("started_over", mailbox=box)
                link = first
                self.q("DELETE FROM cursor WHERE what=?", key)
                continue
            for x in page.get("value", []):
                if "@removed" in x or self.q("SELECT 1 FROM mail WHERE id=?", x["id"]):
                    continue
                name = hashlib.sha256(x["id"].encode()).hexdigest()[:24]
                who = lambda r: {"name": r["emailAddress"].get("name", ""), "address": r["emailAddress"].get("address", "")}
                files = self.attachments(box, x["id"], root / name) if x.get("hasAttachments") else []
                put(root / f"{name}.json", json.dumps({
                    "id": x["id"], "mailbox": box, "received": x.get("receivedDateTime"), "subject": x.get("subject") or "",
                    "from": who(x["from"]) if x.get("from") else {}, "to": [who(r) for r in x.get("toRecipients", [])],
                    "cc": [who(r) for r in x.get("ccRecipients", [])], "text": (x.get("body") or {}).get("content", ""),
                    "message_id": x.get("internetMessageId"), "conversation": x.get("conversationId"), "attachments": files}, indent=1).encode())
                self.q("INSERT INTO mail VALUES (?,?,?,?)", x["id"], box, name + ".json", int(time.time()))
                n += 1
            if page.get("@odata.nextLink"):
                link = page["@odata.nextLink"]
                continue
            self.q("INSERT OR REPLACE INTO cursor VALUES (?,?)", key, page["@odata.deltaLink"])
            return {"new": n}

    def attachments(self, box, mid, into):
        out = []
        for i, a in enumerate(self.g.call("GET", f"/users/{quote(box)}/messages/{quote(mid)}/attachments").get("value", [])):
            if a.get("@odata.type") != "#microsoft.graph.fileAttachment" or a.get("size", 0) > BIG or "contentBytes" not in a:
                out.append({"name": a.get("name"), "saved": None})
                continue
            safe = re.sub(r"[^\w.() -]", "_", a.get("name") or "file").lstrip(".")[-120:] or "file"
            put(into / f"{i + 1}-{safe}", base64.b64decode(a["contentBytes"]))
            out.append({"name": a.get("name"), "saved": f"{into.name}/{i + 1}-{safe}", "type": a.get("contentType")})
        return out

    # ── mail out ──
    def send(self, d):
        """(status, answer). Refuses anything not approved by a named person, or for an address outside `send_to`."""
        mid, box, who = str(d.get("id") or ""), str(d.get("mailbox") or "").lower(), str(d.get("approved_by") or "").strip()
        to = [a for _, a in getaddresses([str(x) for x in (d.get("to") or [])])]
        cc = [a for _, a in getaddresses([str(x) for x in (d.get("cc") or [])])]
        if not re.fullmatch(r"[\w.:-]{6,120}", mid) or box not in self.mailboxes or not to or not d.get("body"):
            return 400, "id, a mailbox from the config, to and body are needed"
        if not who:
            say("send_unapproved", warn=True, id=mid)
            return 403, "nobody's approval is named"
        allow = [x.lower().lstrip("@") for x in self.cfg.get("send_to", [])]
        out = [a for a in to + cc if not re.fullmatch(r"[^@\s,;<>]+@[^@\s,;<>]+", a) or ("*" not in allow and a.rsplit("@", 1)[1].lower() not in allow)]
        if out:
            say("send_outside", warn=True, id=mid, to=",".join(out)[:200], approved_by=who)
            return 403, f"not on the list of domains this may write to: {', '.join(out)}"
        sha = hashlib.sha256(json.dumps([box, to, cc, d.get("subject"), d["body"], d.get("reply_to_id")]).encode()).hexdigest()
        with self.dblock:
            old = self.q("SELECT state, sha FROM sent WHERE id=?", mid)
            if old:
                if old[0][1] != sha:
                    return 409, "that id was used for another message"
                return (200, "already sent") if old[0][0] == "sent" else (409, "nobody knows whether it went: look in Sent Items")
            self.q("INSERT INTO sent VALUES (?,?,?,?,?,?,?)", mid, "sending", box, ",".join(to + cc), who, sha, int(time.time()))
        rcpt = lambda xs: [{"emailAddress": {"address": a}} for a in xs]
        msg = {"subject": str(d.get("subject") or ""), "body": {"contentType": "Text", "content": str(d["body"])}, "toRecipients": rcpt(to), "ccRecipients": rcpt(cc)}
        try:
            if d.get("reply_to_id"):
                self.g.call("POST", f"/users/{quote(box)}/messages/{quote(d['reply_to_id'])}/reply", {"message": {k: msg[k] for k in ("toRecipients", "ccRecipients", "body")}})
            else:
                self.g.call("POST", f"/users/{quote(box)}/sendMail", {"message": msg, "saveToSentItems": True})
        except Refused as e:
            # A plain no means it did not go. Anything else is unknown, and is never tried again by itself.
            state = "refused" if e.code in (400, 401, 403, 404) else "unknown"
            self.q("DELETE FROM sent WHERE id=?" if state == "refused" else "UPDATE sent SET state='unknown' WHERE id=?", mid)
            say("send_" + state, warn=True, id=mid, why=str(e))
            return 502, f"{state}: {e}" + ("" if state == "refused" else ". Look in Sent Items before sending it again")
        self.q("UPDATE sent SET state='sent' WHERE id=?", mid)
        say("sent", id=mid, mailbox=box, to=",".join(to + cc)[:200], approved_by=who)
        return 200, "sent"

    def sign_mail(self, frm, to, raw):
        """One email from Signatures: (SMTP code, words). Its headers say the same as the envelope, so nothing else is let through."""
        box, to = str(self.cfg.get("sign_from") or "").lower(), to.lower()
        allow = [x.lower().lstrip("@") for x in self.cfg.get("sign_to") or self.cfg.get("send_to", [])]
        if not re.fullmatch(r"[^@\s,;<>]+@[^@\s,;<>]+", to) or ("*" not in allow and to.rsplit("@", 1)[1] not in allow):
            say("sign_outside", warn=True, to=to[:200])
            return 550, "this address is not on the list of who may be asked to sign (sign_to)"
        m = message_from_bytes(raw)
        said = lambda *names: [a.lower() for _, a in getaddresses([str(v) for n in names for v in m.get_all(n, [])])]
        if frm.lower() != box or said("From", "Sender") != [box] or said("To", "Cc", "Bcc") != [to]:
            say("sign_mismatch", warn=True, to=to[:200])
            return 550, "the message is not from the signing mailbox to the one address it was given for"
        if len(raw) > MAIL_MAX:
            say("sign_too_large", to=to[:200], bytes=len(raw))
            return 552, "the message is too large for this mailbox"
        try:
            self.g.call("POST", f"/users/{quote(box)}/sendMail", base64.b64encode(raw), "text/plain")
        except Refused as e:
            say("sign_failed", warn=True, to=to[:200], why=str(e))
            return (552, "the message is too large for this mailbox") if e.code == 413 else (451, f"Microsoft did not take it: {e}"[:300])
        say("sign_sent", mailbox=box, to=to[:200])
        return 250, "sent"

    # ── a pass ──
    def once(self):
        ok = True
        jobs = [(f"files {f['way']} {f['there']}", self.up if f["way"] == "up" else self.down, f) for f in self.cfg.get("folders", [])]
        jobs += [("mail " + m["address"], self.mail, m) for m in self.cfg.get("mailboxes", [])]
        for name, fn, arg in jobs:
            try:
                r = fn(arg)
                self.last[name] = {"ok": not r.get("refused"), "at": int(time.time()), **r}
                if any(v for v in r.values()):
                    say("pass", job=name, **r)
            except (Refused, OSError, KeyError, ValueError) as e:
                self.last[name] = {"ok": False, "at": int(time.time()), "why": str(e)[:300]}
                say("pass_failed", warn=True, job=name, why=str(e)[:300])
            ok = ok and self.last[name]["ok"]
        return ok

    def check(self):
        """Each thing the customer's administrator set up, tried."""
        rows = []

        def t(name, fn):
            try:
                rows.append((name, True, str(fn() or "ok")))
            except (Refused, OSError, KeyError, ValueError) as e:
                rows.append((name, False, str(e)[:300]))
        t("signs in to their tenant", lambda: self.g.token() and f"tenant {self.cfg['tenant']}")
        t("reads their site", lambda: f"library {self.cfg.get('library', 'Documents')} {self.drive()[:12]}...")
        for f in self.cfg.get("folders", []):
            t(f"sees the folder {f['there']}", lambda f=f: self.g.call("GET", f"/drives/{self.drive()}/root:/{quote(f['there'].strip('/'))}:")["name"])
        for m in self.mailboxes:
            t(f"reads {m}", lambda m=m: self.g.call("GET", f"/users/{quote(m)}/mailFolders/inbox")["displayName"])
        # The other half of least access: what it must NOT be able to do.
        for m in self.cfg.get("must_not_read", []):
            def no(m=m):
                try:
                    self.g.call("GET", f"/users/{quote(m)}/mailFolders/inbox")
                except Refused as e:
                    if e.code in (403, 404):
                        return f"refused ({e.code})"
                    raise
                raise ValueError("it CAN read this mailbox: the mailbox rule is not in place")
            t(f"cannot read {m}", no)
        return rows


def handler(c, token):
    class H(http.server.BaseHTTPRequestHandler):
        def answer(self, code, d):
            b = json.dumps(d).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)

        def allowed(self):
            return hmac.compare_digest(self.headers.get("Authorization", ""), "Bearer " + token)

        def do_GET(self):
            if self.path == "/health":
                return self.answer(200, {"ok": bool(c.last) and all(x["ok"] for x in c.last.values()), "measured": bool(c.last), "jobs": len(c.last)})
            if not self.allowed():
                return self.answer(401, {"error": "unauthorized"})
            self.answer(200, {"jobs": c.last}) if self.path == "/status" else self.answer(404, {"error": "not found"})

        def do_POST(self):
            if not self.allowed():
                say("send_unauthorized", warn=True)
                return self.answer(401, {"error": "unauthorized"})
            n = int(self.headers.get("Content-Length") or 0)
            if self.path != "/send" or not 0 < n < 2_000_000:
                return self.answer(404, {"error": "not found"})
            try:
                d = json.loads(self.rfile.read(n))
                code, why = c.send(d) if isinstance(d, dict) else (400, "a JSON object is needed")
            except ValueError:
                code, why = 400, "that is not JSON"
            self.answer(code, {"ok": code == 200, "result": why})

        def log_message(self, *a):
            pass
    return H


def signing_door(c, password):
    """The part of SMTP that Signatures speaks: its password, one sender, one address, one message."""
    class S(socketserver.StreamRequestHandler):
        timeout = 60

        def tell(self, code, words, more=False):
            self.wfile.write(f"{code}{'-' if more else ' '}{re.sub(r'[^ -~]+', ' ', words)}\r\n".encode())

        def handle(self):
            ok, frm, to, bad = False, "", "", 0
            self.tell(220, "amux signing mail")
            while bad < 5:
                line = self.rfile.readline(4096)
                if not line.endswith(b"\n"):
                    return
                verb, _, rest = line.decode("ascii", "replace").strip().partition(" ")
                verb, addr = verb.upper(), re.match(r"(?:FROM|TO):\s*<([^<>]*)>", rest, re.I)
                if verb == "QUIT":
                    return self.tell(221, "bye")
                if verb in ("EHLO", "HELO"):
                    self.tell(250, "amux", more=True)
                    self.tell(250, "8BITMIME", more=True)
                    self.tell(250, "AUTH PLAIN")
                elif verb == "AUTH":
                    try:
                        got = base64.b64decode(rest.split(" ")[1]).split(b"\0")[-1]
                    except (IndexError, ValueError):
                        got = b""
                    ok = hmac.compare_digest(got, password.encode())
                    if not ok:
                        bad += 1
                        say("sign_unauthorized", warn=True)
                        time.sleep(0.2 * bad)
                    self.tell(*((235, "ok") if ok else (535, "wrong password")))
                elif verb in ("RSET", "NOOP"):
                    frm, to = ("", "") if verb == "RSET" else (frm, to)
                    self.tell(250, "ok")
                elif not ok:
                    bad += 1
                    self.tell(530, "sign in first")
                elif verb == "MAIL" and addr:
                    frm, to = addr[1], ""
                    self.tell(250, "ok")
                elif verb == "RCPT" and addr and frm:
                    if to:
                        self.tell(452, "one address at a time")
                    else:
                        to = addr[1]
                        self.tell(250, "ok")
                elif verb == "DATA" and to:
                    self.tell(354, "go on")
                    raw, over = bytearray(), False
                    while True:
                        x = self.rfile.readline(1 << 16)
                        if not x:
                            return
                        if x == b".\r\n":
                            break
                        over = over or len(raw) > 8 * MAIL_MAX
                        if not over:
                            raw += x[1:] if x.startswith(b".") else x
                    self.tell(*((552, "the message is too large for this mailbox") if over else c.sign_mail(frm, to, bytes(raw))))
                    frm = to = ""
                else:
                    bad += 1
                    self.tell(503, "not now")

    class Door(socketserver.ThreadingTCPServer):
        allow_reuse_address = daemon_threads = True
    return Door(("127.0.0.1", int(c.cfg.get("sign_port", 8897))), S)


def main():
    if len(sys.argv) != 3 or sys.argv[2] not in ("check", "once", "serve"):
        raise SystemExit(__doc__)
    os.umask(0o027)
    c = Connector(json.loads(Path(sys.argv[1]).read_text()))
    if sys.argv[2] == "check":
        rows = c.check()
        for name, ok, detail in rows:
            print(f"{'PASS' if ok else 'FAIL'}  {name}  ({detail})")
        say("checked", ok=all(r[1] for r in rows), n_considered=len(rows))
        raise SystemExit(0 if all(r[1] for r in rows) else 1)
    if sys.argv[2] == "once":
        raise SystemExit(0 if c.once() else 1)
    token = Path(c.cfg["app_key"]).read_text().strip()
    if len(token) < 32:
        raise SystemExit("the app's key is shorter than 32 characters")
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", int(c.cfg.get("port", 8895))), handler(c, token))
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    if c.cfg.get("sign_from"):
        password = Path(c.cfg["sign_key"]).read_text().strip()
        if c.cfg["sign_from"].lower() not in c.mailboxes or len(password) < 32:
            raise SystemExit("sign_from is one of the mailboxes, and its password is 32 characters or more")
        door = signing_door(c, password)
        threading.Thread(target=door.serve_forever, daemon=True).start()
        say("signing", port=door.server_address[1], mailbox=c.cfg["sign_from"])
    say("serving", port=srv.server_address[1], folders=len(c.cfg.get("folders", [])), mailboxes=len(c.mailboxes))
    while True:
        c.once()
        time.sleep(int(c.cfg.get("every", 60)))


if __name__ == "__main__":
    main()
