#!/usr/bin/env python3
"""amux-box-modal.py sends a large stdin in chunks: Modal's writer refuses one write past its buffer."""
import importlib.util
import io
import sys
import types
import unittest
from pathlib import Path

sys.modules.setdefault("modal", types.ModuleType("modal"))   # the SDK is not needed to send bytes
spec = importlib.util.spec_from_file_location("box_modal", Path(__file__).with_name("amux-box-modal.py"))
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


class Writer:
    """Modal's StreamWriter: buffers up to 2 MiB, sends on drain."""
    LIMIT = 2 * 1024 * 1024

    def __init__(self):
        self.buf, self.sent = b"", b""

    def write(self, data):
        if len(self.buf) + len(data) > self.LIMIT:
            raise BufferError("Buffer size exceed limit. Call drain to flush the buffer.")
        self.buf += data

    def drain(self):
        self.sent, self.buf = self.sent + self.buf, b""


class Stdin(unittest.TestCase):
    def test_more_than_the_buffer_arrives_whole(self):
        data = bytes(range(256)) * (5 * 4096 + 3)
        w = Writer()
        self.assertEqual(m.send_stdin(io.BytesIO(data), w), len(data))
        self.assertEqual(w.sent, data)

    def test_the_stand_in_refuses_one_big_write(self):
        with self.assertRaises(BufferError):
            Writer().write(b"x" * (Writer.LIMIT + 1))

    def test_nothing_to_send(self):
        w = Writer()
        self.assertEqual(m.send_stdin(io.BytesIO(b""), w), 0)
        self.assertEqual(w.sent, b"")


if __name__ == "__main__":
    unittest.main()
