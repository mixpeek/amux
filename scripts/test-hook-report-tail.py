#!/usr/bin/env python3
"""hook-report.sh takes the model and the token count from the END of a transcript.

It read every line from the first, on every report of every worker: 1.26 GB in one run,
36 to 127 s for a 68 MB conversation, on a Mac at load 270 (2026-12-26). This runs the
shipped parser and counts the bytes it reads.
"""
import builtins
import contextlib
import io
import json
import os
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))


def parser():
    s = open(os.path.join(HERE, "hooks", "hook-report.sh")).read()
    head = "BODY=$(exec /usr/bin/python3 -c '"
    i = s.index(head + "\n") + len(head)
    return s[i:s.index("\n' \"$MODE\"", i)]


class Counted:
    def __init__(self, f, n):
        self.f, self.n = f, n

    def __enter__(self):
        return self

    def __exit__(self, *a):
        self.f.close()

    def __getattr__(self, k):
        return getattr(self.f, k)

    def read(self, *a):
        b = self.f.read(*a)
        self.n[0] += len(b)
        return b

    def __iter__(self):
        for x in self.f:
            self.n[0] += len(x)
            yield x


def said(model, n):
    return json.dumps({"type": "assistant", "message": {"model": model, "usage": {"input_tokens": n, "output_tokens": 1}}})


USER = json.dumps({"type": "user", "message": {"content": "x"}})
LONG = json.dumps({"type": "user", "message": {"content": "y" * 700000}})


class Tail(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        self.addCleanup(self.d.cleanup)
        self.path = os.path.join(self.d.name, "t.jsonl")

    def report(self):
        read, out = [0], io.StringIO()
        real = builtins.open

        def opened(p, *a, **k):
            f = real(p, *a, **k)
            return Counted(f, read) if p == self.path else f
        keep = sys.argv, sys.stdin, os.environ.get("AMUX_HOME")
        sys.argv = ["-c", "active", "hook"]
        sys.stdin = io.StringIO(json.dumps({"transcript_path": self.path, "session_id": "s"}))
        os.environ["AMUX_HOME"] = self.d.name
        try:
            with contextlib.redirect_stdout(out):
                exec(compile(parser(), "hook-report", "exec"), {"__name__": "__main__", "open": opened})
        finally:
            sys.argv, sys.stdin = keep[:2]
            os.environ.pop("AMUX_HOME") if keep[2] is None else os.environ.__setitem__("AMUX_HOME", keep[2])
        o = json.loads(out.getvalue())
        return (o.get("model"), o.get("tokens")), read[0]

    def write(self, *lines, end="\n"):
        with open(self.path, "w") as f:
            f.write("\n".join(lines) + end)

    def test_the_last_model_and_the_last_usage_win(self):
        for name, lines, want in (
            ("nothing said yet", [USER], (None, None)),
            ("the last of two", [said("a", 5), USER, said("b", 7), USER], ("b", 8)),
            ("a later model with no usage", [said("a", 5), json.dumps({"message": {"model": "c"}})], ("c", 6)),
            ("usage at the top level", [json.dumps({"usage": {"input_tokens": 9}})], (None, 9)),
            ("a last usage of nothing is not reported", [said("a", 5), said("b", -1)], ("b", None)),
            ("a line cut in the middle", [said("a", 5), '{"message":{"model":"z","usa'], ("a", 6)),
            ("lines longer than a block after it", [said("a", 5)] + [LONG] * 4, ("a", 6)),
            ("a line longer than a block before it", [LONG, said("q", 3)], ("q", 4)),
            ("the words in a message are not the fields", [said("a", 5), json.dumps({"message": {"content": 'a "model"'}})], ("a", 6)),
            ("a line that is a list", [said("a", 5), '[1, "model"]'], ("a", 6)),
        ):
            with self.subTest(name):
                self.write(*lines)
                self.assertEqual(self.report()[0], want)
        self.write(said("a", 5), end="")
        self.assertEqual(self.report()[0], ("a", 6), "a last line with no newline")

    def test_a_long_conversation_is_not_read_from_the_start(self):
        self.write(*[LONG] * 60, said("a", 5), USER)
        size = os.path.getsize(self.path)
        got, read = self.report()
        self.assertEqual(got, ("a", 6))
        self.assertGreater(read, 0, "the count itself works")
        self.assertLess(read, size / 20, "read %d of %d bytes" % (read, size))

    def test_it_gives_up_after_64_mb_with_nothing_found(self):
        with open(self.path, "w") as f:
            f.write(said("old", 5) + "\n")
            for _ in range(130):
                f.write(LONG + "\n")
        got, read = self.report()
        self.assertEqual(got, (None, None))
        self.assertLessEqual(read, 64 << 20)


if __name__ == "__main__":
    unittest.main()
