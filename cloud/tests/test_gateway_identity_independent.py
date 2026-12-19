"""Independent security tests for the amux cloud gateway (cloud/gateway/gateway.py).

Scope: identity at login, Origin check on cookie-authenticated writes, org api_key,
invites, and the COOKIE_SECRET fallback. Tunnels are covered by another test.
test_exploit_* fail on the vulnerable code; test_control_* pass before and after.
No real network, docker or Stripe: urlopen answers only Clerk's user API from CLERK
below, subprocess.run is a stub, and tokens are fakes of the form fake|<uid>|<email claim>.
"""
import base64, hashlib, hmac, http.client, importlib.util, io, json, secrets, sqlite3
import subprocess, sys, threading, time, urllib.error, urllib.request, uuid
from http.server import ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace

import pytest

GATEWAY_PY = Path(__file__).resolve().parents[1] / "gateway" / "gateway.py"
HOST, OWN = "cloud.amux.io", "https://cloud.amux.io"
TUNNEL_ORIGIN = "https://0123456789abcdef.t.amux.io"
ADMIN = "boss@amux-admin.test"
CLERK_USERS = "https://api.clerk.com/v1/users/"
CLERK = {}  # user_id -> (email, verification status); missing or None = Clerk unreachable
ENV = {
    "CLERK_PUBLISHABLE_KEY": "pk_test_" + base64.b64encode(b"clerk.amux.invalid$").decode(),
    "CLERK_SECRET_KEY": "sk_test_unused", "R2_ACCESS_KEY": "r2", "R2_SECRET_KEY": "r2",
    "CF_ACCOUNT_ID": "acct", "ADMIN_EMAILS": ADMIN, "AMUX_PROXY_BASE": OWN,
    "AMUX_FRONT_DOOR_ORIGIN": OWN, "AMUX_TUNNEL_DOMAIN": "t.amux.io", "ANTHROPIC_API_KEY": "",
    "STRIPE_SECRET_KEY": "", "PROVISION_DENYLIST": "", "CONTAINER_SCHEME": "http",
    "TRIAL_DAYS": "7", "BUDGET_POLL_SECONDS": "86400",
}


class _Resp(io.BytesIO):
    status, headers = 200, {}

    def getcode(self):
        return 200


def _fake_urlopen(req, *a, **kw):
    url = str(getattr(req, "full_url", req))
    if not url.startswith(CLERK_USERS):
        raise urllib.error.URLError("network disabled in tests: " + url)
    uid = url[len(CLERK_USERS):].split("?")[0].split("/")[0]
    rec = CLERK.get(uid)
    if rec is None:
        raise urllib.error.URLError("clerk unreachable")
    email, status = rec
    return _Resp(json.dumps({
        "id": uid, "primary_email_address_id": "idn_1",
        "email_addresses": [{"id": "idn_1", "email_address": email,
                             "verification": {"status": status}}]}).encode())


def _fake_run(*a, **kw):  # docker is never called
    return SimpleNamespace(args=a[0] if a else kw.get("args"), returncode=1, stdout="", stderr="")


def _fake_verify(token):
    parts = (token or "").split("|")
    if len(parts) != 3 or parts[0] != "fake":
        raise ValueError("bad token")
    return parts[1], parts[2]


def _start(world, name, cookie_secret):
    mp, db = world.mp, str(world.tmp / f"{name}.db")
    mp.setenv("GATEWAY_DB", db)
    mp.setenv("AMUX_CLOUD_DATA", str(world.tmp / f"{name}-users"))
    if cookie_secret is None:
        mp.delenv("COOKIE_SECRET", raising=False)
    else:
        mp.setenv("COOKIE_SECRET", cookie_secret)
    spec = importlib.util.spec_from_file_location(name, GATEWAY_PY)
    mod = importlib.util.module_from_spec(spec)
    mp.setitem(sys.modules, name, mod)
    real_start = threading.Thread.start
    threading.Thread.start = lambda self: None  # the pollers started at import must never run
    try:
        spec.loader.exec_module(mod)
    finally:
        threading.Thread.start = real_start
    mod.get_db().close()
    mp.setattr(mod, "verify_clerk_token", _fake_verify)
    httpd = ThreadingHTTPServer(("127.0.0.1", 0), mod.Handler)
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    srv = SimpleNamespace(mod=mod, httpd=httpd, port=httpd.server_address[1], db=db)
    world.servers.append(srv)
    return srv


@pytest.fixture(scope="module")
def world(tmp_path_factory):
    mp, saved_path = pytest.MonkeyPatch(), list(sys.path)
    w = SimpleNamespace(mp=mp, tmp=tmp_path_factory.mktemp("gateway"), servers=[])
    try:
        for k, v in ENV.items():
            mp.setenv(k, v)
        mp.setattr(urllib.request, "urlopen", _fake_urlopen)
        mp.setattr(subprocess, "run", _fake_run)
        yield w
    finally:
        for s in w.servers:
            s.httpd.shutdown()
            s.httpd.server_close()
        mp.undo()
        sys.path[:] = saved_path


@pytest.fixture(scope="module")
def gw(world):
    return _start(world, "amux_gateway_under_test", secrets.token_hex(32))


@pytest.fixture(scope="module")
def gw_no_secret(world, gw):
    """A second copy loaded with COOKIE_SECRET unset. None if it refuses to load."""
    try:
        return _start(world, "amux_gateway_without_cookie_secret", None)
    except (Exception, SystemExit):
        return None


# ── helpers ──────────────────────────────────────────────────────────────────
def call(srv, method, path, body=None, cookie=None, origin=OWN, headers=None):
    h = {"Host": HOST, "Accept": "application/json", "X-Forwarded-Proto": "https"}
    if origin is not None:
        h["Origin"] = origin
    if cookie:
        h["Cookie"] = cookie
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        h["Content-Type"] = "application/json"
    h.update(headers or {})
    conn = http.client.HTTPConnection("127.0.0.1", srv.port, timeout=10)
    try:
        conn.request(method, path, body=data, headers=h)
        r = conn.getresponse()
        text = r.read().decode("utf-8", "replace")
        cookies = [v for k, v in r.getheaders() if k.lower() == "set-cookie"]
        return SimpleNamespace(status=r.status, text=text, cookies=cookies)
    finally:
        conn.close()


def sql(srv, query, *args):
    con = sqlite3.connect(srv.db, timeout=10)
    try:
        rows = con.execute(query, args).fetchall()
        con.commit()
        return rows
    finally:
        con.close()


def _uid(email=None, status="verified"):
    uid = "user_" + uuid.uuid4().hex[:20]
    if email:
        CLERK[uid] = (email, status)
    return uid


def login(srv, uid, claim="", body_email=None):
    body = {"token": f"fake|{uid}|{claim}"}
    if body_email is not None:
        body["email"] = body_email
    r = call(srv, "POST", "/api/cloud-auth", body)
    session = next((c.split(";")[0] for c in r.cookies if c.startswith("amux_session=")), None)
    return r, session


def _session(srv):
    """A normal signed-in user. Returns (user_id, 'amux_session=...')."""
    email = f"user-{uuid.uuid4().hex[:8]}@example.test"
    uid = _uid(email)
    return uid, login(srv, uid, claim=email)[1]


def _team(srv, name="Acme", invite_email=None, owner=None):
    """Insert an org owned by `owner` plus one open invite. Returns (org_id, invite_token)."""
    owner = owner or _uid()
    org, tok, now = "org_" + uuid.uuid4().hex[:16], uuid.uuid4().hex, int(time.time())
    sql(srv, "INSERT INTO orgs (id,name,owner_id,plan,trial_ends_at,created_at) "
             "VALUES (?,?,?,'free',?,?)", org, name, owner, now + 86400, now)
    sql(srv, "INSERT INTO org_memberships (org_id,user_id,role,joined_at) VALUES (?,?,'owner',?)",
        org, owner, now)
    sql(srv, "INSERT INTO org_invites (token,org_id,email,role,created_at,expires_at) "
             "VALUES (?,?,?,'member',?,?)", tok, org, invite_email, now, now + 86400)
    return org, tok


def _member(srv, org, uid):
    return bool(sql(srv, "SELECT 1 FROM org_memberships WHERE org_id=? AND user_id=?", org, uid))


def _admin_status(srv, **kw):
    return call(srv, "GET", "/api/gateway/admin/users", **kw).status


# ── finding 1: identity ──────────────────────────────────────────────────────
@pytest.mark.parametrize("email,expected", [("alice@example.test", 403), (ADMIN, 200)],
                         ids=["normal_user", "admin_claim"])
def test_control_login_by_real_claim(gw, email, expected):
    uid = _uid(email)
    r, session = login(gw, uid, claim=email)
    assert r.status == 200 and session
    assert _admin_status(gw, cookie=session) == expected


@pytest.mark.parametrize("body_email,clerk", [
    (ADMIN, ("mallory@evil.test", "verified")),   # body email names an admin
    (None, (ADMIN, "unverified")),                # Clerk holds the admin address, unverified
], ids=["body_email", "unverified_clerk_address"])
def test_exploit_unproven_email_grants_admin(gw, body_email, clerk):
    uid = _uid(*clerk)
    _, session = login(gw, uid, claim="", body_email=body_email)
    assert _admin_status(gw, cookie=session) == 403


def test_exploit_body_email_takes_foreign_invite(gw):
    org, _ = _team(gw, invite_email="victim@corp.test")
    uid = _uid("mallory@evil.test")
    login(gw, uid, claim="", body_email="victim@corp.test")
    assert not _member(gw, org, uid)


def test_control_real_invite_accepted_at_login(gw):
    org, _ = _team(gw, invite_email="newhire@corp.test")
    uid = _uid("newhire@corp.test")
    login(gw, uid, claim="newhire@corp.test")
    assert _member(gw, org, uid)


def test_exploit_forged_admin_email_row_grants_admin(gw):
    uid, now = _uid("mallory@evil.test"), int(time.time())
    sql(gw, "INSERT INTO users (id,email,plan,created_at,last_seen,trial_ends_at,referral_code) "
            "VALUES (?,?,'free',?,?,?,'legacy')", uid, ADMIN, now, now, now + 86400)
    status = _admin_status(gw, headers={"Authorization": f"Bearer fake|{uid}|"})
    assert status in (401, 403)


def test_exploit_clerk_outage_at_login_erases_stored_email(gw):
    uid = _uid("keeper@example.test")
    login(gw, uid, claim="keeper@example.test")
    CLERK[uid] = None  # Clerk is now unreachable for this user
    r, session = login(gw, uid, claim="")
    assert r.status == 200 and session
    assert sql(gw, "SELECT email FROM users WHERE id=?", uid) == [("keeper@example.test",)]


# ── finding 3: Origin check on cookie-authenticated writes ───────────────────
@pytest.mark.parametrize("method,origin", [
    ("PATCH", "https://evil.example"), ("PATCH", "null"), ("PATCH", TUNNEL_ORIGIN),
    ("POST", TUNNEL_ORIGIN), ("PUT", "https://evil.example"), ("DELETE", TUNNEL_ORIGIN),
], ids=["patch_other_site", "patch_null", "patch_tunnel", "post_tunnel", "put_other_site",
        "delete_tunnel"])
def test_exploit_cross_origin_cookie_write_is_accepted(gw, method, origin):
    uid, session = _session(gw)
    org, _ = _team(gw, owner=uid)
    path = "/api/gateway/orgs" if method == "POST" else f"/api/gateway/orgs/{org}"
    body = None if method == "DELETE" else {"name": "pwned"}
    before = sql(gw, "SELECT id,name FROM orgs ORDER BY id")
    r = call(gw, method, path, body, cookie=session, origin=origin)
    assert r.status == 403 and sql(gw, "SELECT id,name FROM orgs ORDER BY id") == before


@pytest.mark.parametrize("origin", [OWN, None], ids=["own_origin", "no_origin"])
def test_control_same_origin_patch_changes_org(gw, origin):
    uid, session = _session(gw)
    org, _ = _team(gw, owner=uid)
    r = call(gw, "PATCH", f"/api/gateway/orgs/{org}", {"name": "Renamed"},
             cookie=session, origin=origin)
    assert r.status == 200 and sql(gw, "SELECT name FROM orgs WHERE id=?", org) == [("Renamed",)]


# ── finding 4: api_key ───────────────────────────────────────────────────────
def test_exploit_api_key_with_newline_is_stored(gw):
    uid, session = _session(gw)
    org, _ = _team(gw, owner=uid)
    bad = "sk-ant-api03-abc\nAMUX_AUTH_TOKEN=none"
    r = call(gw, "PATCH", f"/api/gateway/orgs/{org}", {"api_key": bad}, cookie=session)
    assert r.status == 400 and sql(gw, "SELECT api_key FROM orgs WHERE id=?", org) == [(None,)]


@pytest.mark.parametrize("key", ["sk-ant-api03-AbC_123-xyz", ""], ids=["normal", "empty"])
def test_control_api_key_accepted(gw, key):
    uid, session = _session(gw)
    org, _ = _team(gw, owner=uid)
    r = call(gw, "PATCH", f"/api/gateway/orgs/{org}", {"api_key": key}, cookie=session)
    assert r.status == 200
    assert (sql(gw, "SELECT api_key FROM orgs WHERE id=?", org)[0][0] or "") == key


# ── finding 5: invites ───────────────────────────────────────────────────────
def test_exploit_invite_accept_by_get_joins_org(gw):
    org, tok = _team(gw)
    uid, session = _session(gw)
    call(gw, "GET", f"/api/gateway/invite/{tok}/accept", cookie=session, origin=None)
    assert not _member(gw, org, uid)
    assert sql(gw, "SELECT used_at FROM org_invites WHERE token=?", tok) == [(None,)]


def test_control_invite_accept_by_post_joins_org(gw):
    org, tok = _team(gw)
    uid, session = _session(gw)
    r = call(gw, "POST", f"/api/gateway/invite/{tok}/accept", cookie=session)
    assert r.status in (200, 302, 303) and _member(gw, org, uid)


def test_exploit_invite_page_renders_org_name_unescaped(gw):
    payload = "<script>alert(1)</script>"
    _, tok = _team(gw, name=payload)
    _, session = _session(gw)
    r = call(gw, "GET", f"/invite/{tok}", cookie=session, origin=None,
             headers={"Accept": "text/html"})
    assert r.status == 200 and payload not in r.text and "&lt;script&gt;alert(1)" in r.text


# ── finding 6: COOKIE_SECRET fallback ────────────────────────────────────────
@pytest.mark.parametrize("vector", ["forged_cookie", "e2e_header"])
def test_exploit_default_cookie_secret_is_honoured(gw_no_secret, vector):
    srv = gw_no_secret
    if srv is None:
        return  # the gateway refuses to load without COOKIE_SECRET: nothing to forge against
    email = "mallory@evil.test"
    uid = _uid(email)
    _, session = login(srv, uid, claim=email)
    if vector == "forged_cookie":
        payload = f"{uid}|{int(time.time())}"
        sig = hmac.new(b"change-me", payload.encode(), hashlib.sha256).hexdigest()
        r = call(srv, "GET", "/api/gateway/orgs", cookie=f"amux_session={payload}|{sig}")
    else:
        r = call(srv, "GET", "/api/gateway/admin/users", cookie=session,
                 headers={"X-E2E-Secret": "change-me"})
    assert r.status in (401, 403)
