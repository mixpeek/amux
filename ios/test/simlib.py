"""What the simulator end-to-end tests share: one headless simulator, the Debug app
signed so its App Group and HealthKit work, and a throwaway amux server on this
checkout's dashboard. Used by sim-keyboard-dictation.py and sim-health.py.
"""
import json, os, shutil, socket, ssl, subprocess, tempfile, time, urllib.error, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
IOS = os.path.join(REPO, "ios")
BUNDLE, GROUP = "com.EthanSteininger.nextup", "group.com.EthanSteininger.nextup"
CTX = ssl.create_default_context()
CTX.check_hostname = False
CTX.verify_mode = ssl.CERT_NONE
# Signed ad hoc with the entitlements: a build without them gives the app and its
# keyboard separate App Groups, so the two never hear each other, and HealthKit
# refuses the app outright.
SIGN = ["CODE_SIGN_IDENTITY=-", "CODE_SIGN_STYLE=Manual", "CODE_SIGNING_ALLOWED=YES", "CODE_SIGNING_REQUIRED=NO",
        "PROVISIONING_PROFILE_SPECIFIER=", "DEVELOPMENT_TEAM="]


def sh(*a, **kw):
    return subprocess.run(a, capture_output=True, text=True, **kw)


class Checks:
    def __init__(self):
        self.fails = self.ran = 0

    def __call__(self, label, ok, detail=""):
        self.ran += 1
        self.fails += 0 if ok else 1
        print(("ok   " if ok else "FAIL ") + label + ("" if ok else "  " + str(detail)[-700:]), flush=True)
        return bool(ok)


class Sim:
    """A simulator of our own unless `device` names one; what we start we stop."""

    def __init__(self, home, device="", derived=""):
        self.home, self.derived = home, derived or os.path.join(home, "dd")
        self.dev, self.made, self.booted = device, False, False
        if not device:
            rt = [l.split()[-1] for l in sh("xcrun", "simctl", "list", "runtimes").stdout.splitlines() if "SimRuntime.iOS" in l][-1]
            self.dev = sh("xcrun", "simctl", "create", "amux-ios-e2e", "iPhone 17", rt).stdout.strip()
            self.made = True
        if self.dev not in sh("xcrun", "simctl", "list", "devices", "booted").stdout:
            sh("xcrun", "simctl", "boot", self.dev)
            self.booted = True
        sh("xcrun", "simctl", "bootstatus", self.dev, "-b")
        self.xc = ["xcodebuild", "-project", "AmuxApp.xcodeproj", "-scheme", "AmuxShareUITests", "-sdk", "iphonesimulator",
                   "-destination", "id=" + self.dev, "-derivedDataPath", self.derived]

    def build_and_install(self, build=True):
        if build:
            assert sh("xcodegen", "generate", "-q", cwd=IOS).returncode == 0, "xcodegen failed"
            r = sh(*self.xc, *SIGN, "build-for-testing", cwd=IOS)
            assert r.returncode == 0, r.stdout[-3000:]
        app = os.path.join(self.derived, "Build", "Products", "Debug-iphonesimulator", "AmuxApp.app")
        # Nothing left from an earlier run: takes it kept would be sent in this one.
        sh("xcrun", "simctl", "uninstall", self.dev, BUNDLE)
        r = sh("xcrun", "simctl", "install", self.dev, app)
        assert r.returncode == 0, "install failed: " + r.stderr

    def container(self, kind):
        """The app's `data` container, or an App Group's by its id ("" without one)."""
        if not kind.startswith("group."):
            return sh("xcrun", "simctl", "get_app_container", self.dev, BUNDLE, kind).stdout.strip()
        for l in sh("xcrun", "simctl", "get_app_container", self.dev, BUNDLE, "groups").stdout.splitlines():
            if l.split("\t")[0] == kind:
                return l.split("\t")[1].strip()
        return ""

    def use_server(self, url):
        """The app's saved server, as the picker writes it."""
        pl = os.path.join(self.container(GROUP), "Library", "Preferences", GROUP)
        servers = json.dumps([{"name": "sim test", "url": url}]).encode().hex()
        for a in (["serverURL", url + "/"], ["didMigrateToAppGroup", "-bool", "true"], ["savedServers", "-data", servers]):
            sh("xcrun", "simctl", "spawn", self.dev, "defaults", "write", pl, *a)

    def ui(self, test, name, shots="", **env):
        """One UI test. (passed, why not, its whole output)."""
        bundle = os.path.join(self.home, name + ".xcresult")
        r = sh(*self.xc, "-resultBundlePath", bundle, "-only-testing:AmuxShareUITests/" + test, "test-without-building", cwd=IOS,
               env=dict(os.environ, **{"TEST_RUNNER_" + k: v for k, v in env.items()}))
        if shots:
            out = os.path.join(self.home, name + "-att")
            sh("xcrun", "xcresulttool", "export", "attachments", "--path", bundle, "--output-path", out)
            try:
                os.makedirs(shots, exist_ok=True)
                for t in json.load(open(os.path.join(out, "manifest.json"))):
                    for a in t["attachments"]:
                        if a["exportedFileName"].endswith(".png"):
                            label = a["suggestedHumanReadableName"].split("_")[0]
                            shutil.copy(os.path.join(out, a["exportedFileName"]), os.path.join(shots, label + ".png"))
            except (OSError, ValueError, KeyError) as e:
                print("     no screenshots exported:", e)
        why = "\n".join(l for l in r.stdout.splitlines() if "error:" in l or "Executed" in l)
        # "0 tests ran" also exits 0: require the one we asked for.
        return r.returncode == 0 and "Executed 1 test, with 0 failures" in r.stdout, why or r.stdout[-800:], r.stdout

    def close(self):
        sh("xcrun", "simctl", "terminate", self.dev, BUNDLE)
        if self.booted:
            sh("xcrun", "simctl", "shutdown", self.dev)
        if self.made:
            sh("xcrun", "simctl", "delete", self.dev)


class Server:
    def __init__(self, binary, home, **env):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        self.binary, self.home, self.proc = binary, home, None
        self.url = "https://127.0.0.1:%d" % self.port
        self.log = os.path.join(home, "server.log")
        self.env = dict({k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE")},
                        AMUX_HOME=home, AMUX_RS_PORT=str(self.port), AMUX_NO_SELF_ADOPT="1", AMUX_ISOLATED="1",
                        AMUX_VAULT_KEYSTORE="file", CLAUDE_CONFIG_DIR=os.path.join(home, "claude-config"), AMUX_CRM_MX_CHECK="0",
                        AMUX_DASHBOARD_DIR=os.path.join(REPO, "crates", "amux-dashboard", "static"), **env)

    def up(self):
        self.proc = subprocess.Popen([self.binary], env=self.env, stdout=open(self.log, "a"), stderr=subprocess.STDOUT)
        for _ in range(240):
            try:
                if urllib.request.urlopen(self.url + "/health", context=CTX, timeout=2).status == 200:
                    return True
            except OSError:
                pass
            time.sleep(0.5)
        return False

    def down(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(15)
            except subprocess.TimeoutExpired:
                self.proc.kill()

    def call(self, path, body=None, headers=None):
        """(status, parsed body)."""
        req = urllib.request.Request(self.url + path, data=json.dumps(body).encode() if body is not None else None,
                                     headers=dict({"Content-Type": "application/json"}, **(headers or {})),
                                     method="POST" if body is not None else "GET")
        try:
            with urllib.request.urlopen(req, context=CTX, timeout=15) as r:
                return r.status, json.load(r)
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b"{}")


def scratch(name):
    """A home outside temp, so a server stopped and started keeps it."""
    base = os.path.expanduser("~/.amux/tmp")
    os.makedirs(base, exist_ok=True)
    return tempfile.mkdtemp(prefix=name + "-", dir=base)


def wait(cond, secs, every=1):
    end = time.time() + secs
    while time.time() < end:
        v = cond()
        if v:
            return v
        time.sleep(every)
    return cond()
