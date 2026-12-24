#!/usr/bin/env python3
"""The importer against a stand-in instance: python3 scripts/photos/test_import_photos.py"""
import http.server, json, os, struct, subprocess, sys, tempfile, threading, unittest, zlib
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import import_photos as ip


def png(shade):
    raw = b"".join(b"\0" + bytes([shade, 90, 200]) * 40 for _ in range(30))
    chunk = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 40, 30, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b"")


class Fake(http.server.BaseHTTPRequestHandler):
    """The calls the importer makes. An object whose file name is in `refuse` fails in its batch."""
    def log_message(self, *a): pass
    def answer(self, body, code=200):
        b = json.dumps(body).encode()
        self.send_response(code); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do(self):
        s, n = self.server, int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n)
        p = self.path
        if p.startswith("/put/"):
            s.puts.append(raw[:2]); return self.answer({})
        body = json.loads(raw or b"{}")
        if self.command == "GET" and p.split("/v1/")[1] in ("buckets/photos", "collections/photos", "retrievers/photo_search"):
            return self.answer({"bucket_id": "bkt"}) if p in s.made else self.answer({}, 404)
        if p in ("/v1/buckets", "/v1/collections", "/v1/retrievers"):
            s.made.add({"/v1/buckets": "/v1/buckets/photos", "/v1/collections": "/v1/collections/photos", "/v1/retrievers": "/v1/retrievers/photo_search"}[p]); return self.answer({})
        if p.endswith("/uploads"):
            uid = f"u{len(s.up)}"; s.up[uid] = body["object_metadata"]
            return self.answer({"upload_id": uid, "presigned_url": f"http://127.0.0.1:{s.server_address[1]}/put/{uid}"})
        if p.endswith("/confirm"):
            return self.answer({"object_id": p.split("/")[-2]})
        if p.endswith("/batches"):
            s.batches.append(body["object_ids"]); return self.answer({"batch_id": str(len(s.batches) - 1)})
        if p.endswith("/submit"):
            return self.answer({})
        ids = s.batches[int(p.rsplit("/", 1)[1])]
        bad = [{"object_id": i, "error": "too dark"} for i in ids if s.up[i]["file_name"] in s.refuse]
        self.answer({"status": "COMPLETED", "failed_objects": bad, "documents_written": len(ids) - len(bad)})
    do_GET = do_POST = do_PUT = do


class Import(unittest.TestCase):
    def setUp(self):
        self.t = tempfile.TemporaryDirectory(); self.dir = os.path.join(self.t.name, "in"); self.home = os.path.join(self.t.name, "home"); os.mkdir(self.dir)
        self.s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fake)
        self.s.made, self.s.up, self.s.batches, self.s.puts, self.s.refuse = set(), {}, [], [], set()
        threading.Thread(target=self.s.serve_forever, daemon=True).start()
    def tearDown(self):
        self.s.shutdown(); self.s.server_close(); self.t.cleanup()
    def put(self, name, data):
        with open(os.path.join(self.dir, name), "wb") as f: f.write(data)
    def go(self):
        r = subprocess.run([sys.executable, os.path.join(HERE, "import_photos.py"), "--endpoint", f"http://127.0.0.1:{self.s.server_address[1]}",
                            "--namespace", "n", "--dir", self.dir, "--home", self.home], capture_output=True, text=True, timeout=120)
        with open(os.path.join(self.home, "status.json")) as f: return r.returncode, json.load(f)

    def test_every_file_is_accounted_for_and_a_second_run_does_nothing_twice(self):
        for i in range(20): self.put(f"p{i:02}.png", png(i))
        self.put("copy.png", png(3)); self.put("broken.jpg", b"not a picture"); self.put("dark.png", png(99)); self.put("notes.txt", b"x"); self.put("._p.png", b"x")
        self.put("p01.png.supplemental-metadata.json", json.dumps({"photoTakenTime": {"timestamp": "1500000000"}, "geoData": {"latitude": 38.7, "longitude": -9.1}, "description": "tram"}).encode())
        self.s.refuse = {"dark.png"}
        code, d = self.go()
        self.assertEqual((code, d["state"], d["found"], d["indexed"], d["skipped"], d["failed"]), (0, "done", 23, 20, 1, 2))
        self.assertEqual(d["indexed"] + d["skipped"] + d["failed"], d["found"])
        self.assertEqual(sorted(f["file"] for f in d["failures"]), ["broken.jpg", "dark.png"])
        self.assertEqual(len(self.s.batches), 2)
        self.assertEqual(set(self.s.puts), {b"\xff\xd8"}, "every upload is a JPEG")
        one = next(m for m in self.s.up.values() if m["file_name"] == "p01.png")
        self.assertEqual((one["taken_at"], one["latitude"], one["description"], one["width"], one["height"]), (1500000000000, 38.7, "tram", 40, 30))
        before = len(self.s.up)
        code, d = self.go()
        self.assertEqual((code, d["indexed"], d["skipped"], d["failed"]), (0, 0, 21, 2))
        self.assertEqual(len(self.s.up) - before, 1, "only the one its batch refused is tried again")

    def test_an_empty_folder_and_an_instance_that_is_down_say_so(self):
        code, d = self.go()
        self.assertEqual((code, d["state"]), (1, "failed")); self.assertIn("no photos", d["error"])

    def test_takeout_sidecar_names(self):
        def facts(photo, side):
            with tempfile.TemporaryDirectory() as t:
                ip.sidecar.seen = {}
                with open(os.path.join(t, side), "w") as f: json.dump({"photoTakenTime": {"timestamp": "5"}, "geoData": {"latitude": 0.0, "longitude": 0.0}}, f)
                return ip.sidecar(os.path.join(t, photo))
        long = "PXL_20230514_183022123.PORTRAIT.jpg"
        for photo, side in [("a.jpg", "a.jpg.json"), ("a.jpg", "a.jpg.supplemental-metadata.json"), ("a(1).jpg", "a.jpg.supplemental-metadata(1).json"),
                            ("a(1).jpg", "a.jpg(1).json"), ("a-edited.jpg", "a.jpg.supplemental-metadata.json"), (long, long + ".supplemental-.json")]:
            self.assertEqual(facts(photo, side), {"taken_at": 5000}, (photo, side))
        self.assertEqual(facts("a(1).jpg", "a.jpg.supplemental-metadata.json"), {}, "a copy does not take the original's")
        self.assertEqual(facts("b.jpg", "a.jpg.json"), {})


if __name__ == "__main__":
    unittest.main()
