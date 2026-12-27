#!/usr/bin/env python3
"""Install what GitHub built from this commit, or what this Mac compiles: whichever is ready first.

    deploy_hosted.py race --repo <checkout> --sha <40 hex> --out <file> [--includes <file>]
                          [--head-start <s>] -- <the local build command...>

.github/workflows/mac-server.yml builds every main commit that changes the server for
aarch64-apple-darwin on a GitHub-hosted Linux machine and attests the file. This fetches it
while the local build runs. Exit 0: the local build won (or was all there was). Exit 10: the
hosted file won, is verified and is at --out, and the local build was stopped. Exit 11: a
newer commit's hosted file is here and verified, so this commit's compile was stopped and
nothing was installed (`Newer`). Any other exit is the local build's own.

WHAT IS TRUSTED. Only an attestation GitHub signed for: this repository, that workflow at
that commit, refs/heads/main, the exact commit asked for, on a GitHub-hosted machine
(VERIFY below; constants, never settings). It is checked on the compressed download, before
that is unpacked, and the program is executable only after. Every other answer, a missing or
unreadable attestation included, deletes the download and compiles here.

WHICH COMMIT. The checkout's commit is often a docs commit on top of the one that changed the
server. `candidates` walks back while every file the compile reads is identical, by git, so an
older commit's file is taken only when it is the same program. Its attestation must name that
commit exactly.

GitHub answers 401 and times out at times, so each read is retried a few times and then the
hosted side gives up; the local build never waits on it past the head start.
One line per deploy: verdict=deploy_source.
"""
import argparse
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import zipfile
import datetime as dt

REPO = "mixpeek/amux"
WORKFLOW = "mac-server.yml"
REF = "refs/heads/main"
FILE, BUNDLE, FACTS = "amux-server.zst", "attestation.jsonl", "facts.json"
CAPS = {FILE: 300 << 20, BUNDLE: 4 << 20, FACTS: 64 << 10}
MAX_BINARY = 1 << 30
MACHO_ARM64 = bytes.fromhex("cffaedfe0c000001")
INPUTS = ["crates", "Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml", ".cargo"]
API = "https://api.github.com"


def env_s(name, default):
    try:
        return float(os.environ.get(name) or default)
    except ValueError:
        return float(default)


class Refused(Exception):
    """The file must not be used. `reason` is the word in the log line."""

    def __init__(self, reason, detail=""):
        super().__init__(detail or reason)
        self.reason, self.detail = reason, detail


class Unavailable(Exception):
    """GitHub could not be read, or has no file for this commit."""

    def __init__(self, reason, detail=""):
        super().__init__(detail or reason)
        self.reason, self.detail = reason, detail


def say(text):
    print("== " + text, flush=True)


# ---- which commit ---------------------------------------------------------------------

def git(repo, *args):
    return subprocess.run(["git", "-C", repo, *args], capture_output=True, text=True, timeout=60)


def candidates(repo, sha, includes, depth=40):
    """`sha` and the first-parent ancestors that compile to the same program."""
    paths = INPUTS + includes
    log = git(repo, "rev-list", "--first-parent", "-n", str(depth), sha)
    out = []
    for c in log.stdout.split():
        if c != sha and git(repo, "diff", "--quiet", c, sha, "--", *paths).returncode != 0:
            break
        out.append(c)
    return out or [sha]


# ---- GitHub ----------------------------------------------------------------------------

class NoAuthOnRedirect(urllib.request.HTTPRedirectHandler):
    """An artifact download redirects to blob storage, which must not see the token."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        new = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new is not None:
            new.headers.pop("Authorization", None)
            new.unredirected_hdrs.pop("Authorization", None)
        return new


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a):
        return None


class GitHub:
    tries, pause = 4, 3.0
    connections, split_above = 8, 8 << 20
    parts = 1                       # connections the last download used, for the log line

    def __init__(self, stop):
        self.stop, self.errors, self._token, self._until = stop, 0, None, 0

    def token(self, fresh=False):
        if fresh or not self._token or time.time() > self._until:
            helper = os.path.expanduser("~/.amux/github-app/get-token.sh")
            self._token = None
            if os.path.exists(helper):
                try:
                    r = subprocess.run([helper, "--min-remaining", "300"], capture_output=True, text=True,
                                       timeout=30, env={**os.environ, "GH_TOKEN": ""})
                    m = re.search(r"^export GH_TOKEN=['\"]?([^'\"\s]+)", r.stdout, re.M)
                    self._token = m.group(1) if m else None
                except (OSError, subprocess.SubprocessError):
                    pass
            self._until = time.time() + 240
        return self._token

    def open(self, url):
        last = ""
        for n in range(self.tries):
            if self.stop.is_set():
                raise Unavailable("stopped")
            req = urllib.request.Request(url, headers={"Accept": "application/vnd.github+json",
                                                       "User-Agent": "deploy-fetch"})
            tok = self.token(fresh=n > 0 and "401" in last)
            if tok:
                req.add_header("Authorization", "Bearer " + tok)
            try:
                return urllib.request.build_opener(NoAuthOnRedirect).open(req, timeout=20)
            except urllib.error.HTTPError as e:
                last = "HTTP %d" % e.code
                if e.code in (404, 410):
                    raise Unavailable("not_found", last)
            except (OSError, urllib.error.URLError) as e:
                last = type(e).__name__
            self.errors += 1
            self.stop.wait(self.pause * (n + 1))
        raise Unavailable("github_unreachable", "%s after %d tries" % (last, self.tries))

    def json(self, path):
        for n in range(self.tries):
            try:
                with self.open(API + path) as r:
                    return json.load(r)
            except (OSError, ValueError) as e:
                self.errors += 1
                if n == self.tries - 1:
                    raise Unavailable("github_unreadable", type(e).__name__)
                self.stop.wait(self.pause)

    def runs(self):
        return self.json("/repos/%s/actions/workflows/%s/runs?branch=main&event=push&per_page=30"
                         % (REPO, WORKFLOW)).get("workflow_runs", [])

    def artifact(self, run_id, name):
        for a in self.json("/repos/%s/actions/runs/%d/artifacts?per_page=20" % (REPO, run_id)).get("artifacts", []):
            if a.get("name") == name and not a.get("expired"):
                return a
        return None

    def download_parts(self, artifact, dest):
        """The same bytes over several connections: 64 MB took 21 to 31 s over one and 14 over
        eight. False on anything unexpected, and the plain download follows."""
        size = artifact.get("size_in_bytes") or 0
        if not self.split_above < size <= sum(CAPS.values()):
            return False
        req = urllib.request.Request(API + "/repos/%s/actions/artifacts/%d/zip" % (REPO, artifact["id"]),
                                     headers={"User-Agent": "deploy-fetch"})
        tok = self.token()
        if tok:
            req.add_header("Authorization", "Bearer " + tok)
        try:
            urllib.request.build_opener(NoRedirect).open(req, timeout=20).close()
            return False
        except urllib.error.HTTPError as e:
            url = e.headers.get("Location") if e.code in (301, 302, 303, 307, 308) else None
        except (OSError, urllib.error.URLError):
            url = None
        if not url:
            return False
        n = self.connections
        ok, step, fd = [False] * n, size // n + 1, os.open(dest, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)

        def part(i):
            at, end = i * step, min(size, (i + 1) * step)
            try:                    # the storage gets the address only, never the token
                q = urllib.request.Request(url, headers={"Range": "bytes=%d-%d" % (at, end - 1)})
                with urllib.request.urlopen(q, timeout=20) as r:
                    if r.status != 206 or r.headers.get("Content-Range") != "bytes %d-%d/%d" % (at, end - 1, size):
                        return
                    while at < end and not self.stop.is_set():
                        b = r.read(min(1 << 20, end - at))
                        if not b:
                            return
                        os.pwrite(fd, b, at)
                        at += len(b)
                ok[i] = at == end
            except (OSError, ValueError):
                pass
        try:
            ts = [threading.Thread(target=part, args=(i,), daemon=True) for i in range(n)]
            for t in ts:
                t.start()
            for t in ts:
                t.join()
        finally:
            os.close(fd)
        if self.stop.is_set():
            raise Unavailable("stopped")
        self.parts = n if all(ok) else 1
        return all(ok)

    def download(self, artifact, dest):
        if self.download_parts(artifact, dest):
            return
        for n in range(self.tries):
            try:
                with self.open(API + "/repos/%s/actions/artifacts/%d/zip" % (REPO, artifact["id"])) as r, \
                        open(dest, "wb") as f:
                    got = 0
                    while True:
                        if self.stop.is_set():
                            raise Unavailable("stopped")
                        b = r.read(1 << 20)
                        if not b:
                            break
                        got += len(b)
                        if got > sum(CAPS.values()):
                            raise Refused("download_too_large")
                        f.write(b)
                    want = r.headers.get("Content-Length")
                    if want and int(want) != got:
                        raise OSError("short read")
                    return
            except OSError as e:
                self.errors += 1
                if n == self.tries - 1:
                    raise Unavailable("download_failed", type(e).__name__)
                self.stop.wait(self.pause * (n + 1))


# ---- trust -----------------------------------------------------------------------------

def unpack_zip(zip_path, dest):
    """Exactly the three expected names, each under its cap. A missing attestation is a refusal."""
    try:
        with zipfile.ZipFile(zip_path) as z:
            names = set(z.namelist())
            for name, cap in CAPS.items():
                if name not in names:
                    if name == BUNDLE:
                        raise Refused("attestation_missing", "the download carries no attestation")
                    if name == FACTS:
                        continue
                    raise Refused("file_missing", "the download carries no %s" % name)
                if z.getinfo(name).file_size > cap:
                    raise Refused("file_too_large", name)
                with z.open(name) as src, open(os.path.join(dest, name), "wb") as out:
                    shutil.copyfileobj(src, out)
    except zipfile.BadZipFile:
        raise Refused("download_corrupt", "not a zip")


def verify_command(path, bundle, sha):
    return ["gh", "attestation", "verify", path, "--bundle", bundle, "--repo", REPO,
            "--signer-workflow", "%s/.github/workflows/%s" % (REPO, WORKFLOW),
            "--signer-digest", sha, "--source-ref", REF, "--source-digest", sha,
            "--deny-self-hosted-runners", "--format", "json"]


class Roots(threading.Thread):
    """The keys `gh` checks an attestation against, asked for while the build is still running.

    `gh attestation verify` downloads and checks them itself on every call: 20 to 26 s with that,
    4 s with them at hand (2026-12-26). Same command, same source, fetched minutes at most before
    they are used and never kept. Without them verify is asked the plain way."""

    def __init__(self):
        super().__init__(daemon=True)
        self.dir = tempfile.mkdtemp(prefix="amux-roots.")
        self.path = None

    def run(self):
        try:
            r = subprocess.run(["gh", "attestation", "trusted-root"], stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=90)
            if r.returncode == 0 and r.stdout.strip():
                p = os.path.join(self.dir, "roots.jsonl")
                with open(p, "wb") as f:
                    f.write(r.stdout)
                self.path = p
        except (OSError, subprocess.SubprocessError):
            pass

    def close(self):
        shutil.rmtree(self.dir, ignore_errors=True)


def verify(path, bundle, sha, roots=None):
    """With the roots at hand first. Whatever that does not pass is asked again the plain way, whose
    answer is final, so roots that are missing or stale cost time and decide nothing."""
    if roots:
        try:
            return verify_with(path, bundle, sha, ["--custom-trusted-root", roots])
        except Refused as e:
            if e.reason == "attestation_missing":
                raise
    verify_with(path, bundle, sha, [])


def verify_with(path, bundle, sha, more):
    if not (os.path.isfile(bundle) and os.path.getsize(bundle)):
        raise Refused("attestation_missing", "no attestation beside the file")
    try:
        r = subprocess.run(verify_command(path, bundle, sha) + more, capture_output=True, text=True, timeout=180)
    except (OSError, subprocess.SubprocessError) as e:
        raise Refused("verifier_unavailable", type(e).__name__)
    if r.returncode != 0:
        raise Refused("attestation_refused", " ".join((r.stderr or r.stdout).split())[-300:])
    # Exit 0 is the verdict; the same facts are read back, so a gh that ignored a flag it
    # does not know, or matched nothing, is a refusal and never a pass.
    try:
        got = json.loads(r.stdout)
        certs = [g["verificationResult"]["signature"]["certificate"] for g in got]
        ok = certs and all(c["sourceRepositoryDigest"] == sha and c["sourceRepositoryRef"] == REF
                           and c["sourceRepositoryURI"] == "https://github.com/" + REPO
                           and c["runnerEnvironment"] == "github-hosted"
                           and c["buildSignerURI"] == "https://github.com/%s/.github/workflows/%s@%s"
                           % (REPO, WORKFLOW, REF) for c in certs)
    except (ValueError, KeyError, TypeError):
        ok = False
    if not ok:
        raise Refused("attestation_unread", "gh passed it, but its answer does not name this commit on main")


def unpack_binary(path, out):
    """After verify only. Written unexecutable, checked, then made executable."""
    fd, tmp = tempfile.mkstemp(prefix=".hosted.", dir=os.path.dirname(out))
    try:
        with os.fdopen(fd, "wb") as f:
            p = subprocess.Popen(["zstd", "-dc", path], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
            size, head = 0, b""
            while True:
                b = p.stdout.read(1 << 20)
                if not b:
                    break
                head = head or b[:8]
                size += len(b)
                if size > MAX_BINARY:
                    p.kill()
                    raise Refused("binary_too_large")
                f.write(b)
            if p.wait() != 0:
                raise Refused("binary_corrupt", "zstd exit %d" % p.returncode)
        if size <= 1 << 20 or head != MACHO_ARM64:
            raise Refused("not_a_mac_server", "%d bytes, starts %s" % (size, head.hex()))
        os.chmod(tmp, 0o755)
        os.replace(tmp, out)
        return size
    except OSError as e:
        raise Refused("unpack_failed", str(e)[:200])
    finally:
        if os.path.exists(tmp):
            os.unlink(tmp)


# ---- the hosted side -------------------------------------------------------------------

class Hosted(threading.Thread):
    """state: waiting, then `ready` or `out` (with reason). Facts go in the log line."""

    def __init__(self, shas, out, cache, gh=None):
        super().__init__(daemon=True)
        self.stop = threading.Event()
        self.over = threading.Event()
        self.shas, self.out, self.cache = shas, out, cache
        self.gh = gh or GitHub(self.stop)
        self.ready, self.reason, self.detail = False, "", ""
        self.sha, self.run_id, self.created = "", 0, 0.0
        self.build_s = self.download_s = self.verify_s = self.check_s = self.unpack_s = None
        self.roots = None
        self.t0 = time.time()
        self.wait_s = None

    def run(self):
        try:
            self.fetch()
            self.ready = True
        except (Refused, Unavailable) as e:
            self.reason, self.detail = e.reason, e.detail
        except Exception as e:  # a bug here must not cost the deploy its local build
            self.reason, self.detail = "fetch_error", "%s: %s" % (type(e).__name__, str(e)[:200])
        finally:
            if self.wait_s is None:
                self.wait_s = time.time() - self.t0
            if self.roots:
                self.roots.close()
            self.over.set()

    def fetch(self):
        self.roots = Roots()
        self.roots.start()
        for sha in self.shas:       # a prebuild already downloaded it
            d = os.path.join(self.cache, sha)
            if os.path.isfile(os.path.join(d, FILE)):
                self.sha, self.wait_s, self.download_s = sha, 0.0, 0.0
                return self.accept(d, sha)
        run, art = self.await_run()
        self.wait_s = time.time() - self.t0
        self.sha, self.run_id = run["head_sha"], run["id"]
        d = os.path.join(self.cache, self.sha)
        shutil.rmtree(d, ignore_errors=True)
        os.makedirs(d, mode=0o700)
        try:
            t = time.time()
            self.gh.download(art, os.path.join(d, "a.zip"))
            unpack_zip(os.path.join(d, "a.zip"), d)
            os.unlink(os.path.join(d, "a.zip"))
            self.download_s = time.time() - t
        except (Refused, Unavailable):
            shutil.rmtree(d, ignore_errors=True)
            raise
        self.accept(d, self.sha)
        self.prune()

    def accept(self, d, sha):
        t = time.time()
        try:
            self.roots.join(95)
            verify(os.path.join(d, FILE), os.path.join(d, BUNDLE), sha, self.roots.path)
            self.check_s = time.time() - t
            unpack_binary(os.path.join(d, FILE), self.out)
            self.unpack_s = time.time() - t - self.check_s
        except Refused:
            shutil.rmtree(d, ignore_errors=True)
            raise
        self.verify_s = time.time() - t
        try:                         # said by the build, used for the log line only
            self.build_s = int(json.load(open(os.path.join(d, FACTS)))["build_s"])
        except (OSError, ValueError, KeyError, TypeError):
            pass

    def await_run(self):
        """The newest run for one of our commits that has its file, waiting while one is building."""
        poll, grace = env_s("AMUX_DEPLOY_HOSTED_POLL_S", 15), env_s("AMUX_DEPLOY_HOSTED_START_S", 90)
        limit = env_s("AMUX_DEPLOY_HOSTED_MAX_S", 1800)
        while True:
            mine = [r for r in self.gh.runs() if r.get("head_sha") in self.shas and r.get("head_branch") == "main"
                    and r.get("event") == "push"]
            live = False
            for r in sorted(mine, key=lambda r: r["created_at"], reverse=True):
                self.created = dt.datetime.fromisoformat(r["created_at"].replace("Z", "+00:00")).timestamp()
                art = self.gh.artifact(r["id"], "amux-server-mac-" + r["head_sha"])
                if art:
                    return r, art
                live = live or r["status"] != "completed"
            waited = time.time() - self.t0
            if not live and mine:
                raise Unavailable("hosted_build_" + str(mine[0].get("conclusion") or "ended"), "run %d" % mine[0]["id"])
            if not mine and waited >= grace:
                raise Unavailable("no_hosted_build", "no run for this commit after %ds" % waited)
            if waited >= limit:
                raise Unavailable("hosted_build_slow", "not ready after %ds" % waited)
            if self.stop.wait(poll):
                raise Unavailable("stopped")

    def prune(self, keep=3):
        try:
            ds = [os.path.join(self.cache, n) for n in os.listdir(self.cache) if re.fullmatch("[0-9a-f]{40}", n)]
            for d in sorted(ds, key=os.path.getmtime, reverse=True)[keep:]:
                shutil.rmtree(d, ignore_errors=True)
        except OSError:
            pass


class Newer(threading.Thread):
    """Ends a local compile that nobody needs any more.

    970be24d8 compiled here for 42 minutes on 2026-12-26 after its hosted build had failed, and
    held the build lock while main moved 39 commits on. The commit asked about is the one the next
    builder pass would deploy: the gate's own newest green target, and only when it contains this
    one. Its file is downloaded and its attestation checked BEFORE the compile is stopped, and it
    stays in the cache, so that pass finds it there and checks it again. Nothing is installed here.
    Whatever cannot be read leaves the compile running.

    `coming`: a newer hosted build is on its way, so after a failed one the compile here still
    waits out the head start, and no longer."""

    def __init__(self, repo, sha, includes, cache, gh=None, gate=None, every=None):
        super().__init__(daemon=True)
        self.stop, self.wake, self.asked = threading.Event(), threading.Event(), threading.Event()
        self.repo, self.sha, self.inc, self.cache = repo, sha, includes, cache
        self.gh = gh or GitHub(self.stop)
        self.gate = gate or os.environ.get("AMUX_ACTIVATION_GATE_STATE") or os.path.expanduser("~/.amux/activation-gate.json")
        self.every = env_s("AMUX_DEPLOY_NEWER_POLL_S", 30) if every is None else every
        self.ready, self.coming, self.target, self.commit, self.refused = False, False, "", "", set()

    def green(self):
        """The gate's target when it is a later commit than ours, else ''."""
        try:
            with open(self.gate) as f:
                g = json.load(f)
        except (OSError, ValueError):
            return ""
        t = str(g.get("target") or "")
        if g.get("verdict") not in ("ci_gate_clear", "ci_gate_held_back") or not re.fullmatch("[0-9a-f]{40}", t) or t == self.sha:
            return ""
        return t if git(self.repo, "merge-base", "--is-ancestor", self.sha, t).returncode == 0 else ""

    def look(self):
        runs = [r for r in self.gh.runs() if r.get("head_branch") == "main" and r.get("event") == "push"]
        ours = [r["created_at"] for r in runs if r.get("head_sha") == self.sha]
        self.coming = any(r.get("status") != "completed" and r.get("head_sha") != self.sha
                          and (not ours or r["created_at"] > max(ours)) for r in runs)
        t = self.green()
        if not t:
            return
        shas = [c for c in candidates(self.repo, t, self.inc) if c != self.sha] if self.inc else [t]
        for r in runs:
            c = r.get("head_sha")
            if c not in shas or c in self.refused or not self.gh.artifact(r["id"], "amux-server-mac-" + c):
                continue
            h = Hosted([c], os.path.join(self.cache, ".newer.%d" % os.getpid()), self.cache, self.gh)
            h.stop = self.stop
            h.run()                 # downloads, checks the attestation, unpacks; catches its own errors
            if os.path.exists(h.out):
                os.unlink(h.out)    # the next pass unpacks its own, after checking again
            if h.ready:
                # Asked again: the download took a while, and the gate may have changed its mind.
                if self.green() == t:
                    self.target, self.commit, self.ready = c, t, True
                return
            self.refused.add(c)     # once: a refused file is reported by the pass that wants it

    def run(self):
        while not self.stop.is_set() and not self.ready:
            woken = self.wake.is_set()
            try:
                self.look()
            except (Refused, Unavailable, OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
                pass
            if woken:
                self.asked.set()
            until = time.time() + self.every
            while time.time() < until and not self.stop.is_set() and (woken or not self.wake.is_set()):
                time.sleep(0.2)


def newest(repo, sha, target, includes, cache, gh=None):
    """While the finished build of `sha` waits for its time: is GitHub's file for `target`, a later
    commit the launcher found green, here and verified? "<target> <commit GitHub built>" or ""."""
    if sha == target or git(repo, "merge-base", "--is-ancestor", sha, target).returncode != 0:
        return ""
    n = Newer(repo, sha, includes, cache, gh)
    n.green = lambda: target
    n.look()
    return "%s %s" % (n.commit, n.target) if n.ready else ""


# ---- the local side --------------------------------------------------------------------

def descendants(pid):
    kids = {}
    ps = subprocess.run(["ps", "-axo", "pid=,ppid="], capture_output=True, text=True).stdout
    for line in ps.splitlines():
        p, pp = line.split()
        kids.setdefault(int(pp), []).append(int(p))
    out, todo = [], [pid]
    while todo:
        p = todo.pop()
        out.append(p)
        todo += kids.get(p, [])
    return out


def stop_tree(proc, grace=10):
    """Only this build's own processes: it, and what it started."""
    pids = descendants(proc.pid)
    for sig in (signal.SIGTERM, signal.SIGKILL):
        for p in pids:
            try:
                os.kill(p, sig)
            except OSError:
                pass
        try:
            proc.wait(timeout=grace)
        except subprocess.TimeoutExpired:
            continue
        pids = [p for p in pids if p != proc.pid and alive(p)]
        if not pids:
            return


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def record_finished(done, commit, built):
    """The finished build that waits for its deploy: <done> names the commit and <done>.hosted that and the
    commit GitHub built. rust-auto-build-authority.sh reads both; this is the one place that writes them
    for a build that took over."""
    for path, text in ((done + ".hosted", "%s %s\n" % (commit, built)), (done, commit + "\n")):
        with open(path + ".new", "w") as f:
            f.write(text)
        os.replace(path + ".new", path)


def race(hosted, command, head_start, sha, newer=None, done=""):
    t0, local, local_t0, rc, over_at = time.time(), None, None, None, None
    hosted.start()
    if newer:
        newer.start()

    def halt():
        hosted.stop.set()
        if newer:
            newer.stop.set()

    def on_term(*_):
        halt()
        if local and local.poll() is None:
            stop_tree(local)
        sys.exit(143)
    signal.signal(signal.SIGTERM, on_term)

    while True:
        if hosted.over.is_set() and hosted.ready:
            halt()
            if local and local.poll() is None:
                stop_tree(local)
            return report(hosted, "hosted", 10, local_t0, t0, sha)
        if newer and newer.ready and (local is None or local.poll() is None):
            halt()
            if local:
                stop_tree(local)
            # `file` names the commit GitHub built, which may be an earlier one of the same program.
            say("deploy of %s gives way: a newer commit is green and its hosted file is here and verified "
                "verdict=deploy_superseded to=%s file=%s" % (sha, newer.commit, newer.target))
            if done:
                record_finished(done, newer.commit, newer.target)
            return report(hosted, "superseded", 11, local_t0, t0, sha)
        if local is None:
            # From the push when that is known: a head start already used up is not given twice.
            begin = min(t0, hosted.created or t0) + head_start
            # Without a hosted file the compile starts at once, unless a newer build is on its
            # way: then the rest of the head start is left to it. One look answers that; a look
            # that takes over a minute is not waited for.
            over = hosted.over.is_set()
            if over and newer:
                over_at = over_at or time.time()
                newer.wake.set()
                over = not newer.coming if newer.asked.is_set() else time.time() - over_at > 60
            if over or time.time() >= begin:
                local_t0 = time.time()
                local = subprocess.Popen(command)
        elif rc is None and local.poll() is not None:
            rc = local.returncode
            if rc == 0:
                halt()
                return report(hosted, "local", 0, local_t0, t0, sha)
            say("deploy local build failed rc=%d; %s verdict=deploy_local_failed"
                % (rc, "nothing hosted either" if hosted.over.is_set() else "the hosted build may still arrive"))
        if rc is not None and hosted.over.is_set() and not hosted.ready:
            halt()
            return report(hosted, "none", rc if rc > 0 and rc not in (10, 11) else 1, local_t0, t0, sha)
        time.sleep(0.5)


def report(h, source, code, local_t0, t0, sha):
    n = lambda v: "unmeasured" if v is None else "%d" % round(v)
    now = time.time()
    build = h.build_s if source == "hosted" else (now - local_t0 if local_t0 else None)
    if h.reason in ("attestation_missing", "attestation_refused", "attestation_unread", "verifier_unavailable",
                    "binary_corrupt", "not_a_mac_server", "download_corrupt", "file_missing", "unpack_failed",
                    "download_too_large", "file_too_large", "binary_too_large"):
        say("WARN hosted server for %s refused: %s (%s); download deleted, compiled here instead "
            "verdict=deploy_hosted_refused" % (h.sha or sha, h.reason, h.detail))
    say("deploy source=%s sha=%s hosted_sha=%s build_s=%s wait_s=%s download_s=%s verify_s=%s verified=%s "
        "local_started_after_s=%s hosted=%s github_errors=%d run=%d check_s=%s unpack_s=%s connections=%d "
        "verdict=deploy_source"
        % (source, sha, h.sha or "none", n(build), n(h.wait_s if h.wait_s is not None else now - h.t0),
           n(h.download_s), n(h.verify_s), "yes" if h.ready else "no",
           n(local_t0 - t0 if local_t0 else None), h.reason or ("ready" if h.ready else "still_building"),
           getattr(h.gh, "errors", 0), h.run_id, n(h.check_s), n(h.unpack_s), getattr(h.gh, "parts", 1)))
    if h.detail and h.reason and source != "hosted":
        say("deploy hosted detail: %s" % h.detail)
    return code


def main(argv):
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("race")
    r.add_argument("--repo", required=True)
    r.add_argument("--sha", required=True)
    r.add_argument("--out", required=True)
    r.add_argument("--includes", default="")
    r.add_argument("--head-start", type=float, default=0)
    r.add_argument("--done", default="")   # where a newer build that takes over is recorded
    r.add_argument("command", nargs=argparse.REMAINDER)
    w = sub.add_parser("newest")
    for o in ("--repo", "--sha", "--target"):
        w.add_argument(o, required=True)
    w.add_argument("--includes", default="")
    a = ap.parse_args(argv)
    inc = []
    if a.includes and os.path.isfile(a.includes):
        inc = [l.strip() for l in open(a.includes) if l.strip()]
    if a.cmd == "newest":
        if not all(re.fullmatch("[0-9a-f]{40}", x) for x in (a.sha, a.target)):
            ap.error("--sha and --target are 40 hex digits")
        cache = os.environ.get("AMUX_DEPLOY_HOSTED_DIR") or os.path.expanduser("~/.amux/hosted-server")
        os.makedirs(cache, mode=0o700, exist_ok=True)
        try:
            print(newest(a.repo, a.sha, a.target, inc, cache))
        except (Refused, Unavailable) as e:
            print("deploy_hosted newest: %s %s" % (e.reason, e.detail), file=sys.stderr)
        return 0
    command = a.command[1:] if a.command[:1] == ["--"] else a.command
    if not re.fullmatch("[0-9a-f]{40}", a.sha) or not command:
        ap.error("--sha is 40 hex digits and a build command follows --")
    shas = candidates(a.repo, a.sha, inc) if inc else [a.sha]
    cache = os.environ.get("AMUX_DEPLOY_HOSTED_DIR") or os.path.expanduser("~/.amux/hosted-server")
    os.makedirs(cache, mode=0o700, exist_ok=True)
    os.makedirs(os.path.dirname(a.out), exist_ok=True)
    return race(Hosted(shas, a.out, cache), command, a.head_start, a.sha, Newer(a.repo, a.sha, inc, cache), a.done)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
