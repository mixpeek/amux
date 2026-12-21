#!/usr/bin/env python3
"""Tests for the outside-apps plumbing (docs/design/external-tools.md): the
build plan, the installer's check-then-switch, and the worker MCP proxy, against
a fake app CLI that speaks MCP. No network."""
import json
import os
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
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
'''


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
            self.assertEqual(t["cli_bin"], tid + "-cli")
            # A file editor names its extensions; a worker-only tool (files: false) has none.
            self.assertEqual(bool(t["native"]), t["files"], tid)
            self.assertTrue(all(e.startswith(".") for e in t["native"] + t["also"]), tid)
            self.assertTrue(t["kinds"] and set(t["kinds"]) <= {"cli", "web"}, tid)
            # Folder-confined unless the registry says otherwise (an app whose CLI
            # takes no folder options must not be handed them).
            self.assertEqual("{read}" in t["mcp"], t["confined"], tid)

    def test_newest_release_wins_nightly_included_drafts_skipped(self):
        up = self.at.resolve(self.tools["figcraft"], self.fake_get)
        self.assertEqual(up["tag"], "v1.1.0-nightly.1")
        self.assertEqual(up["sha"], "a" * 40)

    def test_only_unbuilt_kinds_are_planned_and_one_bad_repo_does_not_stop_the_rest(self):
        built = {self.at.artifact_names("figcraft", "a" * 40, "macos-aarch64")["cli"]}
        rows, report = self.at.plan(self.tools, lambda n: n in built, get=self.fake_get)
        fig = {r["artifact"]: r for r in rows if r["id"] == "figcraft"}
        # The Mac's CLI is built; Linux's CLI and the browser build are not.
        self.assertEqual(sorted(fig), ["tool-figcraft-aaaaaaaaaaaa-cli-linux-x86_64", "tool-figcraft-aaaaaaaaaaaa-web"])
        linux = fig["tool-figcraft-aaaaaaaaaaaa-cli-linux-x86_64"]
        self.assertEqual((linux["kind"], linux["target"], linux["runs_on"]), ("cli", "linux-x86_64", "ubuntu-24.04"))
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
                         [("cli", "macos-aarch64"), ("cli", "linux-x86_64")])

    def test_each_machine_fetches_the_cli_built_for_it(self):
        ht = self.at.host_target
        self.assertEqual(ht("Darwin", "arm64"), "macos-aarch64")
        self.assertEqual(ht("Linux", "x86_64"), "linux-x86_64")
        self.assertEqual(ht("Linux", "AMD64"), "linux-x86_64")
        self.assertIsNone(ht("Linux", "aarch64"))
        self.assertIsNone(ht("Darwin", "x86_64"))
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
        os.makedirs(os.path.join(self.home, "tools"))
        json.dump({"tools": {"figcraft": {"label": "FigCraft", "native": [".figcraft"], "also": [".fig"],
                                          "cli": {"path": cli, "tag": "v1", "mcp_tools": 2}},
                             "deckcraft": {"label": "DeckCraft", "native": [".deckcraft"]},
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
        self.assertEqual([a["id"] for a in json.loads(apps)], ["figcraft", "gridcraft"], "an app with no CLI is not offered")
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


if __name__ == "__main__":
    unittest.main(verbosity=2)
