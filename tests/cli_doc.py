"""`amux doc read|edit` sends the edit it was given and says what happened.

Runs the shipped CLI against a stub server that records each request.
"""
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import unittest
from urllib.parse import parse_qs, urlparse

ROOT = Path(__file__).resolve().parents[1]
CLI = ROOT / "amux"


class Stub(http.server.BaseHTTPRequestHandler):
    seen = []
    answer = (200, {})

    def _go(self, body):
        Stub.seen.append({"path": self.path, "body": body, "session": self.headers.get("X-Amux-Session")})
        code, d = Stub.answer
        out = json.dumps(d).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def do_GET(self):
        self._go(None)

    def do_POST(self):
        self._go(json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0))))

    def log_message(self, *a):
        pass


class DocTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.srv = http.server.HTTPServer(("127.0.0.1", 0), Stub)
        threading.Thread(target=cls.srv.serve_forever, daemon=True).start()
        cls.tmp = tempfile.TemporaryDirectory(prefix="amux-cli-doc-")
        cls.doc = str(Path(cls.tmp.name) / "plan.md")

    @classmethod
    def tearDownClass(cls):
        cls.srv.shutdown()
        cls.tmp.cleanup()

    def doc_cmd(self, *args, stdin="", answer=(200, {})):
        Stub.seen.clear()
        Stub.answer = answer
        env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": self.tmp.name,
               "AMUX_API": "http://127.0.0.1:%d" % self.srv.server_port, "AMUX_SESSION": "t"}
        r = subprocess.run(["bash", str(CLI), "doc", *args], input=stdin, capture_output=True,
                           text=True, env=env, timeout=60)
        return r, list(Stub.seen)

    def test_read_prints_the_text_alone_and_the_version_on_stderr(self):
        text = "# Plan\n\n`x` $HOME\n" + "long line\n" * 40000
        r, seen = self.doc_cmd("read", self.doc, answer=(200, {"content": text, "version": "v1", "open": True}))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(r.stdout, text)
        self.assertIn("version v1 (open now)", r.stderr)
        self.assertEqual(parse_qs(urlparse(seen[0]["path"]).query)["path"], [self.doc])

    def test_edit_sends_find_and_replace_untouched(self):
        ok = (200, {"changes": 1, "path": self.doc, "version": "v2", "actor": "worker:t", "merged": True, "open": True})
        r, seen = self.doc_cmd("edit", self.doc, "--version", "v1", "--find", "a `b` $c", "--replace", "", answer=ok)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(seen[0]["path"], "/api/doc/edit")
        self.assertEqual(seen[0]["session"], "t")
        self.assertEqual(seen[0]["body"], {"path": self.doc, "version": "v1",
                                           "edits": [{"find": "a `b` $c", "replace": "", "all": False}]})
        self.assertIn("as worker:t, merged with newer text, live in the open document", r.stdout)
        self.assertIn("version v2", r.stdout)

    def test_edits_from_stdin(self):
        one = {"start": 0, "end": 3, "text": "x"}
        ok = (200, {"changes": 1, "path": self.doc, "version": "v2", "actor": "anonymous", "claimed": "worker:t"})
        for given, want in ((one, [one]), ([one, one], [one, one])):
            r, seen = self.doc_cmd("edit", self.doc, "--edits-stdin", stdin=json.dumps(given), answer=ok)
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(seen[0]["body"]["edits"], want)
            self.assertIn("as unproven worker:t", r.stdout)

    def test_a_refused_edit_fails_and_prints_the_current_text(self):
        gone = (409, {"error": "the text is gone", "code": "target_gone", "edit": 0, "version": "v3", "content": "now\n"})
        r, _ = self.doc_cmd("edit", self.doc, "--find", "a", "--replace", "b", answer=gone)
        self.assertEqual(r.returncode, 1)
        self.assertEqual(r.stdout, "now\n")
        self.assertIn("nothing was changed: the text is gone (target_gone, edit 0)", r.stderr)
        self.assertIn("version v3", r.stderr)

    def test_a_bad_call_sends_nothing(self):
        for args in (["edit", self.doc], ["edit", self.doc, "--find", "a"], ["edit", self.doc, "--fnd", "a"],
                     ["edit", self.doc, "--find", "a", "--replace", "b", "--edits-stdin"], ["read"], ["zap"]):
            r, seen = self.doc_cmd(*args)
            self.assertNotEqual(r.returncode, 0, args)
            self.assertEqual(seen, [], args)
        r, seen = self.doc_cmd("edit", self.doc, "--edits-stdin", stdin="not json")
        self.assertNotEqual(r.returncode, 0)
        self.assertEqual(seen, [])

    def test_help(self):
        r, seen = self.doc_cmd("--help")
        self.assertEqual((r.returncode, seen), (0, []))
        self.assertIn("amux doc edit <file>", r.stdout)


if __name__ == "__main__":
    unittest.main(verbosity=2)
