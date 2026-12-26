#!/usr/bin/env python3
"""Install and update the outside apps on this machine (docs/design/external-tools.md).

    sync.py [--only id,id] [--dry-run]
    sync.py --remove id          # the app's builds and its state entry; its files stay

Which apps: --only, else AMUX_TOOLS_APPS, else the apps this machine chose in
the Craft tab's Apps view (tools/chosen.json). Every app is opt-in.

For each tool in tools/registry.json: take the commit it is pinned to there (an app
with no pin is not installed), fetch that commit's builds (the CLI for this machine, the browser build)
from the amux repo's tools-build artifacts, or with no GitHub token from the
public release the builder copies them to, check them, and switch to them. The CLI and
the browser build are installed and switched separately, so one that is built
still arrives while the other is pending.

Layout, under $AMUX_HOME/tools (default ~/.amux/tools):
    <id>/cli/<sha12>/<bin>     <id>/cli/current -> <sha12>
    <id>/web/<sha12>/...       <id>/web/current -> <sha12>
    lib/                       this module, the MCP proxy and the registry, as last synced
    state.json                 what is installed, read by the server (/api/tools) and the proxy
    progress/<id>.json         the step a running install is on, read by the server for Craft > Apps

A switch is a symlink replaced by rename, after the new build passed its check,
and the previous build is kept, so a bad build never replaces a working one and
one can be put back by hand. Every outcome is a line in logs/tools-sync.log with
a verdict; the exit status is 1 when a tool that had a build to install failed.
"""
import contextlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import amux_tools as at  # noqa: E402

AMUX_HOME = os.environ.get("AMUX_HOME") or os.path.expanduser("~/.amux")
ROOT = os.path.join(AMUX_HOME, "tools")
LOG = os.path.join(AMUX_HOME, "logs", "tools-sync.log")
OWN_REPO = os.environ.get("AMUX_TOOLS_REPO", "mixpeek/amux")
RELEASE_TAG = os.environ.get("AMUX_TOOLS_RELEASE", at.RELEASE_TAG)
RATE = os.environ.get("AMUX_TOOLS_RATE", "4m")  # curl --limit-rate: the Mac shares one uplink
KEEP = 2  # current and the one before it


def log(verdict, **kw):
    line = {"ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "verdict": verdict, **kw}
    os.makedirs(os.path.dirname(LOG), exist_ok=True)
    with open(LOG, "a") as f:
        f.write(json.dumps(line) + "\n")
    print(json.dumps(line), file=sys.stderr)


# ---- Progress: what a running install is doing, for the Craft tab ------------
#
# One small file per app, replaced by rename. The server reads it only while an
# install it started is running, so a file left by a killed run is never shown.
# Steps: waiting, finding, downloading (with bytes and total), checking,
# unpacking, starting. `part` of `parts` counts an app's separate builds.

NOW = {}


def progress_file(tid):
    return os.path.join(ROOT, "progress", tid + ".json")


_PROGRESS_UNWRITTEN = set()


def progress(step, **kw):
    """Record the step the current app is on. Never fails an install."""
    if not NOW:
        return
    p = progress_file(NOW["tool"])
    tmp = f"{p}.{os.getpid()}"
    try:
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(tmp, "w") as f:
            json.dump({**NOW, "step": step, **kw}, f)
        os.replace(tmp, p)
    except OSError as e:
        # A card stuck on an old step must leave a reason in tools-sync.log (A4).
        # Once per app per run; the install goes on.
        if NOW["tool"] not in _PROGRESS_UNWRITTEN:
            _PROGRESS_UNWRITTEN.add(NOW["tool"])
            log("tool_progress_not_written", tool=NOW["tool"], step=step, error=str(e)[:200])


def progress_app(tid, part=1, parts=1):
    """Name the app (and which of its builds) the next steps belong to. None: no app."""
    if NOW and NOW["tool"] != tid:
        with contextlib.suppress(OSError):
            os.unlink(progress_file(NOW["tool"]))
    NOW.clear()
    if tid:
        NOW.update(tool=tid, part=part, parts=parts)


def content_length(headers):
    """The size of the file itself from curl's header dump: a redirect's own
    length comes first and is not it. None when the host did not say."""
    size = None
    for block in re.split(r"\r?\n\r?\n", headers):
        status = re.match(r"HTTP/\S+\s+(\d+)", block)
        if status and not status[1].startswith("2"):
            continue
        m = re.search(r"(?im)^content-length:\s*(\d+)", block)
        if m:
            size = int(m[1])
    return size or None


@contextlib.contextmanager
def watch_download(dest):
    """Report the size of `dest` twice a second while curl writes it. Yields the
    curl arguments that save the response headers, which carry the full size."""
    head = dest + ".headers"
    stop = threading.Event()

    def report():
        total = None
        while True:
            try:
                done = os.path.getsize(dest)
            except OSError:
                done = 0
            if total is None:
                with contextlib.suppress(OSError), open(head, errors="replace") as f:
                    total = content_length(f.read())
            progress("downloading", bytes=done, total=total)
            if stop.wait(0.5):
                return
    t = threading.Thread(target=report, daemon=True)
    t.start()
    try:
        yield ["-D", head]
    finally:
        stop.set()
        t.join()
        with contextlib.suppress(OSError):
            os.unlink(head)


def token():
    tok = os.environ.get("GH_TOKEN")
    if tok:
        return tok
    helper = os.path.join(AMUX_HOME, "github-app", "get-token.sh")
    if os.path.exists(helper):
        r = subprocess.run([helper, "--raw"], capture_output=True, text=True, timeout=60)
        if r.returncode == 0 and r.stdout.strip():
            return r.stdout.strip()
    return None


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):
        return None


def fetch_text(url):
    req = urllib.request.Request(url, headers={"User-Agent": "amux-tools"})
    with urllib.request.urlopen(req, timeout=30) as r:
        return r.read(4096).decode("utf-8", "replace")


def release_asset(name):
    """Build `name` in the public release the builder's publish job keeps, or
    None when it is not there yet. Needs no token, and does not expire the way
    an Actions artifact does (90 days), so this is how a customer box installs."""
    url = f"https://github.com/{OWN_REPO}/releases/download/{RELEASE_TAG}/{name}.zip"
    try:
        text = fetch_text(url + ".sha256")
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return None
        raise
    digest = (text.split() or [""])[0].lower()
    if not re.fullmatch(r"[0-9a-f]{64}", digest):
        raise RuntimeError(f"{name}.zip.sha256 holds no sha256")
    return {"release_url": url, "digest": "sha256:" + digest}


def find_build(name, get, tok):
    """Where to fetch build `name`: this repo's CI artifact when there is a
    token, else (or when the artifact is gone) the public release copy."""
    if tok:
        try:
            art = find_artifact(name, get)
        except Exception as e:  # the release copy may still be there
            log("tool_artifact_lookup_failed", artifact=name, error=str(e)[:300])
            art = None
        if art:
            return art
    return release_asset(name)


def download_artifact(art, dest, tok):
    """A build's zip into `dest`, checked against its sha256. An artifact: GitHub
    answers with a redirect to signed storage, and the token goes to GitHub only,
    never to the storage host. A release copy needs no token at all."""
    if "release_url" in art:
        with watch_download(dest) as head:
            subprocess.run(["curl", "-fsSL", "--retry", "2", "--limit-rate", RATE, *head, "-o", dest, art["release_url"]],
                           check=True, timeout=1800)
        if not (art.get("digest") or "").startswith("sha256:"):
            raise RuntimeError("a release copy without its sha256 is never installed")
        check_digest(dest, art["digest"])
        return
    req = urllib.request.Request(art["archive_download_url"], headers={
        "Authorization": "Bearer " + tok, "Accept": "application/vnd.github+json", "User-Agent": "amux-tools"})
    try:
        urllib.request.build_opener(NoRedirect).open(req, timeout=60)
        raise RuntimeError("expected a redirect to the artifact's storage")
    except urllib.error.HTTPError as e:
        if e.code not in (301, 302, 303, 307, 308):
            raise
        where = e.headers["Location"]
    with watch_download(dest) as head:
        subprocess.run(["curl", "-fsSL", "--retry", "2", "--limit-rate", RATE, *head, "-o", dest, where],
                       check=True, timeout=1800)
    if art.get("digest"):
        check_digest(dest, art["digest"])


def check_digest(path, digest):
    import hashlib
    progress("checking")
    want = digest.removeprefix("sha256:")
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    if h.hexdigest() != want:
        raise RuntimeError(f"digest mismatch: {h.hexdigest()} != {want}")


class MissingLibs(RuntimeError):
    """A Linux CLI that needs system libraries this machine lacks."""
    def __init__(self, libs):
        self.libs = libs
        super().__init__(f"missing system libraries: {', '.join(libs)}; as root run "
                         f"{os.path.join(ROOT, 'lib', 'linux-runtime-deps.sh')} (amux: scripts/tools/linux-runtime-deps.sh)")


def missing_libs(binary, run=subprocess.run):
    """The shared libraries `binary` links that ldd cannot find. Without this a
    launch fails with a loader error that names one library at a time."""
    try:
        r = run(["ldd", binary], capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        return []  # no ldd: the launch check that follows still fails by name
    return sorted({ln.split("=>")[0].strip() for ln in (r.stdout or "").splitlines() if "=> not found" in ln})


def find_artifact(name, get):
    found = get(f"/repos/{OWN_REPO}/actions/artifacts?name={name}&per_page=5").get("artifacts", [])
    live = [a for a in found if not a.get("expired")]
    return max(live, key=lambda a: a.get("created_at") or "") if live else None


def mcp_probe(binary, args, timeout=30):
    """Start the CLI's headless MCP server in a scratch folder and ask for its
    tools. Returns the tool count; raises when it does not answer."""
    with tempfile.TemporaryDirectory() as d:
        argv = [binary] + [a.replace("{read}", d).replace("{write}", d) for a in args]
        msgs = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "amux-tools-sync", "version": "1"}}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        ]
        r = subprocess.run(argv, input="".join(json.dumps(m) + "\n" for m in msgs), capture_output=True,
                           text=True, timeout=timeout, cwd=d)
        for line in r.stdout.splitlines():
            try:
                m = json.loads(line)
            except ValueError:
                continue
            if m.get("id") == 2 and "result" in m:
                return len(m["result"].get("tools", []))
        raise RuntimeError(f"no tools/list answer (exit {r.returncode}): {r.stderr.strip()[-300:]}")


def switch(kind_dir, sha12):
    """Point <kind_dir>/current at <sha12> by rename, then keep only KEEP builds."""
    link = os.path.join(kind_dir, "current")
    tmp = os.path.join(kind_dir, f".current.{os.getpid()}")
    if os.path.lexists(tmp):
        os.unlink(tmp)
    os.symlink(sha12, tmp)
    os.replace(tmp, link)
    builds = sorted((d for d in os.listdir(kind_dir) if not d.startswith(".") and d != "current"),
                    key=lambda d: os.path.getmtime(os.path.join(kind_dir, d)), reverse=True)
    keep = {sha12} | set(builds[:KEEP])
    for d in builds:
        if d not in keep:
            shutil.rmtree(os.path.join(kind_dir, d), ignore_errors=True)


def installed_sha(kind_dir):
    link = os.path.join(kind_dir, "current")
    return os.readlink(link) if os.path.islink(link) else None


def install_kind(tool, kind, up, art, tok):
    """Fetch, unpack, check and switch one kind. Returns its state entry."""
    sha12 = up["sha"][:12]
    kind_dir = os.path.join(ROOT, tool["id"], kind)
    os.makedirs(kind_dir, exist_ok=True)
    final = os.path.join(kind_dir, sha12)
    stage = tempfile.mkdtemp(prefix=f".{sha12}.", dir=kind_dir)
    try:
        z = os.path.join(stage, "a.zip")
        download_artifact(art, z, tok)
        progress("unpacking")
        with zipfile.ZipFile(z) as zf:
            for n in zf.namelist():
                if n.startswith("/") or ".." in n.split("/"):
                    raise RuntimeError(f"unsafe path in artifact: {n}")
            zf.extractall(os.path.join(stage, "x"))
        os.unlink(z)
        root = os.path.join(stage, "x")
        with open(os.path.join(root, "tool.json")) as f:
            meta = json.load(f)
        if meta.get("sha") != up["sha"] or meta.get("id") != tool["id"]:
            raise RuntimeError(f"artifact describes {meta.get('id')}@{meta.get('sha')}, wanted {tool['id']}@{up['sha']}")
        entry = {"sha": up["sha"], "tag": up["tag"], "installed_at": int(time.time())}
        progress("starting")
        if kind == "cli":
            binary = os.path.join(root, "bin", tool["cli_bin"])
            os.chmod(binary, 0o755)
            if sys.platform == "darwin":  # a downloaded binary carries quarantine, which blocks a launch
                subprocess.run(["xattr", "-d", "com.apple.quarantine", binary], capture_output=True)
            if sys.platform.startswith("linux"):
                libs = missing_libs(binary)
                if libs:
                    raise MissingLibs(libs)
            v = subprocess.run([binary, "--version"], capture_output=True, text=True, timeout=30)
            entry["version"] = (v.stdout or v.stderr).strip().splitlines()[0] if (v.stdout or v.stderr).strip() else ""
            entry["mcp_tools"] = mcp_probe(binary, tool["mcp"])
            if entry["mcp_tools"] < 1:
                raise RuntimeError("its MCP server lists no tools")
        else:
            web = os.path.join(root, "web")
            # A build may ship its module as `.wasm.bin` (figcraft 0.21: served as plain bytes
            # and wrapped as wasm by its loader, so any static host works).
            if not os.path.isfile(os.path.join(web, "index.html")) or not any(f.endswith((".wasm", ".wasm.bin")) for f in os.listdir(web)):
                raise RuntimeError("the browser build has no index.html or .wasm (or .wasm.bin)")
        if os.path.exists(final):
            shutil.rmtree(final)
        os.replace(os.path.join(root, "bin") if kind == "cli" else os.path.join(root, "web"), final)
        switch(kind_dir, sha12)
        entry["path"] = os.path.join(kind_dir, "current") + (os.sep + tool["cli_bin"] if kind == "cli" else "")
        return entry
    finally:
        shutil.rmtree(stage, ignore_errors=True)


def sha256_file(path):
    import hashlib
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def fetch_url(url, dest):
    """Download a vendor file at the machine's shared rate cap."""
    with watch_download(dest) as head:
        r = subprocess.run(["curl", "-fsSL", "--retry", "3", "--limit-rate", RATE, *head, "-o", dest, url],
                           capture_output=True, text=True, timeout=3600)
    if r.returncode != 0:
        raise RuntimeError(f"download failed ({r.returncode}): {r.stderr.strip()[:300]}")


def install_download(tool, up):
    """Install a vendor release (source: download): fetch it, refuse it unless
    its sha256 is the one the vendor published, unpack it, check that it runs,
    and switch <id>/app/current to it. Returns the state entry."""
    kind_dir = os.path.join(ROOT, tool["id"], "app")
    os.makedirs(kind_dir, exist_ok=True)
    ver = up["tag"]
    final = os.path.join(kind_dir, ver)
    stage = tempfile.mkdtemp(prefix=f".{ver}.", dir=kind_dir)
    try:
        f = os.path.join(stage, up["asset"])
        fetch_url(up["url"], f)
        progress("checking")
        got = sha256_file(f)
        if got != up["sha"]:
            raise RuntimeError(f"sha256 {got[:16]}… does not match the published {up['sha'][:16]}…")
        progress("unpacking")
        out = os.path.join(stage, "x")
        os.makedirs(out)
        bins = (tool.get("download") or {}).get("binary", {})
        if f.endswith(".dmg"):
            mnt = os.path.join(stage, "mnt")
            os.makedirs(mnt)
            r = subprocess.run(["hdiutil", "attach", "-nobrowse", "-readonly", "-noautoopen", "-mountpoint", mnt, f],
                               capture_output=True, text=True, timeout=300)
            if r.returncode != 0:
                raise RuntimeError(f"the disk image did not mount: {r.stderr.strip()[:300]}")
            try:
                apps = [a for a in os.listdir(mnt) if a.endswith(".app")]
                if not apps:
                    raise RuntimeError("the disk image holds no .app")
                subprocess.run(["ditto", os.path.join(mnt, apps[0]), os.path.join(out, apps[0])], check=True, timeout=900)
            finally:
                subprocess.run(["hdiutil", "detach", mnt, "-force"], capture_output=True, timeout=120)
            subprocess.run(["xattr", "-dr", "com.apple.quarantine", out], capture_output=True)
            rel = bins.get("macos", "")
        elif f.endswith((".tar.xz", ".tar.gz", ".tgz")):
            subprocess.run(["tar", "-xf", f, "-C", out], check=True, timeout=900)
            rel = bins.get("linux", "")
        else:
            raise RuntimeError(f"no unpacker for {up['asset']}")
        os.unlink(f)
        binary = os.path.join(out, rel.format(version=ver))
        if not os.access(binary, os.X_OK):
            raise RuntimeError(f"no program at {rel.format(version=ver)} in the release")
        progress("starting")
        v = subprocess.run([binary, "--version"], capture_output=True, text=True, timeout=180)
        line = next((ln.strip() for ln in (v.stdout or "").splitlines() if ln.strip()), "")
        if v.returncode != 0 or ver not in line:
            raise RuntimeError(f"it did not run: --version said {line[:120]!r} (exit {v.returncode})")
        if os.path.exists(final):
            shutil.rmtree(final)
        os.replace(out, final)
        switch(kind_dir, ver)
        return {"sha": up["sha"], "tag": ver, "version": line, "installed_at": int(time.time()),
                "path": os.path.join(kind_dir, "current", rel.format(version=ver))}
    finally:
        shutil.rmtree(stage, ignore_errors=True)


def remove(tid):
    """Take an app off this machine: its builds and its state entry. The files
    made with it (~/Craft/<id>) are the owner's and stay."""
    if not re.fullmatch(r"[a-z0-9-]{1,64}", tid or ""):
        log("tool_remove_refused", tool=tid, why="not an app id")
        return 2
    shutil.rmtree(os.path.join(ROOT, tid), ignore_errors=True)
    try:
        state = json.load(open(os.path.join(ROOT, "state.json")))
    except (OSError, ValueError):
        state = None
    if state is not None:
        (state.get("tools") or {}).pop(tid, None)
        write_state(state)
    log("tool_removed", tool=tid, measured=True)
    return 0


def install_lib():
    """This module, the proxy and the registry, as the copy that ran this sync,
    so the proxy every worker starts matches the state it reads."""
    lib = os.path.join(ROOT, "lib")
    stage = tempfile.mkdtemp(prefix=".lib.", dir=ROOT)
    for f in ("amux_tools.py", "mcp_proxy.py", "sync.py", "linux-runtime-deps.sh"):
        if os.path.exists(os.path.join(HERE, f)):
            shutil.copy2(os.path.join(HERE, f), os.path.join(stage, f))
    shutil.copy2(at.registry_path(), os.path.join(stage, "registry.json"))
    old = lib + ".old"
    if os.path.exists(lib):
        shutil.rmtree(old, ignore_errors=True)
        os.replace(lib, old)
    os.replace(stage, lib)
    shutil.rmtree(old, ignore_errors=True)


def register_mcp(state):
    """Give every worker the proxy once (~/.amux/mcp.json, through the server so
    the dashboard's MCP tab and this agree). If the owner removes it there, it
    stays removed: AMUX_TOOLS_MCP=1 puts it back, =0 never adds it."""
    want = os.environ.get("AMUX_TOOLS_MCP", "")
    if want == "0":
        return "tools_mcp_off"
    reg_file = os.path.join(AMUX_HOME, "mcp.json")
    try:
        servers = json.load(open(reg_file)).get("mcpServers", {})
    except (OSError, ValueError):
        servers = {}
    if "craft" in servers:
        state["mcp_registered"] = True
        return "tools_mcp_present"
    if state.get("mcp_registered") and want != "1":
        return "tools_mcp_removed_by_owner"
    cfg = {"command": "python3", "args": [os.path.join(ROOT, "lib", "mcp_proxy.py")]}
    url = subprocess.run(["amux", "url"], capture_output=True, text=True).stdout.strip() or "https://localhost:8824"
    body = json.dumps({"bulk": {"craft": cfg}}).encode()
    import ssl
    ctx = ssl.create_default_context()
    ctx.check_hostname, ctx.verify_mode = False, ssl.CERT_NONE
    req = urllib.request.Request(url + "/api/mcp", data=body, method="POST", headers={
        "Content-Type": "application/json", "X-Amux-Session": os.environ.get("AMUX_SESSION", "tools-sync")})
    urllib.request.urlopen(req, timeout=20, context=ctx).read()
    state["mcp_registered"] = True
    return "tools_mcp_registered"


def sync_download(tool, st, dry):
    """One vendor-download app: its newest release for this machine, installed
    when it is not already. Returns 1 when an install failed, else 0."""
    tid = tool["id"]
    try:
        up = at.resolve_download(tool)
    except Exception as e:
        st.update({"verdict": "tool_resolve_failed", "error": str(e)[:300]})
        log("tool_resolve_failed", tool=tid, error=str(e)[:300])
        return 0
    st.pop("error", None)
    st["upstream"] = {"tag": up["tag"], "sha": up["sha"], "url": up["url"]}
    if installed_sha(os.path.join(ROOT, tid, "app")) == up["tag"] and st.get("app"):
        st["verdict"] = "tool_current"
        return 0
    if dry:
        log("tool_update_available", tool=tid, kind="app", tag=up["tag"])
        return 0
    try:
        st["app"] = install_download(tool, up)
        st.pop("app_error", None)
        st["verdict"] = "tool_current"
        log("tool_installed", tool=tid, kind="app", tag=up["tag"], sha=up["sha"][:12])
        return 0
    except Exception as e:
        st["app_error"] = str(e)[:500]
        st["verdict"] = "tool_partial" if st.get("app") else "tool_not_installed"
        log("tool_install_failed", tool=tid, kind="app", tag=up["tag"], error=str(e)[:500])
        return 1


def write_state(state):
    p = os.path.join(ROOT, "state.json")
    tmp = p + f".{os.getpid()}"
    with open(tmp, "w") as f:
        json.dump(state, f, indent=1, sort_keys=True)
    os.replace(tmp, p)


def main(argv):
    os.makedirs(ROOT, exist_ok=True)
    # Two syncs at once (a schedule and a run by hand, say) would switch the
    # same links.
    import fcntl
    lock = open(os.path.join(ROOT, ".sync.lock"), "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        # A periodic sync can skip a turn. A run someone asked for (an Install
        # or Remove in Craft > Apps, which pass --only or --remove) waits its
        # turn: exiting 0 here read as "installed" to the server (land review
        # F2, 2026-12-23).
        if "--only" not in argv and "--remove" not in argv:
            log("tools_sync_busy", why="another sync holds tools/.sync.lock")
            return 0
        log("tools_sync_waiting", why="another sync holds tools/.sync.lock; a requested run waits for it")
        if "--only" in argv:
            # The run in progress may be on this same app: its next step then
            # replaces this one, which is the truer thing to show.
            progress_app(argv[argv.index("--only") + 1])
            progress("waiting")
        fcntl.flock(lock, fcntl.LOCK_EX)
    if "--remove" in argv:
        return remove(argv[argv.index("--remove") + 1] if argv.index("--remove") + 1 < len(argv) else "")
    dry = "--dry-run" in argv
    tools = at.load_registry()
    try:
        state = json.load(open(os.path.join(ROOT, "state.json")))
    except (OSError, ValueError):
        state = {}
    state.setdefault("tools", {})
    # --only, else AMUX_TOOLS_APPS, else what this machine chose in the Apps view.
    picked = argv[argv.index("--only") + 1] if "--only" in argv else os.environ.get("AMUX_TOOLS_APPS", "")
    only = {t.strip() for t in picked.split(",") if t.strip()}
    if not only:
        chosen = at.read_chosen(ROOT)
        if chosen is None:
            chosen = at.installed_ids(state)
            if not dry:
                at.write_chosen(ROOT, chosen)
            log("tools_chosen_seeded", apps=chosen, measured=True, n_considered=len(chosen))
        only = set(chosen)
        if not only:
            log("tools_sync_nothing_chosen", why="no app is chosen in the Craft tab's Apps view", measured=True)
    tok = token()
    if not tok:
        # A customer box has no GitHub token. Upstream releases are public (60
        # unauthenticated API calls an hour; a sync uses two per app) and the
        # builds come from the public release copy.
        log("tools_sync_tokenless", source=f"{OWN_REPO} release {RELEASE_TAG}")
    get = lambda path: at.gh_get(path, tok or "")  # noqa: E731
    failed = 0
    for tid, tool in sorted(tools.items()):
        if tid not in only:
            continue
        st = state["tools"].setdefault(tid, {})
        st.update({"label": tool["label"], "group": tool["group"], "repo": tool["repo"],
                   "native": tool["native"], "also": tool["also"], "bridge": tool["bridge"]})
        if not dry:
            progress_app(tid)
            progress("finding")
        if tool["source"] == "download":
            failed += sync_download(tool, st, dry)
            continue
        try:
            up = at.resolve(tool, get)
        except Exception as e:
            st.update({"verdict": "tool_resolve_failed", "error": str(e)})
            log("tool_resolve_failed", tool=tid, error=str(e))
            continue
        st["upstream"] = up
        # The app's shared folder (the Craft tab lists it; the proxy grants it).
        import mcp_proxy
        os.makedirs(mcp_proxy.craft_dir(tid), exist_ok=True)
        target = at.host_target()
        names = at.artifact_names(tid, up["sha"], target)
        kinds = tool.get("kinds", ("cli", "web"))
        if "cli" in kinds and not target:
            # Fetching another machine's build only fails at launch ("Exec format
            # error", every Linux box before 2026-12-21), so say why there is none.
            import platform
            kinds = [k for k in kinds if k != "cli"]
            st["cli_unsupported"] = f"no CLI is built for {platform.system()} {platform.machine()}"
            log("tool_cli_unsupported", tool=tid, system=platform.system(), machine=platform.machine())
        else:
            st.pop("cli_unsupported", None)
        need = [k for k in kinds if not (installed_sha(os.path.join(ROOT, tid, k)) == up["sha"][:12] and st.get(k))]
        for i, kind in enumerate(need, 1):
            if not dry:
                progress_app(tid, i, len(need))
                progress("finding")
            try:
                art = find_build(names[kind], get, tok)
            except Exception as e:
                failed += 1
                st[kind + "_error"] = str(e)[:500]
                log("tool_build_lookup_failed", tool=tid, kind=kind, artifact=names[kind], error=str(e)[:500])
                continue
            if not art:
                st[kind + "_pending"] = names[kind]
                log("tool_build_pending", tool=tid, kind=kind, artifact=names[kind], tag=up["tag"])
                continue
            if dry:
                log("tool_update_available", tool=tid, kind=kind, tag=up["tag"])
                continue
            try:
                st[kind] = install_kind(tool, kind, up, art, tok)
                st.pop(kind + "_pending", None)
                st.pop(kind + "_error", None)
                st.pop(kind + "_missing_libs", None)
                log("tool_installed", tool=tid, kind=kind, tag=up["tag"], sha=up["sha"][:12],
                    **({"mcp_tools": st[kind]["mcp_tools"]} if kind == "cli" else {}))
            except MissingLibs as e:
                failed += 1
                st[kind + "_error"] = str(e)[:500]
                st[kind + "_missing_libs"] = e.libs
                log("tool_cli_missing_libs", tool=tid, kind=kind, tag=up["tag"], libs=e.libs,
                    fix="sudo bash " + os.path.join(ROOT, "lib", "linux-runtime-deps.sh"))
            except Exception as e:
                failed += 1
                st[kind + "_error"] = str(e)[:500]
                log("tool_install_failed", tool=tid, kind=kind, tag=up["tag"], error=str(e)[:500])
        st["verdict"] = "tool_unsupported" if not kinds else "tool_current" if all(st.get(k) and st[k]["sha"] == up["sha"] for k in kinds) else \
            "tool_partial" if st.get("cli") or st.get("web") else "tool_not_installed"
    if not dry:
        install_lib()
        # Workers get the proxy only once some app's CLI passed its check: with
        # none, every craft tool call would fail (sandbox, 2026-12-21).
        clis = sorted(t for t, st in state["tools"].items() if (st.get("cli") or {}).get("mcp_tools", 0) >= 1)
        if not clis:
            log("tools_mcp_skipped_no_cli", why="no app's command-line build is installed and checked")
        else:
            try:
                v = register_mcp(state)
                log(v, n_cli=len(clis))
            except Exception as e:
                log("tools_mcp_register_failed", error=str(e)[:300])
    n = len([t for t in state["tools"] if t in only])
    state.update({"schema": 1, "measured": True, "n_considered": n, "checked_at": int(time.time()), "root": ROOT})
    state.pop("why_unmeasured", None)
    write_state(state)
    progress_app(None)
    cur = sum(1 for t in state["tools"].values() if t.get("verdict") == "tool_current")
    log("tools_sync_done", n_considered=n, current=cur, failed=failed, measured=True)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
