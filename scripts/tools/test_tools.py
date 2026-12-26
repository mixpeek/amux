#!/usr/bin/env python3
"""Tests for the outside-apps plumbing (docs/design/external-tools.md): the
build plan, the installer's check-then-switch, and the worker MCP proxy, against
a fake app CLI that speaks MCP. No network."""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

FAKE_CLI = r'''#!/usr/bin/env python3
import json, sys
if "--version" in sys.argv:
    print("fakecraft-cli 1.2.3"); sys.exit(0)
BROKEN = False
INIT_FAIL = False
ONE_FOLDER = False
if ONE_FOLDER and sys.argv.count("--automation-read-root") > 1:
    print("error: the argument '--automation-read-root <DIR>' cannot be used multiple times", file=sys.stderr); sys.exit(2)
if BROKEN:
    sys.exit(3)
args = sys.argv[1:]
roots = [args[i + 1] for i, a in enumerate(args) if a in ("--automation-read-root", "--automation-write-root")]
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    if m["method"] == "initialize" and INIT_FAIL:
        print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "error": {"code": -32602, "message": "unsupported protocol"}}), flush=True)
        continue
    if m["method"] == "tools/call" and m["params"]["name"] == "hang":
        continue
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake"}}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "open_file", "description": "Open a file. More words.", "inputSchema": {"type": "object"}},
                       {"name": "echo", "description": "Echo back", "inputSchema": {"type": "object"}}]}
    elif m["method"] == "tools/call":
        r = {"content": [{"type": "text", "text": json.dumps({"args": m["params"], "roots": roots})}]}
        if ONE_FOLDER and any(isinstance(v, str) and v.startswith("/") and not v.startswith(roots[0] + "/") for v in m["params"]["arguments"].values()):
            r = {"content": [{"type": "text", "text": "outside the agent's folder"}], "isError": True}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
'''


class WebUnpack(unittest.TestCase):
    """An app's site zip becomes one folder with index.html at its top,
    whether the app zips a folder (most) or the site itself (AniCraft)."""

    def unpack(self, names, zips=("x-web-1.zip",)):
        from amux_tools import web_unpack
        d = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, d)
        for name in zips:
            with zipfile.ZipFile(os.path.join(d, name), "w") as z:
                for n in names:
                    z.writestr(n, n)
        web_unpack(d, os.path.join(d, "web"))
        return sorted(os.listdir(os.path.join(d, "web")))

    def test_a_folder_and_a_flat_site_unpack_alike(self):
        self.assertEqual(self.unpack(["app-web-1/index.html", "app-web-1/a.wasm"]), ["a.wasm", "index.html"])
        self.assertEqual(self.unpack(["index.html", "anicraft_bg.wasm", "guide/index.html"]),
                         ["anicraft_bg.wasm", "guide", "index.html"])

    def test_any_other_layout_is_refused_by_name(self):
        for names, zips in ((["a/x.js"], ("x-web-1.zip",)), (["a/index.html", "b/x"], ("x-web-1.zip",)),
                            (["index.html"], ("x-web-1.zip", "x-web-2.zip"))):
            with self.assertRaises(LookupError):
                self.unpack(names, zips)


class WebInputs(unittest.TestCase):
    """Each app's browser build uses the Trunk and fonts its own release uses."""
    REF = "b076417b5880bd4154bd22f00695b1d28c6bea83"

    def test_reads_what_the_apps_release_declares(self):
        from amux_tools import TRUNK_SHA256, web_inputs
        film = web_inputs(f"    with:\n      craft-fonts-ref: {self.REF}\n      web-craft-fonts: true\n")
        self.assertEqual((film["trunk_version"], film["fonts_ref"]), ("0.21.14", self.REF))
        # PhotoCraft: fonts for its desktop builds only, and the default Trunk.
        photo = web_inputs(f"      craft-fonts-ref: {self.REF}\n")
        self.assertEqual((photo["trunk_version"], photo["fonts_ref"]), ("0.21.14", ""))
        material = web_inputs('      trunk-version: "0.22.2" # release WASM compression\n')
        self.assertEqual(material["trunk_version"], "0.22.2")
        self.assertEqual(material["trunk_sha256"], TRUNK_SHA256["0.22.2"])

    def test_an_unknown_trunk_or_fonts_branch_is_refused_by_name(self):
        from amux_tools import web_inputs
        with self.assertRaisesRegex(LookupError, "0.99.0"):
            web_inputs("trunk-version: 0.99.0\n")
        with self.assertRaisesRegex(LookupError, "not a commit: main"):
            web_inputs("craft-fonts-ref: main\nweb-craft-fonts: true\n")


class Plan(unittest.TestCase):
    def setUp(self):
        import amux_tools
        self.at = amux_tools
        self.tools = amux_tools.load_registry()

    def fake_get(self, path):
        if "/releases" in path:
            if "photocraft" in path:
                raise OSError("unreachable")
            return [{"tag_name": "v1.0.0", "published_at": "2026-12-01T00:00:00Z"},
                    {"tag_name": "v1.1.0-nightly.1", "published_at": "2026-12-10T00:00:00Z", "prerelease": True},
                    {"tag_name": "v9-draft", "published_at": "2026-12-12T00:00:00Z", "draft": True}]
        if "/commits/" in path:
            return {"sha": ("a" if "nightly" in path else "b") * 40}
        raise AssertionError(path)

    def test_registry_names_every_tool_with_a_cli_and_extensions(self):
        self.assertGreaterEqual(len(self.tools), 16)
        for tid, t in self.tools.items():
            if t["source"] == "download":
                # A vendor's own release (Blender): amux builds nothing, and the
                # Craft tab and Files never host it.
                self.assertEqual((t["kinds"], t["files"], t["native"]), (["app"], False, []), tid)
                self.assertTrue(t["download"]["assets"] and t["download"]["sha256"], tid)
                continue
            self.assertEqual(t["cli_bin"], tid + "-cli")
            # A file editor names its extensions; a worker-only tool (files: false) has none.
            self.assertEqual(bool(t["native"]), t["files"], tid)
            self.assertTrue(all(e.startswith(".") for e in t["native"] + t["also"]), tid)
            self.assertTrue(t["kinds"] and set(t["kinds"]) <= {"cli", "web"}, tid)
            # Folder-confined unless the registry says otherwise (an app whose CLI
            # takes no folder options must not be handed them).
            self.assertEqual("{read}" in t["mcp"], t["confined"], tid)

    def test_each_app_owns_the_format_its_own_save_writes(self):
        """What each app's CLI and packaging name as its document (checked by
        saving one, 2026-12-24). Five were missing, so a file a worker had just
        saved opened in no app."""
        for tid, ext in {"anicraft": ".anicraft", "deckcraft": ".deckcraft", "designcraft": ".designcraft",
                         "effectcraft": ".ecproj", "figcraft": ".figcraft", "filmcraft": ".fcproj",
                         "loopcraft": ".loopproj", "materialcraft": ".mcraft", "photocraft": ".pcraft",
                         "soundcraft": ".scraft", "texturecraft": ".tcraft", "vectorcraft": ".vectorcraft"}.items():
            self.assertIn(ext, self.tools[tid]["native"], tid)
        owner = {}
        for tid, t in self.tools.items():
            for e in t["native"]:
                self.assertEqual(owner.setdefault(e, tid), tid, f"two apps own {e}")

    def test_every_app_says_what_it_is_for_and_the_guide_is_current(self):
        ids = set(self.tools)
        for tid, t in self.tools.items():
            for k in ("about", "use_for", "instead", "saves"):
                self.assertTrue(t[k], f"{tid} has no {k}")
            self.assertIn(t["group"], dict(self.at.GROUPS), tid)
            # An app named as the better choice is one amux has, and not itself.
            named = {w for w in re.findall(r"[a-z]+craft|blender", t["instead"])}
            self.assertTrue(named <= ids - {tid}, f"{tid} points to {named - (ids - {tid})}")
        with open(os.path.join(HERE, "..", "..", "docs", "craft-apps.md")) as f:
            self.assertEqual(f.read(), self.at.guide_md(self.tools), "run scripts/tools/amux_tools.py guide")

    def test_newest_release_wins_nightly_included_drafts_skipped(self):
        up = self.at.newest(self.tools["figcraft"], self.fake_get)
        self.assertEqual(up["tag"], "v1.1.0-nightly.1")
        self.assertEqual(up["sha"], "a" * 40)

    def test_every_built_app_is_pinned_and_a_new_release_changes_nothing(self):
        """An app's page can act as the signed-in person, so an upstream release
        must not reach a machine by itself (mixpeek-security, 2026-12-25)."""
        def no_network(path):
            raise AssertionError(f"the commit was looked up upstream: {path}")
        for tid, t in self.tools.items():
            if t["source"] == "build":
                self.assertRegex((t["pin"] or {}).get("sha", ""), r"^[0-9a-f]{40}$", tid)
                self.assertEqual(self.at.resolve(t, no_network)["sha"], t["pin"]["sha"])
        for bad in (None, {}, {"sha": "main"}, {"sha": "a" * 12}):
            with self.assertRaises(LookupError):
                self.at.resolve(dict(self.tools["figcraft"], pin=bad), no_network)
        rows = {r["id"]: r for r in self.at.behind(self.tools, self.fake_get)}
        fig = self.tools["figcraft"]
        self.assertEqual(rows["figcraft"]["verdict"], "tool_pin_behind")
        self.assertEqual(rows["figcraft"]["read"],
                         f"https://github.com/{fig['repo']}/compare/{fig['pin']['sha']}...{'a' * 40}")
        self.assertEqual(rows["photocraft"]["verdict"], "tool_newest_failed")
        self.assertNotIn("blender", rows)

    def test_resolve_prints_every_built_app_and_names_one_without_a_pin(self):
        import contextlib
        import io
        def run(*names):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                rc = self.at.main(["resolve", *names])
            return rc, [json.loads(l) for l in out.getvalue().splitlines()]
        rc, rows = run()
        self.assertEqual((rc, [r["id"] for r in rows]), (0, sorted(t for t in self.tools if t != "blender")))
        rc, rows = run("blender", "figcraft")
        self.assertEqual((rc, rows[0]["verdict"], rows[1]["sha"]), (1, "tool_resolve_failed", self.tools["figcraft"]["pin"]["sha"]))

    def test_only_unbuilt_kinds_are_planned_and_one_unpinned_app_does_not_stop_the_rest(self):
        # Pinned here to a known commit; PhotoCraft has lost its pin.
        self.tools = {k: dict(t, pin=None if k == "photocraft" else {"sha": "a" * 40, "tag": "v1"}) for k, t in self.tools.items()}
        built = {self.at.artifact_names("figcraft", "a" * 40, "macos-aarch64")["cli"]}
        rows, report = self.at.plan(self.tools, lambda n: n in built, get=self.fake_get)
        fig = {r["artifact"]: r for r in rows if r["id"] == "figcraft"}
        # The Mac's CLI is built; Linux's CLI and the browser build are not.
        self.assertEqual(sorted(fig), ["tool-figcraft-aaaaaaaaaaaa-cli-linux-aarch64",
                                       "tool-figcraft-aaaaaaaaaaaa-cli-linux-x86_64", "tool-figcraft-aaaaaaaaaaaa-web"])
        linux = fig["tool-figcraft-aaaaaaaaaaaa-cli-linux-x86_64"]
        # glibc 2.35: one Linux build for Ubuntu 22.04 and later and Debian 12.
        self.assertEqual((linux["kind"], linux["target"], linux["runs_on"]), ("cli", "linux-x86_64", "ubuntu-22.04"))
        arm = fig["tool-figcraft-aaaaaaaaaaaa-cli-linux-aarch64"]
        self.assertEqual((arm["runs_on"], arm["packages"]), ("ubuntu-22.04-arm", linux["packages"]))
        self.assertIn("libasound2-dev", linux["packages"])
        self.assertEqual(fig["tool-figcraft-aaaaaaaaaaaa-web"]["packages"], "")
        verdicts = {r["id"]: r["verdict"] for r in report}
        self.assertEqual(verdicts["photocraft"], "tool_resolve_failed")
        self.assertEqual(verdicts["figcraft"], "tool_build_needed")
        everything = {self.at.artifact_names(t, "a" * 40, tg)[k] for t in self.tools
                      for tg in self.at.CLI_TARGETS for k in ("cli", "web")}
        rows, report = self.at.plan(self.tools, lambda n: n in everything, get=self.fake_get)
        self.assertEqual(rows, [])
        self.assertTrue(all(r["verdict"] in ("tool_build_current", "tool_resolve_failed") for r in report))
        # A cli-only tool is never planned a browser build, even when forced.
        rows, _ = self.at.plan(self.tools, lambda n: False, force=True, get=self.fake_get)
        self.assertEqual([(r["kind"], r["target"]) for r in rows if r["id"] == "craft-anything"],
                         [("cli", "macos-aarch64"), ("cli", "linux-x86_64"), ("cli", "linux-aarch64")])

    def test_each_machine_fetches_the_cli_built_for_it(self):
        ht = self.at.host_target
        self.assertEqual(ht("Darwin", "arm64"), "macos-aarch64")
        self.assertEqual(ht("Linux", "x86_64"), "linux-x86_64")
        self.assertEqual(ht("Linux", "AMD64"), "linux-x86_64")
        self.assertEqual(ht("Linux", "aarch64"), "linux-aarch64")
        self.assertEqual(ht("Linux", "arm64"), "linux-aarch64")
        self.assertIsNone(ht("Linux", "armv7l"))
        self.assertIsNone(ht("Darwin", "x86_64", mac_arm64=False))
        # Apple Silicon under Rosetta reports x86_64 and still runs the arm64 CLI.
        self.assertEqual(ht("Darwin", "x86_64", mac_arm64=True), "macos-aarch64")
        self.assertEqual(ht("Linux", "x86_64", mac_arm64=True), "linux-x86_64")
        names = self.at.artifact_names("figcraft", "a" * 40, ht("Linux", "x86_64"))
        self.assertEqual(names["cli"], "tool-figcraft-aaaaaaaaaaaa-cli-linux-x86_64")
        self.assertIsNone(self.at.artifact_names("figcraft", "a" * 40, None)["cli"])


class Install(unittest.TestCase):
    def setUp(self):
        self.home = tempfile.mkdtemp()
        os.environ["AMUX_HOME"] = self.home
        import importlib
        import sync
        self.sync = importlib.reload(sync)
        self.tool = dict(self.sync.at.load_registry()["figcraft"], cli_bin="figcraft-cli")

    def tearDown(self):
        shutil.rmtree(self.home, ignore_errors=True)

    def test_a_progress_step_that_cannot_be_written_is_logged_once_and_the_install_goes_on(self):
        # Vision review of 4f5d00ad9: a failed step write left nothing in tools-sync.log.
        s = self.sync
        s.progress_app("figcraft")
        os.makedirs(os.path.dirname(s.progress_file("figcraft")), exist_ok=True)
        os.chmod(os.path.dirname(s.progress_file("figcraft")), 0o500)
        try:
            s.progress("download")
            s.progress("unpack")
        finally:
            os.chmod(os.path.dirname(s.progress_file("figcraft")), 0o700)
        lines = [json.loads(l) for l in open(s.LOG)] if os.path.exists(s.LOG) else []
        hits = [l for l in lines if l.get("verdict") == "tool_progress_not_written"]
        self.assertEqual(len(hits), 1, lines)
        self.assertEqual((hits[0]["tool"], hits[0]["step"]), ("figcraft", "download"))

    def artifact(self, sha, broken=False, describe=None):
        d = tempfile.mkdtemp(dir=self.home)
        z = os.path.join(d, "a.zip")
        with zipfile.ZipFile(z, "w") as zf:
            zf.writestr("bin/figcraft-cli", FAKE_CLI.replace("BROKEN = False", "BROKEN = True") if broken else FAKE_CLI)
            zf.writestr("tool.json", json.dumps({"id": "figcraft", "sha": describe or sha, "kind": "cli"}))
        return z

    def install(self, sha, **kw):
        z = self.artifact(sha, **kw)
        self.sync.download_artifact = lambda art, dest, tok: shutil.copy(z, dest)
        return self.sync.install_kind(self.tool, "cli", {"sha": sha, "tag": "t-" + sha[:4]}, {}, "tok")

    def current(self):
        return os.readlink(os.path.join(self.home, "tools", "figcraft", "cli", "current"))

    def test_a_checked_build_is_switched_in_and_answers_mcp(self):
        e = self.install("1" * 40)
        self.assertEqual(self.current(), "1" * 12)
        self.assertEqual(e["mcp_tools"], 2)
        self.assertIn("fakecraft-cli 1.2.3", e["version"])
        self.assertTrue(os.access(e["path"], os.X_OK))

    def test_a_broken_or_mislabelled_build_never_replaces_the_working_one(self):
        self.install("1" * 40)
        with self.assertRaises(Exception):
            self.install("2" * 40, broken=True)
        self.assertEqual(self.current(), "1" * 12)
        with self.assertRaisesRegex(RuntimeError, "describes"):
            self.install("3" * 40, describe="9" * 40)
        self.assertEqual(self.current(), "1" * 12)

    def install_web(self, sha, files):
        d = tempfile.mkdtemp(dir=self.home)
        z = os.path.join(d, "w.zip")
        with zipfile.ZipFile(z, "w") as zf:
            for name in files:
                zf.writestr("web/" + name, "x")
            zf.writestr("tool.json", json.dumps({"id": "figcraft", "sha": sha, "kind": "web"}))
        self.sync.download_artifact = lambda art, dest, tok: shutil.copy(z, dest)
        return self.sync.install_kind(self.tool, "web", {"sha": sha, "tag": "t"}, {}, "tok")

    def test_a_browser_build_needs_a_page_and_a_module_named_wasm_or_wasm_bin(self):
        self.install_web("a" * 40, ["index.html", "app_bg.wasm"])
        # figcraft 0.21 ships its module as .wasm.bin; its loader wraps the bytes itself.
        self.install_web("b" * 40, ["index.html", "app_bg.wasm.bin", "app.js"])
        web = os.path.join(self.home, "tools", "figcraft", "web")
        self.assertEqual(os.readlink(os.path.join(web, "current")), "b" * 12)
        with self.assertRaisesRegex(RuntimeError, "no index.html or .wasm"):
            self.install_web("c" * 40, ["index.html", "app.js"])
        with self.assertRaisesRegex(RuntimeError, "no index.html or .wasm"):
            self.install_web("d" * 40, ["app_bg.wasm"])
        self.assertEqual(os.readlink(os.path.join(web, "current")), "b" * 12, "a refused build never replaces the working one")

    def sync_figcraft(self, target):
        """One dry-run sync of figcraft on a machine of `target`; the artifact names it asked for."""
        from unittest import mock
        asked = []
        with mock.patch.object(self.sync, "token", lambda: "tok"), \
                mock.patch.object(self.sync.at, "host_target", lambda: target), \
                mock.patch.object(self.sync.at, "resolve", lambda tool, get: {"sha": "a" * 40, "tag": "v1"}), \
                mock.patch.object(self.sync, "find_artifact", lambda name, get: asked.append(name)):
            self.sync.main(["--only", "figcraft", "--dry-run"])
        with open(os.path.join(self.home, "tools", "state.json")) as f:
            return asked, json.load(f)["tools"]["figcraft"]

    def test_a_machine_with_no_cli_build_says_so_instead_of_fetching_another_machines(self):
        # 2026-12-21: this Linux box fetched the Mac's CLI and every app failed
        # with "Exec format error".
        asked, st = self.sync_figcraft("linux-x86_64")
        self.assertEqual(asked, ["tool-figcraft-aaaaaaaaaaaa-cli-linux-x86_64", "tool-figcraft-aaaaaaaaaaaa-web"])
        self.assertNotIn("cli_unsupported", st)
        asked, st = self.sync_figcraft(None)
        self.assertEqual(asked, ["tool-figcraft-aaaaaaaaaaaa-web"])
        self.assertIn("no CLI is built for", st["cli_unsupported"])
        with open(os.path.join(self.home, "logs", "tools-sync.log")) as f:
            self.assertIn('"verdict": "tool_cli_unsupported"', f.read())

    def test_a_cli_only_tool_with_no_build_for_this_machine_is_not_called_current(self):
        from unittest import mock
        tool = dict(self.sync.at.load_registry()["craft-anything"])
        with mock.patch.object(self.sync, "token", lambda: "tok"), \
                mock.patch.object(self.sync.at, "host_target", lambda: None), \
                mock.patch.object(self.sync.at, "resolve", lambda t, get: {"sha": "a" * 40, "tag": "v1"}), \
                mock.patch.object(self.sync, "find_artifact", lambda name, get: None):
            self.sync.main(["--only", "craft-anything", "--dry-run"])
        with open(os.path.join(self.home, "tools", "state.json")) as f:
            self.assertEqual(json.load(f)["tools"]["craft-anything"]["verdict"], "tool_unsupported")
        self.assertEqual(tool["kinds"], ["cli"])

    def test_a_box_with_no_github_token_installs_from_the_public_release(self):
        # Before 2026-12-21 a box with no token stopped at tools_sync_unmeasured,
        # so no customer Linux box ever got an app.
        from unittest import mock
        asked = []
        with mock.patch.object(self.sync, "token", lambda: None), \
                mock.patch.object(self.sync.at, "host_target", lambda: "linux-aarch64"), \
                mock.patch.object(self.sync.at, "resolve", lambda tool, get: {"sha": "a" * 40, "tag": "v1"}), \
                mock.patch.object(self.sync, "find_artifact", lambda name, get: self.fail("artifacts need a token")), \
                mock.patch.object(self.sync, "release_asset", lambda name: asked.append(name)):
            self.sync.main(["--only", "figcraft", "--dry-run"])
        self.assertEqual(asked, ["tool-figcraft-aaaaaaaaaaaa-cli-linux-aarch64", "tool-figcraft-aaaaaaaaaaaa-web"])
        with open(os.path.join(self.home, "tools", "state.json")) as f:
            self.assertTrue(json.load(f)["measured"])
        with open(os.path.join(self.home, "logs", "tools-sync.log")) as f:
            log = f.read()
        self.assertIn('"verdict": "tools_sync_tokenless"', log)
        self.assertNotIn("tools_sync_unmeasured", log)

    def test_a_machine_can_pick_its_apps_by_env(self):
        from unittest import mock
        asked = []
        with mock.patch.dict(os.environ, {"AMUX_TOOLS_APPS": " figcraft ,"}), \
                mock.patch.object(self.sync, "token", lambda: "tok"), \
                mock.patch.object(self.sync.at, "host_target", lambda: "linux-x86_64"), \
                mock.patch.object(self.sync.at, "resolve", lambda tool, get: asked.append(tool["id"]) or {"sha": "a" * 40, "tag": "v1"}), \
                mock.patch.object(self.sync, "find_artifact", lambda name, get: None), \
                mock.patch.object(self.sync, "release_asset", lambda name: None):
            self.sync.main(["--dry-run"])
        self.assertEqual(asked, ["figcraft"])

    def test_a_second_sync_while_one_runs_steps_aside(self):
        import fcntl
        os.makedirs(os.path.join(self.home, "tools"), exist_ok=True)
        with open(os.path.join(self.home, "tools", ".sync.lock"), "w") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            self.assertEqual(self.sync.main(["--dry-run"]), 0)
        with open(os.path.join(self.home, "logs", "tools-sync.log")) as f:
            self.assertIn('"verdict": "tools_sync_busy"', f.read())

    def test_workers_get_the_craft_server_only_once_a_cli_passed_its_check(self):
        from unittest import mock
        calls = []

        def sync_with(cli_state):
            st_file = os.path.join(self.home, "tools", "state.json")
            os.makedirs(os.path.dirname(st_file), exist_ok=True)
            with open(st_file, "w") as f:
                json.dump({"tools": {"figcraft": {"cli": cli_state} if cli_state else {}}}, f)
            with mock.patch.object(self.sync, "token", lambda: "tok"), \
                    mock.patch.object(self.sync.at, "host_target", lambda: "linux-x86_64"), \
                    mock.patch.object(self.sync.at, "resolve", lambda tool, get: {"sha": "a" * 40, "tag": "v1"}), \
                    mock.patch.object(self.sync, "find_build", lambda name, get, tok: None), \
                    mock.patch.object(self.sync, "install_lib", lambda: None), \
                    mock.patch.object(self.sync, "register_mcp", lambda st: calls.append(1) or "tools_mcp_registered"):
                self.sync.main(["--only", "figcraft"])
        sync_with(None)
        self.assertEqual(calls, [])
        with open(os.path.join(self.home, "logs", "tools-sync.log")) as f:
            self.assertIn('"verdict": "tools_mcp_skipped_no_cli"', f.read())
        sync_with({"sha": "a" * 40, "mcp_tools": 2})
        self.assertEqual(calls, [1])

    def test_an_expired_artifact_falls_back_to_the_release_copy(self):
        from unittest import mock
        with mock.patch.object(self.sync, "find_artifact", lambda name, get: None), \
                mock.patch.object(self.sync, "release_asset", lambda name: {"release_url": "u/" + name}):
            self.assertEqual(self.sync.find_build("n", None, "tok"), {"release_url": "u/n"})
        with mock.patch.object(self.sync, "find_artifact", lambda name, get: {"archive_download_url": "a"}):
            self.assertEqual(self.sync.find_build("n", None, "tok"), {"archive_download_url": "a"})

    def test_a_release_copy_is_named_by_its_sha256_and_checked_against_it(self):
        import hashlib
        import urllib.error
        from unittest import mock
        digest = "f" * 64

        def fetch(url):
            if "missing" in url:
                raise urllib.error.HTTPError(url, 404, "Not Found", {}, None)
            return f"{digest}  x.zip\n"
        with mock.patch.object(self.sync, "fetch_text", fetch):
            self.assertIsNone(self.sync.release_asset("tool-missing"))
            a = self.sync.release_asset("tool-figcraft-aaaaaaaaaaaa-web")
        self.assertEqual(a["digest"], "sha256:" + digest)
        self.assertTrue(a["release_url"].endswith("/releases/download/tools-builds/tool-figcraft-aaaaaaaaaaaa-web.zip"))
        z = self.artifact("1" * 40)
        url = "file://" + z
        dest = os.path.join(self.home, "got.zip")
        with self.assertRaisesRegex(RuntimeError, "digest mismatch"):
            self.sync.download_artifact({"release_url": url, "digest": "sha256:" + digest}, dest, None)
        with self.assertRaisesRegex(RuntimeError, "without its sha256"):
            self.sync.download_artifact({"release_url": url}, dest, None)
        with open(z, "rb") as f:
            good = hashlib.sha256(f.read()).hexdigest()
        self.sync.download_artifact({"release_url": url, "digest": "sha256:" + good}, dest, None)
        self.assertTrue(zipfile.is_zipfile(dest))

    def test_a_linux_cli_missing_system_libraries_names_them_and_is_not_switched_in(self):
        from unittest import mock
        self.install("1" * 40)
        with mock.patch.object(self.sync.sys, "platform", "linux"), \
                mock.patch.object(self.sync, "missing_libs", lambda b: ["libxkbcommon.so.0"]):
            with self.assertRaises(self.sync.MissingLibs) as e:
                self.install("2" * 40)
        self.assertEqual(e.exception.libs, ["libxkbcommon.so.0"])
        self.assertIn("linux-runtime-deps.sh", str(e.exception))
        self.assertEqual(self.current(), "1" * 12)
        ldd = ("\tlinux-vdso.so.1 (0x00007ffd)\n\tlibxkbcommon.so.0 => not found\n"
               "\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x7f)\n\tlibEGL.so.1 => not found\n")
        run = lambda argv, **kw: subprocess.CompletedProcess(argv, 1, stdout=ldd, stderr="")  # noqa: E731
        self.assertEqual(self.sync.missing_libs("/x", run=run), ["libEGL.so.1", "libxkbcommon.so.0"])

    def test_the_runtime_library_list_covers_every_build_package(self):
        # Each -dev package the apps build against has its runtime half in the script.
        script = os.path.join(HERE, "linux-runtime-deps.sh")
        out = subprocess.run(["bash", script], capture_output=True, text=True,
                             env=dict(os.environ, AMUX_DEPS_DRY_RUN="1"), check=True).stdout
        runtime = set(out.split())
        runtime_of = {"libxkbcommon-dev": "libxkbcommon0", "libwayland-dev": "libwayland-client0",
                      "libx11-dev": "libx11-6", "libxcb1-dev": "libxcb1", "libxcursor-dev": "libxcursor1",
                      "libxrandr-dev": "libxrandr2", "libxi-dev": "libxi6", "libfontconfig1-dev": "libfontconfig1",
                      "libfreetype-dev": "libfreetype6", "libgl1-mesa-dev": "libgl1",
                      "libasound2-dev": "libasound2t64|libasound2"}
        build = set(self.sync.at.LINUX_BUILD_PACKAGES.split()) - {"pkg-config"}
        self.assertEqual(build, set(runtime_of), "a new build package needs its runtime half here and in the script")
        self.assertLessEqual(set(runtime_of.values()), runtime)

    def test_the_previous_build_is_kept_and_older_ones_pruned(self):
        for c in "456":
            self.install(c * 40)
            os.utime(os.path.join(self.home, "tools", "figcraft", "cli", c * 12))
        kept = sorted(d for d in os.listdir(os.path.join(self.home, "tools", "figcraft", "cli"))
                      if not d.startswith("."))
        self.assertEqual(kept, ["5" * 12, "6" * 12, "current"])


class Proxy(unittest.TestCase):
    def setUp(self):
        self.home = tempfile.mkdtemp()
        # The worker sits in a folder of a repo with its own asset library.
        self.repo = os.path.realpath(tempfile.mkdtemp())
        self.work, self.own = os.path.join(self.repo, "app"), os.path.join(self.repo, "assets")
        for d in (".git", "app", "assets"):
            os.makedirs(os.path.join(self.repo, d))
        cli = os.path.join(self.home, "fake-cli")
        with open(cli, "w") as f:
            f.write(FAKE_CLI)
        os.chmod(cli, 0o755)
        bad = os.path.join(self.home, "fake-cli-initfail")
        with open(bad, "w") as f:
            f.write(FAKE_CLI.replace("INIT_FAIL = False", "INIT_FAIL = True"))
        os.chmod(bad, 0o755)
        one, dead = os.path.join(self.home, "fake-cli-one"), os.path.join(self.home, "fake-cli-dead")
        for path, old, new in ((one, "ONE_FOLDER = False", "ONE_FOLDER = True"),
                               (dead, "    sys.exit(3)", '    print("no licence found", file=sys.stderr); sys.exit(3)')):
            with open(path, "w") as f:
                f.write(FAKE_CLI.replace(old, new).replace("BROKEN = False", "BROKEN = %s" % (path == dead)))
            os.chmod(path, 0o755)
        os.makedirs(os.path.join(self.home, "tools"))
        json.dump({"tools": {"figcraft": {"label": "FigCraft", "native": [".figcraft"], "also": [".fig"],
                                          "cli": {"path": cli, "tag": "v1", "mcp_tools": 2}},
                             "deckcraft": {"label": "DeckCraft", "native": [".deckcraft"]},
                             "wordcraft": {"label": "WordCraft", "native": [".wordcraft"], "cli": {"path": one, "tag": "v1"}},
                             "pdfcraft": {"label": "PdfCraft", "native": [".pdfcraft"], "cli": {"path": dead, "tag": "v1"}},
                             "gridcraft": {"label": "GridCraft", "native": [".gridcraft"],
                                           "cli": {"path": bad, "tag": "v1", "mcp_tools": 2}}}},
                  open(os.path.join(self.home, "tools", "state.json"), "w"))
        self.craft = os.path.realpath(tempfile.mkdtemp())
        self.lib = os.path.realpath(tempfile.mkdtemp())
        env = dict(os.environ, AMUX_HOME=self.home, AMUX_SESSION="tester", TMPDIR="/tmp", AMUX_TOOLS_CALL_TIMEOUT_S="2",
                   AMUX_CRAFT_DIR=self.craft,
                   AMUX_CRAFT_ROOTS=":".join([self.lib, "relative/x", "/no/such/library", self.home]))
        self.p = subprocess.Popen([sys.executable, os.path.join(HERE, "mcp_proxy.py")], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, text=True, env=env, cwd=self.work)
        self.n = 0

    def tearDown(self):
        if not self.p.stdin.closed:
            self.p.stdin.close()
        self.p.wait(10)
        shutil.rmtree(self.home, ignore_errors=True)
        shutil.rmtree(self.repo, ignore_errors=True)
        shutil.rmtree(self.lib, ignore_errors=True)

    def test_craft_apps_says_which_app_to_use_for_what(self):
        os.makedirs(os.path.join(self.home, "tools", "lib"), exist_ok=True)
        shutil.copy(os.path.join(HERE, "..", "..", "tools", "registry.json"), os.path.join(self.home, "tools", "lib", "registry.json"))
        with open(os.path.join(self.home, "tools", "chosen.json"), "w") as f:
            json.dump({"apps": ["figcraft"]}, f)
        _, said = self.call("craft_apps", {})
        self.assertIn("Screens for an app or website", said)
        self.assertIn("vectorcraft", said.split("Not chosen")[0], "it names the better app for a similar job")
        self.assertRegex(said.split("Not chosen")[1], r"anicraft \(Drawn 2D animation")

    def test_calls_in_flight_still_answer_after_the_client_closes(self):
        msgs = [{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
                {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "craft_tools", "arguments": {"app": "figcraft"}}}]
        self.p.stdin.write("".join(json.dumps(m) + "\n" for m in msgs))
        self.p.stdin.close()
        ids = [json.loads(line)["id"] for line in self.p.stdout]
        self.assertEqual(sorted(ids), [1, 2])

    def rpc(self, method, params=None):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params or {}}) + "\n")
        self.p.stdin.flush()
        return json.loads(self.p.stdout.readline())["result"]

    def call(self, name, args):
        r = self.rpc("tools/call", {"name": name, "arguments": args})
        return r, r["content"][0]["text"]

    def test_three_tools_list_call_and_confinement(self):
        self.rpc("initialize", {"protocolVersion": "2025-06-18"})
        self.assertEqual([t["name"] for t in self.rpc("tools/list")["tools"]], ["craft_apps", "craft_tools", "craft_call"])
        _, apps = self.call("craft_apps", {})
        self.assertEqual([a["id"] for a in json.loads(apps)], ["figcraft", "gridcraft", "pdfcraft", "wordcraft"], "an app with no CLI is not offered")
        _, tools = self.call("craft_tools", {"app": "figcraft"})
        self.assertEqual(json.loads(tools)[0], {"name": "open_file", "about": "Open a file"})
        r, out = self.call("craft_call", {"app": "figcraft", "tool": "echo", "arguments": {"x": 1}})
        got = json.loads(out)
        self.assertEqual(got["args"], {"name": "echo", "arguments": {"x": 1}})
        self.assertEqual(set(got["roots"]), {self.work, os.path.join(self.craft, "figcraft"), self.own, self.lib},
                         "the app is confined to the worker's own folder, its shared Craft folder, its own repo's assets/ and the set libraries; "
                         "a relative, missing or amux-home root is left out")
        self.assertEqual(json.loads(apps)[0]["folder"], os.path.join(self.craft, "figcraft"))
        self.assertEqual(json.loads(apps)[0]["library"], [self.own, self.lib], "the repo's own library comes first")
        skipped = [json.loads(l) for l in open(os.path.join(self.home, "logs", "tools-mcp.jsonl")) if "tools_library_root_skipped" in l]
        self.assertEqual(sorted(e["reason"] for e in skipped[:3]), ["missing", "not absolute", "overlaps amux's home"], skipped)
        r, out = self.call("craft_call", {"app": "deckcraft", "tool": "x"})
        self.assertTrue(r["isError"])
        self.assertIn("not installed", out)
        # A hung call ends at its deadline, and the app restarts on the next call.
        import time as _t
        t0 = _t.time()
        r, out = self.call("craft_call", {"app": "figcraft", "tool": "hang"})
        self.assertTrue(r["isError"])
        self.assertIn("did not answer", out)
        self.assertLess(_t.time() - t0, 10)
        r, out = self.call("craft_call", {"app": "figcraft", "tool": "echo", "arguments": {"again": True}})
        self.assertFalse(r.get("isError"), out)
        # A server that refuses the handshake is reported and not kept running.
        r, out = self.call("craft_call", {"app": "gridcraft", "tool": "echo"})
        self.assertTrue(r["isError"])
        self.assertIn("unsupported protocol", out)
        r2, out2 = self.call("craft_call", {"app": "gridcraft", "tool": "echo"})
        self.assertIn("unsupported protocol", out2, "each call retries the handshake rather than reusing the refused server")
        with open(os.path.join(self.home, "logs", "tools-mcp.jsonl")) as f:
            log = [json.loads(line) for line in f]
        self.assertIn("tools_app_started", [x["verdict"] for x in log])
        self.assertIn("tools_call_failed", [x["verdict"] for x in log])
        whys = [x.get("why") for x in log if x["verdict"] == "tools_app_stopped"]
        self.assertIn("call_timeout", whys)
        self.assertIn("start_failed", whys)

    def log_lines(self):
        with open(os.path.join(self.home, "logs", "tools-mcp.jsonl")) as f:
            return [json.loads(line) for line in f]

    def test_an_app_that_takes_one_folder_gets_a_session_per_folder(self):
        # 2026-12-21: WordCraft, GridCraft, PdfCraft, PhotoCraft and TextureCraft
        # exited on the second folder, for every worker.
        shared = os.path.join(self.craft, "wordcraft")
        _, tools = self.call("craft_tools", {"app": "wordcraft"})
        self.assertEqual(json.loads(tools)[0]["name"], "open_file")
        def roots(tool, args):
            r, out = self.call("craft_call", {"app": "wordcraft", "tool": tool, "arguments": args})
            self.assertFalse(r.get("isError"), out)
            return set(json.loads(out)["roots"])
        self.assertEqual(roots("new_document", {}), {self.work}, "the worker's own folder first")
        mine, theirs = os.path.join(self.work, "a.docx"), os.path.join(shared, "b.docx")
        for f in (mine, theirs):
            open(f, "w").close()
        self.assertEqual(roots("open_file", {"path": theirs}), {shared}, "opening a file goes to its folder")
        self.assertEqual(roots("get_text", {}), {shared}, "the next call stays with that document")
        r, out = self.call("craft_call", {"app": "wordcraft", "tool": "save_file", "arguments": {"path": mine}})
        self.assertTrue(r["isError"], "a save elsewhere is refused by the app, not sent to a session without the document")
        self.assertIn(shared, r["content"][-1]["text"])
        self.assertIn(self.work, r["content"][-1]["text"], "the refusal says where to copy it")
        self.assertEqual(roots("get_text", {}), {shared}, "and the document is still the open one")
        self.assertEqual(roots("open_file", {"path": mine}), {self.work})
        seen = [x["verdict"] for x in self.log_lines()]
        self.assertEqual(seen.count("tools_app_one_folder"), 1, "found once, then remembered")
        self.assertIn("tools_one_folder_refused", seen)

    def test_an_app_that_dies_says_why(self):
        r, out = self.call("craft_tools", {"app": "pdfcraft"})
        self.assertTrue(r["isError"])
        self.assertIn("exited (code 3): no licence found", out)
        self.assertIn("no licence found", [x for x in self.log_lines() if x["verdict"] == "tools_call_failed"][-1]["error"])


FAKE_SYNC = r"""#!/usr/bin/env python3
# Stands in for sync.py beside the installed proxy: records its arguments, then
# installs the app named by --only (or fails, when MODE says so).
import json, os, sys
MODE = "install"
home = os.environ["AMUX_HOME"]
with open(os.path.join(home, "sync-calls"), "a") as f:
    f.write(json.dumps({"argv": sys.argv[1:], "apps": os.environ.get("AMUX_TOOLS_APPS")}) + "\n")
tid = sys.argv[sys.argv.index("--only") + 1]
p = os.path.join(home, "tools", "state.json")
st = json.load(open(p))
if MODE == "install":
    st["tools"][tid] = {"label": tid, "native": [".x"], "cli": {"path": os.path.join(home, "fake-cli"), "tag": "v1", "mcp_tools": 2}}
else:
    st["tools"][tid] = {"label": tid, "cli_unsupported": "no CLI is built for Plan9 mips"}
json.dump(st, open(p, "w"))
print('{"verdict": "tools_sync_done"}', file=sys.stderr)
"""


class OnDemand(unittest.TestCase):
    """An app in the registry that is not installed installs on its first call
    (MSG-161459), once, and a failure says why instead of only 'not installed'."""

    def start(self, mode):
        self.home = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.home, True)
        self.work = os.path.realpath(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.work, True)
        lib = os.path.join(self.home, "tools", "lib")
        os.makedirs(lib)
        cli = os.path.join(self.home, "fake-cli")
        with open(cli, "w") as f:
            f.write(FAKE_CLI)
        os.chmod(cli, 0o755)
        shutil.copy2(os.path.join(HERE, "mcp_proxy.py"), lib)
        with open(os.path.join(lib, "sync.py"), "w") as f:
            f.write(FAKE_SYNC.replace('MODE = "install"', f'MODE = "{mode}"'))
        json.dump({"tools": {"vectorcraft": {"repo": "o/vectorcraft"}, "offcraft": {"repo": "o/offcraft", "enabled": False}}},
                  open(os.path.join(lib, "registry.json"), "w"))
        json.dump({"tools": {}}, open(os.path.join(self.home, "tools", "state.json"), "w"))
        env = dict(os.environ, AMUX_HOME=self.home, AMUX_SESSION="tester", TMPDIR="/tmp",
                   AMUX_TOOLS_CALL_TIMEOUT_S="5", AMUX_CRAFT_DIR=os.path.join(self.home, "craft"))
        self.p = subprocess.Popen([sys.executable, os.path.join(lib, "mcp_proxy.py")], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, text=True, env=env, cwd=self.work)
        self.addCleanup(lambda: (self.p.stdin.close(), self.p.wait(10)))
        self.n = 0

    def call(self, name, args):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": "tools/call",
                                       "params": {"name": name, "arguments": args}}) + "\n")
        self.p.stdin.flush()
        r = json.loads(self.p.stdout.readline())["result"]
        return r, r["content"][0]["text"]

    def sync_calls(self):
        try:
            return [json.loads(line) for line in open(os.path.join(self.home, "sync-calls"))]
        except OSError:
            return []

    def test_first_call_installs_the_app_then_answers(self):
        self.start("install")
        _, text = self.call("craft_apps", {})
        self.assertIn("vectorcraft", text, "craft_apps names what installs on first use")
        self.assertNotIn("offcraft", text, "a disabled app is never offered")
        r, text = self.call("craft_tools", {"app": "vectorcraft"})
        self.assertFalse(r.get("isError"), text)
        self.assertEqual(self.sync_calls(), [{"argv": ["--only", "vectorcraft"], "apps": "vectorcraft"}])
        self.call("craft_tools", {"app": "vectorcraft"})
        self.assertEqual(len(self.sync_calls()), 1, "an installed app is not installed again")
        log = [json.loads(line) for line in open(os.path.join(self.home, "logs", "tools-mcp.jsonl"))]
        self.assertIn(("tools_install_on_demand", True), [(e["verdict"], e.get("ok")) for e in log])

    def test_a_failed_install_says_why_and_is_not_retried_at_once(self):
        self.start("fail")
        r, text = self.call("craft_call", {"app": "vectorcraft", "tool": "x"})
        self.assertTrue(r.get("isError"))
        self.assertIn("installing it now failed", text)
        self.assertIn("Plan9", text, "the installer's own reason reaches the worker")
        self.call("craft_call", {"app": "vectorcraft", "tool": "x"})
        self.assertEqual(len(self.sync_calls()), 1, "a failure is not retried on every call")

    def test_an_app_nobody_chose_is_not_installed_for_a_worker(self):
        self.start("install")
        json.dump({"apps": ["figcraft"]}, open(os.path.join(self.home, "tools", "chosen.json"), "w"))
        r, text = self.call("craft_tools", {"app": "vectorcraft"})
        self.assertTrue(r.get("isError"))
        self.assertIn("Apps", text, "the worker is told where the owner installs it")
        self.assertEqual(self.sync_calls(), [], "no installer runs for an app nobody chose")

    def test_an_app_not_in_the_registry_runs_no_installer(self):
        self.start("install")
        r, text = self.call("craft_tools", {"app": "nosuchcraft"})
        self.assertTrue(r.get("isError"))
        self.assertEqual(self.sync_calls(), [])


class OptIn(unittest.TestCase):
    """Every app is opt-in (owner, 2026-12-23): a machine installs only what was
    chosen in the Craft tab's Apps view, and a vendor's own release (Blender)
    installs from its index, checked by its published sha256."""

    def setUp(self):
        self.home = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.home, True)
        os.environ["AMUX_HOME"] = self.home
        import importlib
        import sync
        self.sync = importlib.reload(sync)
        self.at = self.sync.at
        self.root = os.path.join(self.home, "tools")
        os.makedirs(self.root, exist_ok=True)

    def run_sync(self, argv=("--dry-run",)):
        from unittest import mock
        asked = []
        with mock.patch.dict(os.environ, {"AMUX_TOOLS_APPS": ""}), \
                mock.patch.object(self.sync, "token", lambda: "tok"), \
                mock.patch.object(self.sync.at, "host_target", lambda: "linux-x86_64"), \
                mock.patch.object(self.sync.at, "resolve", lambda tool, get: asked.append(tool["id"]) or {"sha": "a" * 40, "tag": "v1"}), \
                mock.patch.object(self.sync.at, "resolve_download", lambda tool: asked.append(tool["id"]) or (_ for _ in ()).throw(LookupError("offline"))), \
                mock.patch.object(self.sync, "find_artifact", lambda name, get: None), \
                mock.patch.object(self.sync, "release_asset", lambda name: None):
            self.sync.main(list(argv))
        return asked

    def test_a_new_machine_installs_nothing_until_an_app_is_chosen(self):
        self.assertEqual(self.run_sync(), [])
        self.at.write_chosen(self.root, ["vectorcraft", "blender"])
        self.assertEqual(sorted(self.run_sync()), ["blender", "vectorcraft"])

    def test_a_machine_from_before_the_choice_keeps_what_it_had(self):
        json.dump({"tools": {"figcraft": {"web": {"sha": "x"}}, "pdfcraft": {"verdict": "tool_not_installed"}}},
                  open(os.path.join(self.root, "state.json"), "w"))
        self.assertEqual(self.run_sync([]), ["figcraft"])
        self.assertEqual(self.at.read_chosen(self.root), ["figcraft"])

    def test_the_build_plan_never_builds_a_vendor_download(self):
        tools = self.at.load_registry()
        self.assertEqual(tools["blender"]["source"], "download")
        rows, report = self.at.plan({"blender": tools["blender"]}, lambda n: False, get=lambda p: self.fail(p))
        self.assertEqual((rows, report), ([], []))

    def test_blender_resolves_the_newest_series_that_has_this_machines_file(self):
        t = self.at.load_registry()["blender"]
        sha = "c" * 64
        pages = {
            "https://download.blender.org/release/": '<a href="Blender5.2/">x</a><a href="Blender5.10/">y</a>',
            "https://download.blender.org/release/Blender5.10/": '<a href="blender-5.10.0-linux-x64.tar.xz"></a><a href="blender-5.10.0.sha256"></a>',
            "https://download.blender.org/release/Blender5.10/blender-5.10.0.sha256": "d" * 64 + "  blender-5.10.0-windows-x64.zip\n",
            "https://download.blender.org/release/Blender5.2/": '<a href="blender-5.2.1-macos-arm64.dmg"></a><a href="blender-5.2.1.sha256"></a>',
            "https://download.blender.org/release/Blender5.2/blender-5.2.1.sha256": sha + "  blender-5.2.1-macos-arm64.dmg\n",
        }
        up = self.at.resolve_download(t, fetch=lambda u: pages[u], asset="blender-{version}-macos-arm64.dmg")
        self.assertEqual((up["tag"], up["sha"], up["asset"]), ("5.2.1", sha, "blender-5.2.1-macos-arm64.dmg"))
        with self.assertRaises(LookupError):
            self.at.resolve_download(t, fetch=lambda u: pages[u], asset="blender-{version}-linux-x64.tar.xz")

    def vendor_release(self, version="1.2.3", pad=0):
        src = tempfile.mkdtemp(dir=self.home)
        d = os.path.join(src, f"blender-{version}-linux-x64")
        os.makedirs(d)
        with open(os.path.join(d, "blender"), "w") as f:
            f.write(f"#!/bin/sh\necho 'Blender {version}'\n")
        os.chmod(os.path.join(d, "blender"), 0o755)
        with open(os.path.join(d, "pad"), "wb") as f:
            f.write(os.urandom(pad))
        tar = os.path.join(src, f"blender-{version}-linux-x64.tar.xz")
        subprocess.run(["tar", "-cJf", tar, "-C", src, f"blender-{version}-linux-x64"], check=True)
        return tar

    def test_a_vendor_release_is_checked_by_its_sha256_then_switched_in(self):
        tool = self.at.load_registry()["blender"]
        tar = self.vendor_release()
        up = {"tag": "1.2.3", "sha": self.sync.sha256_file(tar), "url": "file://" + tar, "asset": os.path.basename(tar)}
        with self.assertRaises(RuntimeError) as bad:
            self.sync.install_download(tool, dict(up, sha="0" * 64))
        self.assertIn("does not match", str(bad.exception))
        self.assertFalse(os.path.exists(os.path.join(self.root, "blender", "app", "current")))
        e = self.sync.install_download(tool, up)
        self.assertEqual(e["version"], "Blender 1.2.3")
        self.assertTrue(os.access(e["path"], os.X_OK))
        self.assertEqual(os.readlink(os.path.join(self.root, "blender", "app", "current")), "1.2.3")

    def test_a_running_install_says_its_step_and_how_much_has_arrived(self):
        """A real download over HTTP behind a redirect, slowed by the host: every step
        is recorded in order, with the file's own size and a byte count that grows."""
        import http.server
        import threading
        import time
        from unittest import mock
        tool = self.at.load_registry()["blender"]
        tar = self.vendor_release(pad=1 << 20)
        with open(tar, "rb") as f:
            data = f.read()
        half = len(data) // 2

        class Host(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path == "/moved":
                    self.send_response(302)
                    self.send_header("Location", "/file")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data[:half])
                self.wfile.flush()
                time.sleep(1.3)
                self.wfile.write(data[half:])

            def log_message(self, *a):
                pass
        host = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Host)
        threading.Thread(target=host.serve_forever, daemon=True).start()
        self.addCleanup(host.server_close)
        self.addCleanup(host.shutdown)
        up = {"tag": "1.2.3", "sha": self.sync.sha256_file(tar), "asset": os.path.basename(tar),
              "url": f"http://127.0.0.1:{host.server_address[1]}/moved"}
        seen, write = [], self.sync.progress

        def record(step, **kw):
            write(step, **kw)
            with open(self.sync.progress_file("blender")) as f:
                seen.append(json.load(f))
        self.sync.progress_app("blender")
        with mock.patch.object(self.sync, "progress", record):
            self.sync.install_download(tool, up)
        steps = [s["step"] for s in seen]
        self.assertEqual(list(dict.fromkeys(steps)), ["downloading", "checking", "unpacking", "starting"])
        got = [(s["bytes"], s["total"]) for s in seen if s["step"] == "downloading"]
        # curl may hold the last few KB it has read before it writes them.
        self.assertTrue(any(half - 65536 <= b <= half and t == len(data) for b, t in got),
                        f"half the file, of the file's size and not the redirect's: {got}")
        self.assertEqual([b for b, _ in got], sorted(b for b, _ in got))
        self.assertEqual((seen[0]["tool"], seen[0]["part"], seen[0]["parts"]), ("blender", 1, 1))
        self.sync.progress_app(None)
        self.assertFalse(os.path.exists(self.sync.progress_file("blender")), "nothing is left once it ends")

    def test_the_size_of_a_download_is_the_files_own(self):
        size = self.sync.content_length
        self.assertEqual(size("HTTP/2 302\r\ncontent-length: 9\r\n\r\nHTTP/2 200\r\nContent-Length: 360\r\n\r\n"), 360)
        self.assertIsNone(size("HTTP/2 302\r\ncontent-length: 9\r\n\r\n"), "only the redirect so far")
        self.assertIsNone(size("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"))

    def test_remove_takes_the_builds_and_the_state_entry_and_keeps_the_files(self):
        os.makedirs(os.path.join(self.root, "blender", "app", "1"))
        craft = os.path.join(self.home, "craft", "blender")
        os.makedirs(craft)
        json.dump({"tools": {"blender": {"app": {"sha": "x"}}, "figcraft": {}}}, open(os.path.join(self.root, "state.json"), "w"))
        self.assertEqual(self.sync.main(["--remove", "blender"]), 0)
        self.assertFalse(os.path.exists(os.path.join(self.root, "blender")))
        self.assertEqual(list(json.load(open(os.path.join(self.root, "state.json")))["tools"]), ["figcraft"])
        self.assertTrue(os.path.isdir(craft))
        self.assertEqual(self.sync.main(["--remove", "../x"]), 2)

    def test_a_requested_remove_waits_for_a_running_sync_and_still_removes(self):
        import fcntl
        import threading
        os.makedirs(os.path.join(self.root, "blender", "app", "1"))
        json.dump({"tools": {"blender": {"app": {"sha": "x"}}}}, open(os.path.join(self.root, "state.json"), "w"))
        held = open(os.path.join(self.root, ".sync.lock"), "w")
        fcntl.flock(held, fcntl.LOCK_EX)
        threading.Timer(0.5, lambda: held.close()).start()
        self.assertEqual(self.sync.main(["--remove", "blender"]), 0)
        self.assertFalse(os.path.exists(os.path.join(self.root, "blender")))
        self.assertEqual(json.load(open(os.path.join(self.root, "state.json")))["tools"], {})


if __name__ == "__main__":
    unittest.main(verbosity=2)
