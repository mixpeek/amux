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
        if p.startswith("/v1/namespaces"):
            if self.command == "GET": return self.answer({"feature_extractors": s.extractors, "budget": {"headroom_monthly_usd": s.left}}) if s.extractors else self.answer({}, 404)
            s.lag = 0 if s.extractors else 2
            s.extractors = body["feature_extractors"]; return self.answer({})
        if s.lag:  # a new namespace is not known everywhere at once
            s.lag -= 1; return self.answer({"error": {"message": "no namespace"}}, 403)
        if p == "/v1/buckets" and self.command == "GET": return self.answer({"results": []})
        if p == "/v1/collections" and body["feature_extractor"]["feature_extractor_name"] == "amux_photos" and not s.has_ours:
            return self.answer({"error": {"message": "not available here"}}, 422)
        if p == "/v1/collections" and body["collection_name"] == "photos": s.chosen = body["feature_extractor"]
        if p == "/v1/collections" and body["feature_extractor"]["feature_extractor_name"] != "amux_photos" and not any(x["feature_extractor_name"] == body["feature_extractor"]["feature_extractor_name"] for x in s.extractors):
            return self.answer({"error": {"message": "not available in namespace"}}, 422)
        if self.command == "GET" and p.split("/v1/")[1] in ("buckets/photos", "collections/photos", "retrievers/photo_search", "retrievers/photo_similar"):
            return self.answer({"bucket_id": "bkt", "collection_id": "col", "feature_extractor": s.chosen}) if p in s.made else self.answer({}, 404)
        if p == "/v1/collections" and body["collection_name"] == "faces":
            s.made.add("/v1/collections/faces"); return self.answer({})
        if p == "/v1/collections/faces": return self.answer({"collection_id": "col_faces"}) if p in s.made else self.answer({}, 404)
        if p == "/v1/buckets/photos/objects/list": return self.answer({"results": s.objects[body["offset"]:body["offset"] + 3]})
        if p == "/v1/collections/faces/documents/list": return self.answer({"results": s.faces[body["offset"]:body["offset"] + body["limit"]]})
        if p in ("/v1/buckets", "/v1/collections", "/v1/retrievers"):
            s.made.add({"/v1/buckets": "/v1/buckets/photos", "/v1/collections": "/v1/collections/photos", "/v1/retrievers": "/v1/retrievers/" + body.get("retriever_name", "")}[p]); s.asks = getattr(s, "asks", {}); s.asks[body.get("retriever_name")] = body; return self.answer({})
        if p.endswith("/uploads"):
            uid = f"u{len(s.up)}"; s.up[uid] = body["object_metadata"]
            return self.answer({"upload_id": uid, "presigned_url": f"http://127.0.0.1:{s.server_address[1]}/put/{uid}"})
        if p.endswith("/confirm"):
            return self.answer({"object_id": p.split("/")[-2]})
        if p.endswith("/uploads/batch"):
            if s.limit:
                s.limit -= 1; return self.answer({"error": {"message": "slow down", "details": {"retry_after_seconds": 0.2}}}, 429)
            if s.most and len(body["uploads"]) > s.most:  # Mixpeek's free plan, word for word: waiting never helps
                s.over += 1; return self.answer({"error": {"message": f"Concurrent upload limit exceeded. free tier allows maximum {s.most} concurrent uploads",
                    "details": {"current_uploads": 0, "limit": s.most, "tier": "free", "batch_size": len(body["uploads"])}}}, 429)
            out = []
            for u in body["uploads"]:
                uid = f"u{len(s.up)}"; s.up[uid] = u["object_metadata"]
                out.append({"upload_id": uid, "presigned_url": f"http://127.0.0.1:{s.server_address[1]}/put/{uid}"})
            s.bulk += 1; return self.answer({"uploads": out})
        if p.endswith("/confirm/batch"):
            s.confirm = [c["upload_id"] for c in body["confirmations"]]; return self.answer({"task_id": "t", "status": "PENDING"})
        if p == "/v1/tasks/t":
            lost = [u for u in s.confirm if s.up[u]["file_name"] in s.lose]
            return self.answer({"status": "COMPLETED", "outputs": [{"upload_id": u, "object_id": u} for u in s.confirm if u not in lost],
                                "additional_data": {"failed_uploads": [{"upload_id": u, "error": "never arrived"} for u in lost]}})
        if p.endswith("/batches"):
            s.batches.append(body["object_ids"]); s.into.append(body.get("collection_ids")); return self.answer({"batch_id": str(len(s.batches) - 1)})
        if p.endswith("/estimate-cost"):
            return self.answer({"estimated_usd": 0.05})
        if p.endswith("/submit"):
            s.submitted += 1
            return self.answer({})
        ids = s.batches[int(p.rsplit("/", 1)[1])]
        if s.into[int(p.rsplit("/", 1)[1])] == ["col_faces"]: return self.answer({"status": "COMPLETED"})
        bad = [{"object_id": i, "error": "too dark"} for i in ids if s.up[i]["file_name"] in s.refuse]
        self.answer({"status": "COMPLETED", "failed_objects": bad, "documents_written": len(ids) - len(bad)})
    do_GET = do_POST = do_PUT = do_PATCH = do


class Import(unittest.TestCase):
    def setUp(self):
        self.t = tempfile.TemporaryDirectory(); self.dir = os.path.join(self.t.name, "in"); self.home = os.path.join(self.t.name, "home"); os.mkdir(self.dir)
        self.s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fake)
        self.s.made, self.s.up, self.s.batches, self.s.puts, self.s.refuse = set(), {}, [], [], set()
        self.s.lose, self.s.into, self.s.left, self.s.submitted = set(), [], 1.0, 0; self.s.chosen, self.s.has_ours = {}, False
        self.s.lag = self.s.limit = self.s.bulk = self.s.most = self.s.over = 0
        self.s.extractors = [{"feature_extractor_name": "universal_extractor", "version": "v1"}]
        threading.Thread(target=self.s.serve_forever, daemon=True).start()
    def tearDown(self):
        self.s.shutdown(); self.s.server_close(); self.t.cleanup()
    def put(self, name, data):
        with open(os.path.join(self.dir, name), "wb") as f: f.write(data)
    def go(self, *more):
        r = subprocess.run([sys.executable, os.path.join(HERE, "import_photos.py"), "--endpoint", f"http://127.0.0.1:{self.s.server_address[1]}",
                            "--namespace", "n", "--dir", self.dir, "--home", self.home, *more], capture_output=True, text=True, timeout=120)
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
        self.assertEqual(self.s.into, [["col"], ["col"]], "never the bucket's other collections, faces among them")
        self.assertEqual(set(self.s.puts), {b"\xff\xd8"}, "every upload is a JPEG")
        self.assertEqual([x["feature_extractor_name"] for x in self.s.extractors], ["universal_extractor", "image_extractor"], "the one that was there stays")
        one = next(m for m in self.s.up.values() if m["file_name"] == "p01.png")
        self.assertEqual((one["taken_at"], one["latitude"], one["description"], one["px_width"], one["px_height"]), (1500000000000, 38.7, "tram", 40, 30))
        before = len(self.s.up)
        code, d = self.go()
        self.assertEqual((code, d["indexed"], d["skipped"], d["failed"]), (0, 0, 21, 2))
        self.assertEqual(len(self.s.up) - before, 1, "only the one its batch refused is tried again")

    def test_an_empty_folder_and_an_instance_that_is_down_say_so(self):
        code, d = self.go()
        self.assertEqual((code, d["state"]), (1, "failed")); self.assertIn("no photos", d["error"])

    def test_on_mixpeek_pictures_go_in_bulk_as_one_batch_and_a_rate_limit_is_waited_out(self):
        for i in range(30): self.put(f"p{i:02}.png", png(i))
        self.s.limit = 5; self.s.refuse = {"p07.png"}; self.s.lose = {"p09.png"}
        code, d = self.go("--provider", "mixpeek")
        self.assertEqual((code, d["indexed"], sorted((f["file"], f["error"]) for f in d["failures"])), (0, 28, [("p07.png", "too dark"), ("p09.png", "never arrived")]))
        self.assertEqual((self.s.bulk, len(self.s.batches), set(self.s.puts)), (1, 1, {b"\xff\xd8"}))
        self.assertEqual(self.similar_asks(), {"input_mode": "document", "document_ref": {"document_id": "{{INPUT.document_id}}", "collection_id": "col"}})

    def test_an_account_that_takes_fewer_at_once_gets_smaller_calls(self):
        for i in range(30): self.put(f"p{i:02}.png", png(i))
        self.s.most = 12; self.s.lose = {"p09.png"}
        code, d = self.go("--provider", "mixpeek")
        self.assertEqual((code, d["state"], d["indexed"], d["failed"]), (0, "done", 29, 1))
        self.assertEqual((self.s.over, self.s.bulk, len(self.s.batches)), (1, 3, 1), "told once, three calls, still one paid batch")

    def test_people_are_found_once_each_picture_sent_once_and_a_group_keeps_its_id(self):
        import people
        def face(i, photo, at, q=0.6):
            v = [0.0] * 8; v[at] = 1.0; v[7] = 0.3 * (i % 3)
            return {"document_id": f"f{i}", "photo_id": photo, "insightface__arcface": v, "quality_score": q, "bbox": {"x1": 100, "y1": 50, "x2": 200, "y2": 150}}
        self.s.objects = [{"object_id": f"o{i}", "photo_id": f"p{i}", "px_width": 2048, "px_height": 1024} for i in range(5)]
        self.s.faces = [face(0, "p0", 0), face(1, "p1", 0), face(2, "p2", 1), face(3, "p1", 1), face(4, "p3", 2), face(5, "p4", 0, q=0.1)]
        os.makedirs(self.home, exist_ok=True); self.s.made.add("/v1/buckets/photos")
        run = lambda: subprocess.run([sys.executable, "-I", os.path.join(HERE, "import_photos.py"), "--provider", "mixpeek", "--endpoint",
                                      f"http://127.0.0.1:{self.s.server_address[1]}", "--namespace", "n", "--people", "--home", self.home], capture_output=True, text=True, timeout=60)
        def read():
            with open(os.path.join(self.home, "people.json")) as f: return json.load(f)
        r = run(); self.assertEqual(r.returncode, 0, r.stderr)
        d = read()
        self.assertEqual(sorted(p["photo_ids"] for p in d["people"]), [["p0", "p1"], ["p1", "p2"]], "one photo is not a person yet, and a poor face counts for nobody")
        self.assertEqual(d["people"][0]["cover"]["box"], [0.0977, 0.0977, 0.1953, 0.293], "fractions of the preview")
        self.assertEqual((self.s.into, len(self.s.batches[0])), ([["col_faces"]], 5))
        first = {tuple(p["photo_ids"]): p["id"] for p in d["people"]}
        with open(os.path.join(self.home, "people-edits.json"), "w") as f: json.dump({"joined": [["f0", "f2"]]}, f)
        self.s.objects.append({"object_id": "o9", "photo_id": "p9", "px_width": 10, "px_height": 10}); self.s.faces.append(face(9, "p9", 0))
        self.assertEqual(run().returncode, 0)
        self.assertEqual(self.s.batches[1], ["o9"], "only the new picture is sent and paid for")
        d = read()
        self.assertEqual([p["photo_ids"] for p in d["people"]], [["p0", "p1", "p2", "p9"]], "joined by hand stays joined")
        self.assertIn(d["people"][0]["id"], first.values())

    def test_a_minipeek_with_our_extractor_uses_it_and_a_library_keeps_the_one_it_has(self):
        def search():
            st = self.s.asks["photo_search"]["stages"]
            return st[0]["config"]["parameters"]["searches"][0]["feature_uri"], st[1]["config"]["parameters"]["min_score"]
        self.put("a.png", png(1)); self.go(); self.assertEqual(search(), ("mixpeek://image_extractor@v1/google_siglip_base_v1", 0.03))
        self.s.has_ours = True; self.put("b.png", png(2)); self.go(); self.assertEqual(self.s.chosen["feature_extractor_name"], "image_extractor")
        self.s.made, self.home = set(), self.home + "2"; os.makedirs(self.home); self.go()
        self.assertEqual(search(), ("mixpeek://amux_photos@v1/photo_vec", 0.075))

    def test_google_takeout_zips_are_unpacked_together_and_a_missing_or_broken_part_stops_first(self):
        import zipfile
        def part(n, files):
            with zipfile.ZipFile(os.path.join(self.dir, f"takeout-20261224T131129Z-1-{n:03}.zip"), "w") as z:
                for k, v in files.items(): z.writestr(k, v)
        side = json.dumps({"photoTakenTime": {"timestamp": "1500000000"}, "geoData": {"latitude": 1.5, "longitude": 2.5}})
        F = "Takeout/Google Photos/Photos from 2017/"
        part(1, {F + "a.png": png(1), "../../escape.png": png(9)}); part(3, {F + "b.png": png(2)})
        code, d = self.go(); self.assertEqual((code, d["state"]), (1, "failed")); self.assertIn("Part 2 of takeout-20261224T131129Z-1 is missing", d["error"]); self.assertEqual(self.s.up, {})
        part(2, {F + "a.png.supplemental-metadata.json": side, "Takeout/archive_browser.html": "x"})
        self.put("takeout-20261224T131129Z-1-004.zip.crdownload", b"x"); self.assertIn("still downloading", self.go()[1]["error"])
        os.remove(os.path.join(self.dir, "takeout-20261224T131129Z-1-004.zip.crdownload"))
        code, d = self.go(); self.assertEqual((code, d["state"], d["found"], d["indexed"]), (0, "done", 2, 2), d)
        one = next(m for m in self.s.up.values() if m["file_name"] == "a.png"); self.assertEqual((one["taken_at"], one["latitude"]), (1500000000000, 1.5), "its .json was in another part")
        self.assertFalse(os.path.exists(os.path.join(self.t.name, "escape.png"))); self.assertFalse(os.path.exists(os.path.join(self.dir, "escape.png")))
        code, d = self.go(); self.assertEqual((d["indexed"], d["skipped"]), (0, 2))
        self.put("takeout-20261224T131129Z-1-004.zip", b"PK broken"); self.assertIn("damaged or incomplete", self.go()[1]["error"])

    def test_the_price_is_shown_and_an_import_the_budget_cannot_cover_is_not_started(self):
        self.put("a.png", png(1)); code, d = self.go("--provider", "mixpeek"); self.assertEqual((code, d["indexed"], d["cost_usd"], self.s.submitted), (0, 1, 0.05, 1))
        self.s.left = 0.02; self.put("b.png", png(2)); code, d = self.go("--provider", "mixpeek")
        self.assertEqual((code, d["state"], self.s.submitted), (1, "failed", 1)); self.assertIn("$0.05 for this and the library has $0.02", d["error"])

    def test_a_place_is_a_city_and_not_a_part_of_one(self):
        import build_places
        def row(name, lat, lon, kind, country, region, people): return "\t".join(["1", name, name, "", str(lat), str(lon), "P", kind, country, "", region, "", "", "", str(people)]) + "\n"
        got = build_places.rows([row("Lisbon", 38.717, -9.133, "PPLC", "PT", "14", 517802), row("Arroios", 38.728, -9.138, "PPLX", "PT", "14", 22990), row("Areeiro", 38.74, -9.13, "PPL", "PT", "14", 21160),
                                 row("Cascais", 38.697, -9.4215, "PPL", "PT", "14", 36436), row("Paris", 48.853, 2.349, "PPLC", "FR", "11", 2138551), row("Paris 15 Vaugirard", 48.841, 2.3, "PPL", "FR", "11", 229713), row("New York City", 40.714, -74.006, "PPL", "US", "NY", 8804190), row("Hoboken", 40.744, -74.032, "PPL", "US", "NJ", 53635)], {"PT": "Portugal", "US": "United States", "FR": "France"})
        self.assertEqual([n for _, _, n in got], ["New York City, United States", "Paris, France", "Lisbon, Portugal", "Hoboken, United States", "Cascais, Portugal"])

    def similar_asks(self):
        return self.s.asks["photo_similar"]["stages"][0]["config"]["parameters"]["searches"][0]["query"]

    def test_a_namespace_that_does_not_exist_is_made_and_an_error_is_its_sentence(self):
        self.s.extractors = []; self.put("a.png", png(1))
        self.assertEqual(self.go()[1]["indexed"], 1)
        self.assertEqual(self.similar_asks(), {"input_mode": "document", "value": "{{INPUT.document_id}}"}, "minipeek's own form")
        self.assertEqual(ip.reason('{"error": {"message": "Not here."}}'), "Not here.")
        self.assertEqual((ip.reason('{"detail": "gone"}'), ip.reason("<html>")), ("gone", "<html>"))

    def test_a_phone_says_what_is_a_screenshot_and_what_is_a_selfie(self):
        from PIL import Image
        def save(name, tag, value):
            ex = Image.Exif(); ex.get_ifd(0x8769)[tag] = value
            Image.new("RGB", (40, 30), (len(name), 80, 90)).save(os.path.join(self.dir, name), exif=ex)
        save("IMG_1.JPG", 0x9286, b"ASCII\0\0\0Screenshot"); save("IMG_22.JPG", 0xA434, "iPhone 12 mini front camera 2.71mm f/2.2"); save("IMG_333.JPG", 0xA434, "iPhone 12 mini back camera")
        self.assertEqual(self.go()[1]["indexed"], 3)
        self.assertEqual({m["file_name"]: m.get("kind") for m in self.s.up.values()}, {"IMG_1.JPG": "screenshot", "IMG_22.JPG": "selfie", "IMG_333.JPG": None})
        self.assertTrue(all(set(m) <= set(ip.FIELDS) for m in self.s.up.values()), "only the library's own fields are sent")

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
