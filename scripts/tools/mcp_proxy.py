#!/usr/bin/env python3
"""One MCP server that gives a worker every installed outside app
(docs/design/external-tools.md).

Every Claude worker starts every server in ~/.amux/mcp.json when it launches.
Sixteen apps as sixteen servers would be about a thousand resident processes
across the fleet, so this is one small process per worker that starts an app's
own headless MCP server (`<app>-cli mcp --headless`) the first time the worker
calls it, and stops it after AMUX_TOOLS_IDLE_S (default 1800) without a call.

Three tools, so a worker's context holds three schemas, not four hundred:
    craft_apps                       the installed apps, what each opens, its version
    craft_tools {app, tool?}         that app's tools (one tool's full schema with `tool`)
    craft_call {app, tool, arguments}   call one, its answer passed through as is

Files: an app reads and writes only inside the worker's folder (the directory
the worker was started in, or AMUX_TOOLS_ROOT) and its scratch folder ($TMPDIR
when it is the worker's ~/.amux/tmp/<worker>), its shared Craft folder and the
asset libraries. Some builds take each folder option once (WordCraft, GridCraft,
PdfCraft, PhotoCraft and TextureCraft, 2026-12-21, exit 2 on the second): such an
app gets one session per folder, and opening a file picks the folder it is in.
Each call is a line in
~/.amux/logs/tools-mcp.jsonl with a verdict.
"""
import collections
import json
import os
import queue
import re
import subprocess
import sys
import threading
import time

AMUX_HOME = os.environ.get("AMUX_HOME") or os.path.expanduser("~/.amux")
STATE = os.path.join(AMUX_HOME, "tools", "state.json")
LOG = os.path.join(AMUX_HOME, "logs", "tools-mcp.jsonl")
IDLE_S = int(os.environ.get("AMUX_TOOLS_IDLE_S", "1800"))
CALL_TIMEOUT_S = int(os.environ.get("AMUX_TOOLS_CALL_TIMEOUT_S", "600"))
INSTALL_TIMEOUT_S = int(os.environ.get("AMUX_TOOLS_INSTALL_TIMEOUT_S", "900"))
# A failed install is not retried for this long, so a worker looping on an app
# that cannot install here does not start a download per call.
INSTALL_RETRY_S = 600
HERE = os.path.dirname(os.path.abspath(__file__))
PROTOCOL = "2025-06-18"
OUT = threading.Lock()


def log(verdict, **kw):
    try:
        os.makedirs(os.path.dirname(LOG), exist_ok=True)
        with open(LOG, "a") as f:
            f.write(json.dumps({"ts": time.time(), "session": os.environ.get("AMUX_SESSION", ""),
                                "verdict": verdict, **kw}) + "\n")
    except OSError:
        pass


def send(msg):
    with OUT:
        sys.stdout.write(json.dumps(msg) + "\n")
        sys.stdout.flush()


def roots():
    base = os.path.realpath(os.environ.get("AMUX_TOOLS_ROOT") or os.getcwd())
    out = [base]
    tmp = os.path.realpath(os.environ.get("TMPDIR", ""))
    if tmp and tmp.startswith(os.path.realpath(os.path.join(AMUX_HOME, "tmp")) + os.sep) and tmp not in out:
        out.append(tmp)
    return out


def repo_assets(base):
    """The asset library of the repo `base` sits in: `assets/` at its root, or
    None. A worktree counts as its own repo, so work there stays there."""
    at = os.path.realpath(base)
    while not os.path.exists(os.path.join(at, ".git")):
        up = os.path.dirname(at)
        if up == at:
            return None
        at = up
    lib = os.path.join(at, "assets")
    return lib if os.path.isdir(lib) else None


def library_roots():
    """Asset libraries every app may open, edit and create files in. First the
    worker's own repo's `assets/` (owner, 2026-12-19: "each monorepo has its
    own craft roots"), then any folder in AMUX_CRAFT_ROOTS (colon-separated
    absolute paths, set at any scope). A path that is relative, missing, or
    overlaps amux's own home is left out and logged, so a typo or a wide value
    says so instead of failing quietly."""
    out, home = [], os.path.realpath(AMUX_HOME)
    own = repo_assets(roots()[0])
    for raw in ([own] if own else []) + (os.environ.get("AMUX_CRAFT_ROOTS") or "").split(":"):
        raw = raw.strip()
        if not raw:
            continue
        real = os.path.realpath(raw)
        why = ("not absolute" if not os.path.isabs(raw) else "missing" if not os.path.isdir(real)
               else "overlaps amux's home" if real == home or home.startswith(real.rstrip(os.sep) + os.sep)
               or real.startswith(home + os.sep) else "")
        if why:
            log("tools_library_root_skipped", path=raw, reason=why, measured=True)
        elif real not in out:
            out.append(real)
    return out


def craft_dir(tid):
    """The app's shared folder: the owner sees it in the Craft tab
    (AMUX_CRAFT_DIR/<id>, default ~/Craft/<id>)."""
    return os.path.realpath(os.path.join(craft_base(), tid))


def craft_base():
    """AMUX_CRAFT_DIR; else ~/Craft for the real amux home and <AMUX_HOME>/craft
    for any other (tests), as api/tools.rs craft_dir does."""
    if os.environ.get("AMUX_CRAFT_DIR"):
        return os.environ["AMUX_CRAFT_DIR"]
    home = os.path.expanduser("~")
    real = os.path.realpath(AMUX_HOME) == os.path.realpath(os.path.join(home, ".amux"))
    return os.path.join(home, "Craft") if real else os.path.join(AMUX_HOME, "craft")


def installed():
    try:
        st = json.load(open(STATE))
    except (OSError, ValueError):
        return {}
    return {tid: t for tid, t in st.get("tools", {}).items() if (t.get("cli") or {}).get("path")}


def guidance():
    """Which app for what, per app, from the registry the last sync installed."""
    try:
        tools = json.load(open(os.path.join(AMUX_HOME, "tools", "lib", "registry.json"))).get("tools", {})
    except (OSError, ValueError):
        return {}
    return {tid: {k: t[k] for k in ("use_for", "instead", "saves", "limits") if t.get(k)} for tid, t in tools.items()}


def registry_args(tid):
    """The app's MCP arguments from the registry copy the last sync installed."""
    reg = os.path.join(AMUX_HOME, "tools", "lib", "registry.json")
    try:
        r = json.load(open(reg))
        t = r["tools"].get(tid, {})
        return t.get("mcp") or r.get("defaults", {}).get("mcp") or []
    except (OSError, ValueError, KeyError):
        return ["mcp", "--headless", "--automation-read-root", "{read}", "--automation-write-root", "{write}"]


# How the apps' argument parsers say an option was repeated (clap; PdfCraft's own).
ONE_FOLDER = re.compile(r"root\b.*(cannot be used multiple times|given twice)")


class App:
    """One app's headless MCP server, started on first use. With `only`, it is
    confined to that one folder instead of all of them."""

    def __init__(self, tid, binary, only=None):
        self.tid, self.binary, self.only = tid, binary, only
        self.proc, self.lock, self.next_id, self.last = None, threading.Lock(), 1, time.time()

    def _argv(self):
        rs = [self.only] if self.only else roots()
        argv = [self.binary]
        for a in registry_args(self.tid):
            if a == "{read}" or a == "{write}":
                argv.append(rs[0])
            else:
                argv.append(a)
        # An app whose CLI takes no folder options (registry "confined": false)
        # gets its own arguments and nothing more: passing the flags makes it
        # refuse to start (12-14: FilmCraft, LightCraft, LoopCraft).
        if "{read}" not in registry_args(self.tid):
            return argv
        if self.only:
            return argv
        # The app's shared folder, so a worker can save where the owner looks.
        shared = craft_dir(self.tid)
        os.makedirs(shared, exist_ok=True)
        rs = rs + [shared] + [r for r in library_roots() if r not in rs and r != shared]
        # Every extra root is readable and writable, as the worker's own folder is.
        for extra in rs[1:]:
            argv += ["--automation-read-root", extra, "--automation-write-root", extra]
        return argv

    def _rpc(self, method, params=None, notify=False):
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        if notify:
            self.proc.stdin.write(json.dumps(msg) + "\n")
            self.proc.stdin.flush()
            return None
        rid = self.next_id
        self.next_id += 1
        msg["id"] = rid
        self.proc.stdin.write(json.dumps(msg) + "\n")
        self.proc.stdin.flush()
        # Lines arrive through the reader thread, so a silent app cannot hold
        # this call past its deadline (a blocking readline here would, and with
        # it this app's lock and the reaper).
        deadline = time.time() + CALL_TIMEOUT_S
        while True:
            left = deadline - time.time()
            if left <= 0:
                self._kill("call_timeout")
                raise RuntimeError(f"{self.tid} did not answer {method} in {CALL_TIMEOUT_S}s; it was stopped and restarts on the next call")
            try:
                line = self.lines.get(timeout=left)
            except queue.Empty:
                continue
            if line is None:
                code = self.proc.poll() if self.proc else None
                self.proc = None
                self.err.join(2)
                said = " ".join(self.said).strip()
                raise RuntimeError(f"{self.tid} exited (code {code})" + (f": {said[:400]}" if said else ""))
            try:
                m = json.loads(line)
            except ValueError:
                continue
            if m.get("id") == rid:
                if "error" in m:
                    raise RuntimeError(m["error"].get("message", str(m["error"])))
                return m.get("result")

    def _read(self, proc, lines):
        for line in proc.stdout:
            lines.put(line)
        lines.put(None)

    def _read_err(self, proc, said):
        """Keep the last lines the app wrote to stderr: they say why it exited."""
        for line in proc.stderr:
            if line.strip():
                said.append(line.strip())

    def _kill(self, why):
        p, self.proc = self.proc, None
        if p and p.poll() is None:
            p.kill()
            log("tools_app_stopped", app=self.tid, why=why)

    def _start(self):
        argv = self._argv()
        self.lines = queue.Queue()
        self.proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=subprocess.PIPE, text=True, errors="replace", bufsize=1,
                                     cwd=self.only or roots()[0])
        self.said = collections.deque(maxlen=6)
        self.err = threading.Thread(target=self._read_err, args=(self.proc, self.said), daemon=True)
        self.err.start()
        threading.Thread(target=self._read, args=(self.proc, self.lines), daemon=True).start()
        try:
            self._rpc("initialize", {"protocolVersion": PROTOCOL, "capabilities": {},
                                     "clientInfo": {"name": "amux-craft-proxy", "version": "1"}})
            self._rpc("notifications/initialized", notify=True)
        except Exception:
            # A server that refused the handshake must not be reused uninitialised.
            self._kill("start_failed")
            raise
        log("tools_app_started", app=self.tid, pid=self.proc.pid, roots=[self.only] if self.only else roots())

    def call(self, method, params):
        with self.lock:
            if self.proc is None or self.proc.poll() is not None:
                self._start()
            self.last = time.time()
            try:
                return self._rpc(method, params)
            finally:
                self.last = time.time()

    def stop(self, why):
        """Stop the app unless a call is running in it now (that call ends by
        its own deadline), so the reaper never waits on a busy app."""
        if not self.lock.acquire(blocking=False):
            return
        try:
            self._kill(why)
        finally:
            self.lock.release()


def every_root(tid):
    """Every folder this worker's session of the app may use, its own first."""
    out = list(roots())
    for r in [craft_dir(tid)] + library_roots():
        if r not in out:
            out.append(r)
    return out


def paths_in(value):
    """The absolute paths anywhere in a tool's arguments."""
    if isinstance(value, str):
        return [value] if os.path.isabs(value) else []
    if isinstance(value, dict):
        value = list(value.values())
    return [p for v in value for p in paths_in(v)] if isinstance(value, list) else []


def root_of(path, rs):
    """The deepest of `rs` that holds `path`, or None."""
    real = os.path.realpath(path)
    held = [r for r in rs if real == r or real.startswith(r.rstrip(os.sep) + os.sep)]
    return max(held, key=len) if held else None


class FolderApp:
    """An app whose build takes one folder: one session per folder, each keeping
    its own open documents. A call that names a file which exists uses that
    file's folder; any other call stays where the last one went. A document can
    be saved only in the folder it was opened in, and a refusal says so."""

    def __init__(self, tid, binary):
        self.tid, self.binary, self.by_root, self.at = tid, binary, {}, None

    def call(self, method, params):
        rs = every_root(self.tid)
        named = paths_in((params or {}).get("arguments"))
        opening = [r for r in (root_of(p, rs) for p in named if os.path.isfile(p)) if r]
        with APPS_LOCK:
            here = self.at if self.at in rs else None
            # A save over a file elsewhere must not leave the open document.
            tool = (params or {}).get("name") or ""
            if opening and not (here and SAVES.search(tool)):
                here = opening[0]
            elif not here:
                here = next((r for r in (root_of(p, rs) for p in named) if r), rs[0])
            self.at = here
            if here == craft_dir(self.tid):
                os.makedirs(here, exist_ok=True)
            one = self.by_root.setdefault(here, App(self.tid, self.binary, here))
        res = one.call(method, params)
        outside = [p for p in named if root_of(p, [here]) is None]
        if outside and isinstance(res, dict) and res.get("isError"):
            log("tools_one_folder_refused", app=self.tid, folder=here, named=outside[:3])
            res = dict(res, content=list(res.get("content") or []) + [{"type": "text", "text":
                       f"{self.tid} works in one folder per document, and this one is in {here}. Save it there, "
                       f"then copy the file to {os.path.dirname(outside[0])}."}])
        return res

    def sessions(self):
        return list(self.by_root.values())

    def stop(self, why):
        for a in self.sessions():
            a.stop(why)


SAVES = re.compile(r"save|export|extract|render|screenshot", re.I)
APPS = {}
APPS_LOCK = threading.Lock()
INSTALL_LOCK = threading.Lock()
INSTALL_TRIED = {}  # app id -> (time of the attempt, why it failed)


def registry_tools():
    """Apps in the registry copy the last sync installed that have a CLI."""
    try:
        r = json.load(open(os.path.join(AMUX_HOME, "tools", "lib", "registry.json")))
    except (OSError, ValueError):
        return set()
    return {tid for tid, t in r.get("tools", {}).items()
            if t.get("enabled", True) is not False and "cli" in t.get("kinds", ("cli", "web"))}


def why_not_installed(tid, stderr_tail):
    """The installer's own reason, from state.json, else its last log line."""
    try:
        st = (json.load(open(STATE)).get("tools") or {}).get(tid) or {}
    except (OSError, ValueError):
        st = {}
    for key in ("cli_unsupported", "cli_error", "cli_pending", "error"):
        if st.get(key):
            return f"{key.replace('_', ' ')}: {st[key] if not isinstance(st[key], list) else ', '.join(st[key])}"
    if "tools_sync_busy" in stderr_tail:
        return "another sync is running; try again in a few minutes"
    return stderr_tail[-300:] or "the installer finished without installing it"


def install_on_demand(tid):
    """Install one app the first time a worker asks for it (MSG-161459: apps
    install on first use). Runs this machine's installer for that app alone,
    bounded by AMUX_TOOLS_INSTALL_TIMEOUT_S. Returns None when it is installed,
    else the reason, which the caller passes to the worker."""
    with INSTALL_LOCK:
        if tid in installed():
            return None
        tried = INSTALL_TRIED.get(tid)
        if tried and time.time() - tried[0] < INSTALL_RETRY_S:
            return tried[1]
        script = os.path.join(HERE, "sync.py")
        if not os.path.exists(script):
            return "no installer beside the proxy (sync.py)"
        env = dict(os.environ, AMUX_TOOLS_APPS=tid, AMUX_SESSION=os.environ.get("AMUX_SESSION") or "tools-proxy",
                   PATH=os.path.expanduser("~/.local/bin") + os.pathsep + os.environ.get("PATH", ""))
        t0 = time.time()
        log("tools_install_on_demand_started", app=tid)
        try:
            r = subprocess.run([sys.executable, script, "--only", tid], env=env, stdin=subprocess.DEVNULL,
                               stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True, timeout=INSTALL_TIMEOUT_S)
            tail = (r.stderr or "").strip().splitlines()
            tail = tail[-1] if tail else ""
        except subprocess.TimeoutExpired:
            tail = f"the install took longer than {INSTALL_TIMEOUT_S}s and was stopped"
        except OSError as e:
            tail = f"the installer could not start: {e}"
        if tid in installed():
            INSTALL_TRIED.pop(tid, None)
            log("tools_install_on_demand", app=tid, ok=True, ms=int((time.time() - t0) * 1000), measured=True)
            return None
        why = why_not_installed(tid, tail)
        INSTALL_TRIED[tid] = (time.time(), why)
        log("tools_install_on_demand", app=tid, ok=False, why=why[:300], ms=int((time.time() - t0) * 1000), measured=True)
        return why


def chosen():
    """The apps this machine opted into in the Craft tab's Apps view, or None
    on a machine that never chose (it keeps installing on first use)."""
    try:
        d = json.load(open(os.path.join(AMUX_HOME, "tools", "chosen.json")))
    except (OSError, ValueError):
        return None
    return set(d.get("apps") or []) if isinstance(d, dict) else None


def app(tid):
    inst = installed()
    picked = chosen()
    if tid not in inst and tid in registry_tools() and picked is not None and tid not in picked:
        # Every app is opt-in (owner, 2026-12-23): a worker cannot install one.
        log("tools_install_not_chosen", app=tid, measured=True)
        raise LookupError(f"{tid!r} is not installed on this machine. Apps are opt-in: the owner installs it "
                          f"in amux's Craft tab, under Apps. Installed: {', '.join(sorted(inst)) or 'none yet'}")
    if tid not in inst and tid in registry_tools():
        why = install_on_demand(tid)
        inst = installed()
        if tid not in inst:
            raise LookupError(f"{tid!r} is not installed on this machine and installing it now failed ({why}). "
                              f"craft_apps lists what is installed: {', '.join(sorted(inst)) or 'none yet'}")
    if tid not in inst:
        raise LookupError(f"{tid!r} is not installed; craft_apps lists what is: {', '.join(sorted(inst)) or 'none yet'}")
    with APPS_LOCK:
        a = APPS.get(tid)
        path = inst[tid]["cli"]["path"]
        if a is None or a.binary != path:
            a = APPS[tid] = App(tid, path)
        return a


def ask(tid, method, params):
    """Call the app. One that refuses a second folder is switched to one
    session per folder, found by trying rather than kept in a list, so a build
    that changes its mind either way needs no edit here."""
    a = app(tid)
    try:
        return a.call(method, params)
    except RuntimeError as e:
        if isinstance(a, FolderApp) or not ONE_FOLDER.search(str(e)):
            raise
        log("tools_app_one_folder", app=tid, said=str(e)[:200])
        with APPS_LOCK:
            if APPS.get(tid) is a:
                APPS[tid] = FolderApp(tid, a.binary)
            a = APPS[tid]
        return a.call(method, params)


def reaper():
    while True:
        time.sleep(60)
        for a in [x for v in list(APPS.values()) for x in (v.sessions() if isinstance(v, FolderApp) else [v])]:
            if a.proc and time.time() - a.last > IDLE_S:
                a.stop("idle")


TOOLS = [
    {"name": "craft_apps",
     "description": "The outside design, document, image, audio and video apps installed on this machine "
                    "(FigCraft, VectorCraft, DeckCraft, WordCraft, PdfCraft, FilmCraft, AniCraft, ...): each one's id, what to "
                    "use it for (`use_for`), which app does a similar job better (`instead`), what it writes (`saves`), "
                    "what does not work yet (`limits`), the file extensions it opens, its version, its shared `folder`, and the `library` "
                    "folders (your repo's `assets/` first). Each runs headless on files in your own folder, its shared folder and the library, and "
                    "can open, edit and create files in all of them. Save work meant for the owner in the shared "
                    "folder: the owner sees it in the amux Craft tab and opens it in the app there.",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "craft_tools",
     "description": "One app's tools (names and a line each). Pass `tool` for that tool's full description and "
                    "input schema. Every app has list_commands, run_command, batch and agent_folders, and tools to "
                    "open, save, export and render or screenshot its document; their names differ per app "
                    "(FigCraft open_file/save_file, DeckCraft open_presentation/save_presentation/render_slide), "
                    "so read the list first.",
     "inputSchema": {"type": "object", "properties": {
         "app": {"type": "string", "description": "An id from craft_apps, e.g. figcraft"},
         "tool": {"type": "string", "description": "One tool's name, for its full schema"}},
         "required": ["app"]}},
    {"name": "craft_call",
     "description": "Call one of an app's tools. The app keeps its open documents between calls, so open_file, "
                    "edit, then save_file. Paths must be inside your folder, your scratch folder, the app's shared folder "
                    "or a `library` folder from craft_apps; some apps save a document only in the folder it was opened in, and say so. Its answer, "
                    "images included, is returned as the app gave it. An app idle for 30 minutes is stopped and "
                    "loses unsaved changes: save before a long pause.",
     "inputSchema": {"type": "object", "properties": {
         "app": {"type": "string"}, "tool": {"type": "string"},
         "arguments": {"type": "object", "description": "The tool's arguments"}},
         "required": ["app", "tool"]}},
]


def text(s, error=False):
    return {"content": [{"type": "text", "text": s}], "isError": error}


def handle_call(name, args):
    t0 = time.time()
    tid = args.get("app", "")
    try:
        if name == "craft_apps":
            inst = installed()
            guide = guidance()
            out = [{"id": k, "label": v.get("label"), "group": v.get("group"), **guide.get(k, {}),
                    "opens": (v.get("native") or []) + (v.get("also") or []),
                    "version": (v.get("cli") or {}).get("tag"), "tools": (v.get("cli") or {}).get("mcp_tools"),
                    "folder": craft_dir(k), "library": library_roots()}
                   for k, v in sorted(inst.items())]
            picked = chosen()
            more = sorted((registry_tools() if picked is None else registry_tools() & picked) - set(inst))
            others = sorted(registry_tools() - set(inst) - set(more))
            say = lambda ids: "; ".join(k + (f" ({guide[k]['use_for'].rstrip('.')})" if guide.get(k, {}).get("use_for") else "") for k in ids)
            note = (f"\nNot installed yet, installed on the first craft_tools or craft_call: {say(more)}"
                    if more else "" if out else " None installed yet.")
            if others:
                note += f"\nNot chosen on this machine (the owner installs these in the Craft tab, under Apps): {say(others)}"
            return text(json.dumps(out, indent=1) + note)
        if name == "craft_tools":
            res = ask(tid, "tools/list", {})
            tools = res.get("tools", [])
            if args.get("tool"):
                one = [t for t in tools if t.get("name") == args["tool"]]
                if not one:
                    return text(f"{tid} has no tool {args['tool']!r}", True)
                return text(json.dumps(one[0], indent=1))
            brief = [{"name": t["name"], "about": (t.get("description") or "").split(". ")[0][:200]} for t in tools]
            return text(json.dumps(brief, indent=1))
        if name == "craft_call":
            res = ask(tid, "tools/call", {"name": args["tool"], "arguments": args.get("arguments") or {}})
            log("tools_call", app=tid, tool=args["tool"], ok=not res.get("isError"), ms=int((time.time() - t0) * 1000))
            return res
        return text(f"unknown tool {name}", True)
    except Exception as e:
        log("tools_call_failed", app=tid, tool=args.get("tool") or name, error=str(e)[:300])
        return text(f"{name} failed: {e}", True)


def dispatch(m):
    method, mid = m.get("method"), m.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": (m.get("params") or {}).get("protocolVersion", PROTOCOL),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "amux-craft", "version": "1"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": TOOLS}})
    elif method == "tools/call":
        p = m.get("params") or {}
        send({"jsonrpc": "2.0", "id": mid, "result": handle_call(p.get("name"), p.get("arguments") or {})})
    elif method == "ping":
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": f"method not found: {method}"}})


def main():
    threading.Thread(target=reaper, daemon=True).start()
    running = []
    for line in sys.stdin:
        try:
            m = json.loads(line)
        except ValueError:
            continue
        t = threading.Thread(target=dispatch, args=(m,), daemon=True)
        t.start()
        running = [x for x in running if x.is_alive()] + [t]
    # The client closed its side: let calls already started answer (each is
    # bounded by its own deadline), then stop the apps.
    for t in running:
        t.join(CALL_TIMEOUT_S)
    for a in list(APPS.values()):
        a.stop("client_closed")


if __name__ == "__main__":
    main()
