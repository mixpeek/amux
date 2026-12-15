"""The door refuses an address after repeated wrong passwords, by form and by Basic, without
locking anyone else out (2026-10-31: Basic on any URL had no limit at all).

  python3 -m unittest cloud/desktop/test_door_throttle.py
"""
import base64, json, os, socket, subprocess, sys, tempfile, time, unittest, urllib.error, urllib.parse, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
OWNER, OWNER_PW = "owner@example.com", "owner-password-1"


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):
        return None


OPEN = urllib.request.build_opener(NoRedirect)


class DoorThrottle(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.mkdtemp()
        cls.port = free_port()
        etc = os.path.join(cls.tmp, "etc"); os.makedirs(etc)
        with open(os.path.join(etc, "secret"), "w") as f:
            f.write("door-test-secret")
        line = subprocess.run([sys.executable, os.path.join(HERE, "door.py"), "hash", OWNER], input=OWNER_PW + "\n",
                              capture_output=True, text=True, check=True).stdout
        with open(os.path.join(etc, "users"), "w") as f:
            f.write(line)
        for n in ("members", "joined"):
            open(os.path.join(etc, n), "w").close()
        cls.log = os.path.join(cls.tmp, "door.log")
        cls.proc = subprocess.Popen([sys.executable, os.path.join(HERE, "door.py"), "serve"], env=dict(
            os.environ, DOOR_PORT=str(cls.port), DOOR_USERS=os.path.join(etc, "users"), DOOR_SECRET=os.path.join(etc, "secret"),
            DOOR_MEMBERS=os.path.join(etc, "members"), DOOR_JOINED=os.path.join(etc, "joined"),
            DOOR_FLEET_ENV=os.path.join(etc, "none"), DOOR_ENTRY=os.path.join(etc, "none"),
            DOOR_ACTIVITY=os.path.join(etc, "activity.json"), DOOR_UPDATE_STATUS=os.path.join(etc, "status.json"),
            DOOR_FAIL_LIMIT="3", DOOR_FAIL_WINDOW_S="600", DOOR_ACCOUNT_FAIL_LIMIT="100"),
            stdout=open(cls.log, "w"), stderr=subprocess.STDOUT)
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", cls.port), timeout=0.2).close(); break
            except OSError:
                time.sleep(0.1)

    @classmethod
    def tearDownClass(cls):
        cls.proc.terminate(); cls.proc.wait(timeout=10)

    def req(self, path, ip, data=None, headers=None):
        h = {"X-Real-IP": ip, **(headers or {})}
        r = urllib.request.Request(f"http://127.0.0.1:{self.port}{path}", data=data, headers=h)
        try:
            with OPEN.open(r, timeout=10) as resp:
                return resp.status, resp.read().decode(errors="replace")
        except urllib.error.HTTPError as e:
            return e.code, e.read().decode(errors="replace")

    def basic(self, ip, pw):
        auth = "Basic " + base64.b64encode(f"{OWNER}:{pw}".encode()).decode()
        return self.req("/_door/check", ip, headers={"Authorization": auth, "X-Forwarded-Uri": "/api/sessions"})[0]

    def login(self, ip, pw):
        data = urllib.parse.urlencode({"username": OWNER, "password": pw, "next": "/"}).encode()
        return self.req("/_door/login", ip, data=data)

    def test_basic_guessing_is_refused_and_other_addresses_are_not(self):
        ip = "203.0.113.10"
        self.assertEqual([self.basic(ip, "wrong-%d" % i) for i in range(3)], [401, 401, 401])
        self.assertEqual(self.basic(ip, OWNER_PW), 429)            # even the right password, from that address
        self.assertEqual(self.basic("203.0.113.11", OWNER_PW), 200)  # the owner elsewhere is unaffected
        with open(self.log) as f:
            self.assertIn("door_signin_throttled", f.read())

    def test_form_guessing_is_refused(self):
        ip = "203.0.113.20"
        for i in range(3):
            self.assertEqual(self.login(ip, "wrong-%d" % i)[0], 401)
        status, body = self.login(ip, OWNER_PW)
        self.assertEqual(status, 401)
        self.assertIn("Too many wrong passwords", body)
        self.assertEqual(self.login("203.0.113.21", OWNER_PW)[0], 303)

    def test_failures_by_form_and_basic_share_one_count(self):
        ip = "203.0.113.30"
        self.login(ip, "wrong-a"); self.basic(ip, "wrong-b"); self.login(ip, "wrong-c")
        self.assertEqual(self.basic(ip, OWNER_PW), 429)


class ThrottleBuckets(unittest.TestCase):
    """Security review 2026-12-14 #8 and #10: IPv6 by /64, an account limit that cannot lock out a
    known address, a door-wide cap, and no backslash redirect."""

    @classmethod
    def setUpClass(cls):
        import importlib.util
        cls.tmp = tempfile.mkdtemp()
        cls.allow = os.path.join(cls.tmp, "allowlist.json")
        os.environ["DOOR_ALLOWLIST"] = cls.allow
        os.environ["DOOR_FAIL_LIMIT"] = "3"
        os.environ["DOOR_GLOBAL_FAIL_LIMIT"] = "20"
        try:
            spec = importlib.util.spec_from_file_location("door_buckets", os.path.join(HERE, "door.py"))
            cls.d = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(cls.d)
        finally:
            for k in ("DOOR_ALLOWLIST", "DOOR_FAIL_LIMIT", "DOOR_GLOBAL_FAIL_LIMIT"):
                os.environ.pop(k, None)

    def setUp(self):
        self.d._fails.clear()
        if os.path.exists(self.allow):
            os.remove(self.allow)
        self.d._allow_cache["mtime"] = None

    def test_ipv6_addresses_in_one_slash64_share_a_count(self):
        t = 1000.0
        for i in range(3):
            self.d.note_failure("2001:db8:1:2::%x" % (i + 1), now=t)
        self.assertGreater(self.d.throttled("2001:db8:1:2::ffff", now=t), 0)
        self.assertEqual(self.d.throttled("2001:db8:1:3::1", now=t), 0, "another /64 is someone else")

    def test_an_account_is_held_across_addresses(self):
        t = 1000.0
        for i in range(9):
            self.d.note_failure("203.0.113.%d" % i, now=t, user="owner@example.com")
        self.assertGreater(self.d.throttled("198.51.100.7", now=t, user="owner@example.com"), 0)
        self.assertEqual(self.d.throttled("198.51.100.7", now=t, user="other@example.com"), 0)

    def test_a_known_address_is_not_locked_out_by_someone_failing_on_its_account(self):
        t = 1000.0
        for i in range(9):
            self.d.note_failure("203.0.113.%d" % i, now=t, user="owner@example.com")
        with open(self.allow, "w") as f:
            json.dump({"enabled": False, "entries": [{"ip": "192.0.2.10", "user": "owner@example.com"}]}, f)
        self.d._allow_cache["mtime"] = None
        self.assertEqual(self.d.throttled("192.0.2.10", now=t, user="owner@example.com"), 0)

    def test_the_whole_door_is_capped(self):
        t = 1000.0
        for i in range(20):
            self.d.note_failure("10.0.%d.1" % i, now=t, user="u%d@example.com" % i)
        self.assertGreater(self.d.throttled("10.9.9.9", now=t, user="fresh@example.com"), 0)

    def test_safe_next_refuses_backslash_and_control_redirects(self):
        for bad in ("//evil.com", "/\\evil.com", "/\\/evil.com", "https://evil.com", "/ok\r\nSet-Cookie: x=1", ""):
            self.assertEqual(self.d.safe_next(bad), "/", bad)
        self.assertEqual(self.d.safe_next("/f/notes.md"), "/f/notes.md")


class CookieDiesWithPassword(unittest.TestCase):
    """Security review 2026-12-14 #10: a session cookie outlived a password change by 30 days."""

    def test_changing_the_password_ends_existing_cookies(self):
        import importlib.util
        tmp = tempfile.mkdtemp()
        users, sec = os.path.join(tmp, "users"), os.path.join(tmp, "secret")
        with open(sec, "w") as f:
            f.write("door-test-secret")
        def hashed(pw):
            return subprocess.run([sys.executable, os.path.join(HERE, "door.py"), "hash", OWNER], input=pw + "\n",
                                  capture_output=True, text=True, check=True).stdout
        with open(users, "w") as f:
            f.write(hashed("first-password-1"))
        os.environ.update(DOOR_USERS=users, DOOR_SECRET=sec)
        try:
            spec = importlib.util.spec_from_file_location("door_cookie", os.path.join(HERE, "door.py"))
            d = importlib.util.module_from_spec(spec); spec.loader.exec_module(d)
        finally:
            os.environ.pop("DOOR_USERS", None); os.environ.pop("DOOR_SECRET", None)
        cookie = "%s=%s" % (d.COOKIE, d.make_cookie(OWNER))
        self.assertEqual(d.cookie_user(cookie), OWNER)
        with open(users, "w") as f:
            f.write(hashed("second-password-2"))
        self.assertIsNone(d.cookie_user(cookie), "a cookie from before the change must not sign in")
        self.assertEqual(d.cookie_user("%s=%s" % (d.COOKIE, d.make_cookie(OWNER))), OWNER)

    def test_a_joined_teammate_changing_their_password_ends_their_cookies(self):
        import importlib.util
        tmp = tempfile.mkdtemp()
        users, joined, members, sec = (os.path.join(tmp, n) for n in ("users", "joined", "members", "secret"))
        with open(sec, "w") as f:
            f.write("door-test-secret")
        open(users, "w").close()
        with open(members, "w") as f:
            f.write("dana@example.com tok-dana-1\n")
        def hashed(pw):
            return subprocess.run([sys.executable, os.path.join(HERE, "door.py"), "hash", "dana@example.com"], input=pw + "\n",
                                  capture_output=True, text=True, check=True).stdout
        with open(joined, "w") as f:
            f.write(hashed("dana-first-pass-1"))
        os.environ.update(DOOR_USERS=users, DOOR_JOINED=joined, DOOR_MEMBERS=members, DOOR_SECRET=sec)
        try:
            spec = importlib.util.spec_from_file_location("door_joined_cookie", os.path.join(HERE, "door.py"))
            d = importlib.util.module_from_spec(spec); spec.loader.exec_module(d)
        finally:
            for k in ("DOOR_USERS", "DOOR_JOINED", "DOOR_MEMBERS", "DOOR_SECRET"):
                os.environ.pop(k, None)
        d.member_valid = lambda tok: True
        cookie = "%s=%s" % (d.COOKIE, d.make_cookie("dana@example.com"))
        self.assertEqual(d.cookie_user(cookie), "dana@example.com")
        with open(joined, "w") as f:
            f.write(hashed("dana-second-pass-2"))
        self.assertIsNone(d.cookie_user(cookie))


if __name__ == "__main__":
    unittest.main()
