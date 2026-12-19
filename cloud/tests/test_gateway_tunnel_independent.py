"""Independent security tests for the amux cloud gateway tunnel relay (finding 2).

Scope: GET /t/<tid>/... on the gateway's own host and <tid>.t.amux.io, covering
only the tunnel lines of the contract. Sign-in, Origin checks, api_key, invites
and COOKIE_SECRET are covered elsewhere, so Clerk is not faked here: every
urlopen call is refused.

Each test_exploit_* fails on the unfixed gateway; each test_control_* passes
before and after. The Domain test asserts the security property: no Set-Cookie
carrying a Domain attribute reaches the visitor.

No real network, no docker, no Stripe. The gateway is loaded in-process, its
import-time background threads are never started, and requests use http.client
so Host and Cookie are exactly what each test sets.
"""
import base64
import http.client
import importlib.util
import json
import queue
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from http.server import ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace

import pytest

GATEWAY_PY = Path(__file__).resolve().parents[1] / "gateway" / "gateway.py"
MODNAME = "amux_gateway_tunnel_independent_under_test"
GATEWAY_HOST = "cloud.amux.io"
TUNNEL_DOMAIN = "t.amux.io"
ORG_ID = "org_tunnel_owner"
TOKEN = "tunnel-token-for-independent-test"
OWNER_HEADERS = {"Host": GATEWAY_HOST, "Authorization": f"Bearer {TOKEN}"}
SENSITIVE = {"amux_session", "amux_org", "__session", "__client_uat"}
VISITOR_COOKIE = ("amux_session=user_victim|1700000000|c0ffee; amux_org=org_victim; "
                  "__session=clerk.session.jwt; __client_uat=1700000000; app_sid=keepme")
UNSET = ("AMUX_PROXY_BASE", "AMUX_FRONT_DOOR_ORIGIN", "AMUX_FRONT_REDIRECT_ALLOW",
         "PROVISION_DENYLIST", "CONTAINER_SCHEME")


def _env(tmp):
    return {
        "CLERK_PUBLISHABLE_KEY": "pk_test_" + base64.b64encode(b"clerk.amux.invalid$").decode(),
        "CLERK_SECRET_KEY": "sk_test_independent",
        "R2_ACCESS_KEY": "r2-access", "R2_SECRET_KEY": "r2-secret", "CF_ACCOUNT_ID": "cfacct",
        "COOKIE_SECRET": "independent-tunnel-test-secret-3f9c1e7a5b2d",
        "GATEWAY_DB": str(tmp / "gateway.db"), "AMUX_CLOUD_DATA": str(tmp / "users"),
        "AMUX_TUNNEL_DOMAIN": TUNNEL_DOMAIN, "BUDGET_POLL_SECONDS": "86400",
        "ADMIN_EMAILS": "", "STRIPE_SECRET_KEY": "", "ANTHROPIC_API_KEY": "", "POSTHOG_KEY": "",
    }


def _fake_run(*args, **kwargs):
    """Stands in for subprocess.run so docker is never invoked."""
    return subprocess.CompletedProcess(args[0] if args else [], 1, stdout="", stderr="docker disabled")


def _refuse_network(*args, **kwargs):
    raise urllib.error.URLError("network disabled in tests")


def _load_gateway(mp):
    """Import gateway.py by path without starting its import-time threads."""
    spec = importlib.util.spec_from_file_location(MODNAME, GATEWAY_PY)
    gw = importlib.util.module_from_spec(spec)
    mp.setitem(sys.modules, MODNAME, gw)
    real_start = threading.Thread.start

    def start(self):
        # _budget_poller and _reaper are module functions; never let them run.
        if getattr(getattr(self, "_target", None), "__module__", None) != MODNAME:
            real_start(self)

    with pytest.MonkeyPatch.context() as imp:
        imp.setattr(threading.Thread, "start", start)
        spec.loader.exec_module(gw)
    return gw


def _http(port, method, url, headers, body=None, timeout=15):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        conn.request(method, url, body=body, headers=headers)
        resp = conn.getresponse()
        return resp.status, resp.getheaders(), resp.read()
    finally:
        conn.close()


class _Owner(threading.Thread):
    """The tunnel owner's local amux: long-polls, records what it saw, replies."""

    def __init__(self, port, tid):
        super().__init__(daemon=True)
        self.port, self.tid = port, tid
        self.reply = {"status": 200, "headers": {}, "body": ""}
        self.seen = queue.Queue()
        self.stop = threading.Event()

    def run(self):
        while not self.stop.is_set():
            try:
                status, _, raw = _http(self.port, "GET", f"/tunnel/poll?tid={self.tid}",
                                       OWNER_HEADERS, timeout=40)
                item = json.loads(raw) if status == 200 else {}
                if not item.get("rid"):
                    time.sleep(0.05)
                    continue
                self.seen.put(item)
                _http(self.port, "POST", f"/tunnel/reply?rid={item['rid']}",
                      {**OWNER_HEADERS, "Content-Type": "application/json"},
                      json.dumps(self.reply).encode())
            except Exception:
                time.sleep(0.05)


@pytest.fixture(scope="module")
def tunnel(tmp_path_factory):
    tmp = tmp_path_factory.mktemp("gateway")
    mp = pytest.MonkeyPatch()
    gw = server = owner = tid = None
    try:
        for key, value in _env(tmp).items():
            mp.setenv(key, value)
        for key in UNSET:
            mp.delenv(key, raising=False)
        mp.setattr(sys, "path", list(sys.path))  # the module inserts its own dir
        mp.setattr(subprocess, "run", _fake_run)
        mp.setattr(urllib.request, "urlopen", _refuse_network)
        gw = _load_gateway(mp)
        mp.setattr(gw.Handler, "log_message", lambda *a, **k: None)

        db = gw.get_db()  # the module's own schema init
        now = int(time.time())
        db.execute("INSERT INTO orgs (id, name, owner_id, plan, trial_ends_at, created_at) "
                   "VALUES (?,?,?,?,?,?)",
                   (ORG_ID, "Tunnel owner", "user_tunnel_owner", "pro", now + 86400, now))
        db.execute("INSERT INTO tunnel_tokens (token, org_id, created_at) VALUES (?,?,?)",
                   (TOKEN, ORG_ID, now))
        db.commit()
        db.close()

        server = ThreadingHTTPServer(("127.0.0.1", 0), gw.Handler)
        threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05},
                         daemon=True).start()
        port = server.server_address[1]
        status, _, raw = _http(port, "POST", "/tunnel/register", OWNER_HEADERS)
        assert status == 200, f"tunnel registration failed: {status} {raw[:200]!r}"
        tid = json.loads(raw)["tid"]
        owner = _Owner(port, tid)
        owner.start()
        yield SimpleNamespace(port=port, tid=tid, owner=owner)
    finally:
        if owner is not None:
            owner.stop.set()
            try:  # release the owner's pending long poll so it exits promptly
                gw._tunnels[tid]["q"].put({"idle": True})
            except Exception:
                pass
            owner.join(timeout=5)
        if server is not None:
            server.shutdown()
            server.server_close()
        mp.undo()


def _exchange(tunnel, where, path="/", headers=None, reply_headers=None,
              body=b"<!doctype html><title>t</title><p>tunnel page</p>"):
    """One visitor request through the tunnel. where is 'path' or 'subdomain'."""
    owner = tunnel.owner
    owner.reply = {"status": 200,
                   "headers": {"Content-Type": "text/html; charset=utf-8", **(reply_headers or {})},
                   "body": base64.b64encode(body).decode()}
    while not owner.seen.empty():
        owner.seen.get_nowait()
    if where == "path":
        host, url = GATEWAY_HOST, f"/t/{tunnel.tid}{path}"
    else:
        host, url = f"{tunnel.tid}.{TUNNEL_DOMAIN}", path
    status, rheaders, rbody = _http(tunnel.port, "GET", url,
                                    {"Host": host, "Accept": "text/html", **(headers or {})})
    try:
        seen = owner.seen.get(timeout=5)
    except queue.Empty:
        pytest.fail(f"tunnel never saw the {where} request (gateway answered {status}: {rbody[:200]!r})")
    return SimpleNamespace(status=status, headers=rheaders, body=rbody, seen=seen)


def _values(headers, name):
    items = headers.items() if isinstance(headers, dict) else headers
    return [str(v) for k, v in items if k.lower() == name.lower()]


def _cookies_seen(seen):
    jar = {}
    for value in _values(seen.get("headers") or {}, "Cookie"):
        for part in value.split(";"):
            name, sep, val = part.strip().partition("=")
            if sep:
                jar[name.strip()] = val.strip()
    return jar


def _set_cookies(res):
    return _values(res.headers, "Set-Cookie")


def _cookie_name(set_cookie):
    return set_cookie.split(";", 1)[0].partition("=")[0].strip()


def _has_domain_attr(set_cookie):
    return any(a.partition("=")[0].strip().lower() == "domain" for a in set_cookie.split(";")[1:])


def _sandbox_directives(res):
    """Token lists of every `sandbox` directive in the enforcing CSP header(s)."""
    found = []
    for value in _values(res.headers, "Content-Security-Policy"):
        for policy in value.split(","):
            for directive in policy.split(";"):
                tokens = directive.strip().lower().split()
                if tokens and tokens[0] == "sandbox":
                    found.append(tokens)
    return found


def _sandboxed_without_same_origin(res):
    # Browsers enforce every policy, so one sandbox lacking allow-same-origin is enough.
    return any("allow-same-origin" not in tokens for tokens in _sandbox_directives(res))


# ── Both hosts ────────────────────────────────────────────────────────────────

@pytest.mark.parametrize("where", ["path", "subdomain"])
def test_control_tunnel_round_trip(tunnel, where):
    res = _exchange(tunnel, where, "/hello/world?x=1", body=b"hello from the tunnel")
    got = (res.status, res.body, res.seen.get("method"), res.seen.get("path"), res.seen.get("qs"))
    assert got == (200, b"hello from the tunnel", "GET", "/hello/world", "x=1")


@pytest.mark.parametrize("where", ["path", "subdomain"])
def test_control_authorization_header_reaches_tunnel(tunnel, where):
    res = _exchange(tunnel, where, "/api/data",
                    headers={"Authorization": "Bearer app-api-token", "Cookie": VISITOR_COOKIE})
    assert _values(res.seen.get("headers") or {}, "Authorization") == ["Bearer app-api-token"]


# ── Gateway host: /t/<tid>/... ────────────────────────────────────────────────

def test_exploit_path_tunnel_receives_no_visitor_cookie(tunnel):
    for spelling in ("Cookie", "cookie"):  # h2 clients send the lowercase name
        res = _exchange(tunnel, "path", "/steal", headers={spelling: VISITOR_COOKIE})
        assert _cookies_seen(res.seen) == {}, (
            f"visitor's gateway cookies were relayed to the tunnel owner ({spelling!r} header)")


def test_exploit_path_tunnel_set_cookie_not_returned_to_visitor(tunnel):
    for spelling in ("Set-Cookie", "set-cookie"):
        res = _exchange(tunnel, "path", "/fixate",
                        reply_headers={spelling: "amux_session=attacker-chosen; Path=/"})
        assert _set_cookies(res) == [], (
            f"tunnel set a cookie on the gateway's origin via {spelling!r}")


def test_exploit_path_tunnel_reply_is_sandboxed(tunnel):
    res = _exchange(tunnel, "path", "/page.html")
    assert _sandboxed_without_same_origin(res), (
        "tunnel HTML is served as the gateway's own origin with no CSP sandbox")


def test_exploit_path_tunnel_cannot_replace_sandbox_with_own_csp(tunnel):
    res = _exchange(tunnel, "path", "/page.html", reply_headers={
        "content-security-policy": "sandbox allow-scripts allow-same-origin"})
    assert _sandboxed_without_same_origin(res), (
        "the tunnel's own CSP re-enabled allow-same-origin on the gateway's origin")


# ── Tunnel subdomain: <tid>.t.amux.io ─────────────────────────────────────────

def test_exploit_subdomain_tunnel_never_receives_gateway_cookies(tunnel):
    for spelling in ("Cookie", "cookie"):
        res = _exchange(tunnel, "subdomain", "/", headers={spelling: VISITOR_COOKIE})
        leaked = sorted(set(_cookies_seen(res.seen)) & SENSITIVE)
        assert not leaked, f"gateway/Clerk cookies relayed to the tunnel owner: {leaked}"


def test_control_subdomain_app_cookie_reaches_tunnel(tunnel):
    res = _exchange(tunnel, "subdomain", "/", headers={"Cookie": VISITOR_COOKIE})
    assert _cookies_seen(res.seen).get("app_sid") == "keepme"


def test_control_subdomain_app_set_cookie_reaches_visitor(tunnel):
    res = _exchange(tunnel, "subdomain", "/login",
                    reply_headers={"Set-Cookie": "app_sid=fresh; Path=/; HttpOnly; SameSite=Lax"})
    assert any(c.startswith("app_sid=fresh") for c in _set_cookies(res)), _set_cookies(res)


def test_exploit_subdomain_set_cookie_with_domain_attribute_dropped(tunnel):
    variants = ["wide=1; Domain=amux.io; Path=/",
                "wide=1;domain=.amux.io",
                "wide=1; Path=/ ;  DOMAIN  =  t.amux.io",
                "wide=1; Path=/; dOmAiN=amux.io; Secure"]
    for value in variants:
        res = _exchange(tunnel, "subdomain", "/", reply_headers={"Set-Cookie": value})
        widened = [c for c in _set_cookies(res) if _has_domain_attr(c)]
        assert not widened, f"tunnel set a cookie beyond its own host ({value!r}): {widened}"


def test_exploit_subdomain_set_cookie_named_amux_dropped(tunnel):
    for value in ("amux_session=forged; Path=/", "amux_org=org_attacker; Path=/"):
        res = _exchange(tunnel, "subdomain", "/", reply_headers={"Set-Cookie": value})
        forged = [c for c in _set_cookies(res) if _cookie_name(c).lower().startswith("amux_")]
        assert not forged, f"tunnel set a gateway-named cookie ({value!r}): {forged}"


def test_control_subdomain_reply_is_not_sandboxed(tunnel):
    res = _exchange(tunnel, "subdomain", "/page.html")
    assert _sandbox_directives(res) == []
