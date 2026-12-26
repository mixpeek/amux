#!/usr/bin/env python3
"""Index a folder of photos and videos into a Photos library, on minipeek or Mixpeek.

    PHOTOS_API_KEY=... import_photos.py --endpoint URL --namespace NS --dir FOLDER --home DIR

amux runs this for the Photos tab (POST /api/photos/import). It works the same on both: they take the same calls.
For each file it reads the date, place and size (Google Takeout's .json beside the file, else EXIF, else the
container), makes a JPEG of at most 1024 px (a video: up to 6 frames), uploads that, and submits a batch every
so many files. Originals never leave this machine. Zip files with photos in them, as Google Takeout makes, are unpacked
first, all of them before any photo is read: Google can put a photo and its .json in different parts.

The two differ in what a request costs. minipeek is free and says nothing while a batch runs, so its batches are
small. Mixpeek bills every batch at least $0.05 and allows a new account few requests a minute, so there 100 pictures
share one upload and one confirm call and a batch is large; it reports progress within one. (Its bulk object call
would be simpler and needs a paid plan.)

<home>/status.json is rewritten as it goes; the tab draws its progress from it. <home>/index.jsonl keeps one row per
indexed file, so a second run skips what is done and a stopped run resumes. Exit 0 done, 1 could not run, 3 stopped.
"""
import argparse, hashlib, io, json, os, re, shutil, signal, subprocess, sys, tempfile, time, urllib.error, urllib.request, zipfile
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime

PHOTO = {".jpg", ".jpeg", ".png", ".webp", ".gif", ".heic", ".heif", ".tif", ".tiff", ".bmp"}
VIDEO = {".mp4", ".mov", ".m4v", ".avi", ".mkv", ".webm", ".3gp", ".mts", ".mpg", ".mpeg"}
SIDE, FRAMES = 1024, 6
BATCH = {"minipeek": 16, "mixpeek": 500}  # files
BULK = 100  # pictures in one upload call, the most Mixpeek takes
# px_width, not width: Mixpeek's image_extractor writes its own empty width and height over fields of those names.
FIELDS = {"photo_id": "string", "media_type": "string", "taken_at": "number", "px_width": "number", "px_height": "number",
          "duration_s": "number", "latitude": "number", "longitude": "number", "file_name": "string", "camera": "string",
          "description": "string", "kind": "string", "frame_at": "number"}
EXTRACTOR = "image_extractor"  # SigLIP base, the same model on both
# Below this nothing is a match at all. It is only a floor: amux keeps what is close to the best match of each search
# (photos_query.rs, near_best), since one word scores far lower than a sentence about the same photo. The first cutoff
# was fitted on sentences and "dog" found none of a real library's dogs (2026-12-25).
MIN_SCORE = 0.03
OURS = "amux_photos"  # scripts/photos/amux_photos.py, on a minipeek that has it: better search, and labels for Things
# extractor: (its vector, the score below which a photo does not show what was asked for)
VECTORS = {EXTRACTOR: ("google_siglip_base_v1", MIN_SCORE), OURS: ("photo_vec", 0.075)}
DONE = {"COMPLETED", "COMPLETED_WITH_ERRORS", "FAILED", "CANCELED", "CANCELLED"}


class Refused(Exception):
    """The instance said no, or did not answer (code 0)."""
    def __init__(self, code, why):
        super().__init__(f"The library's instance answered HTTP {code}: {why}" if code else f"The library's instance gave {why}")
        self.code, self.most = code, None


def too_big(text):
    """The most this account may send at once, when a rate limit is really about the size of the call: Mixpeek's free
    plan takes 50 uploads at a time and answers 100 with "retry in 60 s", which no wait can satisfy."""
    try:
        d = json.loads(text)["error"]["details"]
        return d["limit"] if 0 < d["limit"] < d["batch_size"] else None
    except (ValueError, KeyError, TypeError):
        return None


def retry_after(text, headers):
    try:
        return float(json.loads(text)["error"]["details"]["retry_after_seconds"])
    except (ValueError, KeyError, TypeError):
        pass
    try:
        return float(headers.get("Retry-After"))
    except (TypeError, ValueError):
        return None


def reason(text):
    """The sentence in an error body: Mixpeek's error.message, FastAPI's detail, else the body."""
    try:
        d = json.loads(text)
        text = (d.get("error") or {}).get("message") if isinstance(d.get("error"), dict) else d.get("detail") or d.get("message") or text
    except (ValueError, AttributeError):
        pass
    return str(text)[:300]


class Stopped(Exception):
    pass


class Api:
    provider = "minipeek"
    most = BULK  # pictures in one call; fewer once the instance has said so

    def __init__(self, endpoint, namespace, key, tick=lambda **k: None):
        self.base, self.ns, self.key, self.tick = endpoint.rstrip("/"), namespace, key, tick

    def send(self, method, url, data=None, headers=None):
        attempt = waits = 0
        while True:
            try:
                with urllib.request.urlopen(urllib.request.Request(url, data=data, method=method, headers=headers or {}), timeout=180) as r:
                    return r.read()
            except urllib.error.HTTPError as e:
                text = e.read().decode("utf-8", "replace")
                if e.code == 429 and too_big(text):
                    no = Refused(429, reason(text))
                    no.most = too_big(text)
                    raise no from None
                if e.code == 429 and waits < 20:  # a rate limit says how long; waiting it out is not a failed try
                    waits += 1
                    end = time.time() + min(120, retry_after(text, e.headers) or 10)
                    while time.time() < end:
                        self.tick(waiting=round(end - time.time()))
                        time.sleep(min(1, max(0, end - time.time())))
                    self.tick(waiting=None)
                    continue
                if e.code < 500 or attempt == 3:
                    raise Refused(e.code, reason(text)) from None
            except OSError as e:
                if attempt == 3:
                    raise Refused(0, f"no answer: {e}") from None
            time.sleep(2 ** attempt)
            attempt += 1

    def call(self, method, path, body=None):
        h = {"Content-Type": "application/json", "X-Namespace": self.ns}
        if self.key:
            h["Authorization"] = "Bearer " + self.key
        return json.loads(self.send(method, self.base + "/v1" + path, None if body is None else json.dumps(body).encode(), h) or b"{}")

    def has(self, path):
        try:
            self.call("GET", path)
            return True
        except Refused as e:
            if e.code == 404:
                return False
            raise

    def namespace(self, extractor=None):
        """The namespace, with the extractor in it. A new Mixpeek workspace has only its default extractor, and a
        collection that names another is refused until the namespace lists it."""
        need = {"feature_extractor_name": extractor or EXTRACTOR, "version": "v1"}
        if not self.has("/namespaces/" + self.ns):
            self.call("POST", "/namespaces", {"namespace_name": self.ns, "description": "Photos and videos.", "feature_extractors": [need]})
            # Mixpeek answers 403 for a new namespace for a few seconds.
            for wait in (1, 2, 4, 8, 15, 30, None):
                try:
                    self.call("GET", "/buckets")
                    return
                except Refused as e:
                    if e.code not in (403, 404) or wait is None:
                        raise
                    time.sleep(wait)
        have = [{k: x.get(k) for k in need} for x in self.call("GET", "/namespaces/" + self.ns).get("feature_extractors") or []]
        if have and need not in have:  # the whole list: right whether it is added to or replaced
            self.call("PATCH", "/namespaces/" + self.ns, {"feature_extractors": have + [need]})

    def prepare(self):
        """The bucket, collection and retriever a Photos library is made of; only what is missing is created."""
        self.namespace()
        if not self.has("/buckets/photos"):
            props = {k: {"type": t} for k, t in FIELDS.items()}
            self.call("POST", "/buckets", {"bucket_name": "photos", "description": "Photos and video frames, one picture each.",
                                           "bucket_schema": {"properties": {"image": {"type": "image", "required": True}, **props}}})
        if not self.has("/collections/photos"):
            bucket = self.call("GET", "/buckets/photos")["bucket_id"]
            for name in ([OURS] if self.provider == "minipeek" else []) + [EXTRACTOR]:
                try:
                    self.call("POST", "/collections", {
                        "collection_name": "photos", "description": "One document per photo or video frame.",
                        "source": {"type": "bucket", "bucket_ids": [bucket]},
                        "feature_extractor": {"feature_extractor_name": name, "version": "v1", "input_mappings": {"image": "image"},
                                              "field_passthrough": [{"source_path": k} for k in FIELDS]}})
                    break
                except Refused as e:
                    if name != OURS or e.code not in (400, 422):
                        raise
        # A library keeps the extractor it was made with: vectors of two models do not compare.
        made = self.call("GET", "/collections/photos").get("feature_extractor") or {}
        name = made.get("feature_extractor_name") or EXTRACTOR
        vector, least = VECTORS.get(name, VECTORS[EXTRACTOR])
        uri = f"mixpeek://{name}@v1/{vector}"
        if not self.has("/retrievers/photo_search"):
            self.call("POST", "/retrievers", {
                "retriever_name": "photo_search", "description": "Photos and videos for a plain-language query.",
                "collection_identifiers": ["photos"], "input_schema": {"query": {"type": "text", "required": True}},
                "stages": [{"stage_name": "find", "stage_id": "feature_search", "stage_type": "filter", "config": {
                    "stage_id": "feature_search", "parameters": {"final_top_k": 200, "searches": [
                        {"feature_uri": uri, "top_k": 200, "query": {"input_mode": "text", "value": "{{INPUT.query}}"}}]}}},
                    {"stage_name": "good_enough", "stage_id": "score_threshold", "stage_type": "filter", "config": {
                        "stage_id": "score_threshold", "parameters": {"min_score": least}}}]})
        if not self.has("/retrievers/photo_similar"):
            # A stored photo's own vector is the query. Mixpeek takes a document_ref; minipeek 0.3 ignores that, finds
            # nothing and says so to nobody, and reads the id from value.
            ask = {"input_mode": "document", "value": "{{INPUT.document_id}}"} if self.provider == "minipeek" else {
                "input_mode": "document", "document_ref": {"document_id": "{{INPUT.document_id}}",
                                                           "collection_id": self.call("GET", "/collections/photos")["collection_id"]}}
            self.call("POST", "/retrievers", {
                "retriever_name": "photo_similar", "description": "Photos that look like one already in the library.",
                "collection_identifiers": ["photos"], "input_schema": {"document_id": {"type": "text", "required": True}},
                "stages": [{"stage_name": "find", "stage_id": "feature_search", "stage_type": "filter", "config": {
                    "stage_id": "feature_search", "parameters": {"final_top_k": 40, "searches": [
                        {"feature_uri": uri, "top_k": 40, "query": ask}]}}}]})

    def all(self, path, size=200, **body):
        """Every row of a list call, page by page."""
        out = []
        while True:
            v = self.call("POST", path, {"limit": size, "offset": len(out), **body})
            rows = v.get("results") or v.get("documents") or []
            out += rows
            self.tick()
            if not rows:
                return out

    def run(self, objects, collection, tick):
        """One batch over these objects, waited for."""
        b = self.call("POST", "/buckets/photos/batches", {"object_ids": objects, "collection_ids": [collection]})["batch_id"]
        self.call("POST", f"/buckets/photos/batches/{b}/submit", {})
        pause = 1
        while True:
            v = self.call("GET", f"/buckets/photos/batches/{b}")
            state = str(v.get("status")).upper()
            if state in DONE:
                if state not in ("COMPLETED", "COMPLETED_WITH_ERRORS"):
                    raise Refused(200, str(v.get("failure_reason") or v.get("error") or f"the batch ended {state}"))
                return v
            tick(v)
            time.sleep(pause)
            pause = min(pause * 1.5, 5)

    def add(self, name, jpeg, fields):
        up = self.call("POST", "/buckets/photos/uploads", {"filename": name, "content_type": "image/jpeg", "file_size_bytes": len(jpeg),
                                                           "blob_property": "image", "skip_duplicates": False, "object_metadata": fields})
        self.send("PUT", up["presigned_url"], jpeg, {"Content-Type": "image/jpeg"})
        got = self.call("POST", f"/buckets/photos/uploads/{up['upload_id']}/confirm", {})
        if not got.get("object_id"):
            raise Refused(200, f"the upload made no object: {got.get('message')}")
        return got["object_id"]

    def reserve(self, rows):
        return self.call("POST", "/buckets/photos/uploads/batch", {"uploads": [
            {"filename": f"{f['photo_id']}-{f.get('frame_at', 0)}.jpg", "content_type": "image/jpeg", "file_size_bytes": len(j),
             "blob_property": "image", "skip_duplicates": False, "object_metadata": f} for j, f in rows]})["uploads"]

    def add_many(self, rows):
        """Up to BULK rows of (jpeg, fields) -> (object id, None) or (None, why not) for each, in order."""
        if len(rows) > self.most:
            return [got for i in range(0, len(rows), self.most) for got in self.add_many(rows[i:i + self.most])]
        try:
            ups = self.reserve(rows)
        except Refused as e:
            if not e.most or e.most >= len(rows):
                raise
            self.most = e.most
            return self.add_many(rows)
        if len(ups) != len(rows):
            raise Refused(200, f"{len(rows)} uploads were asked for and {len(ups)} came back")
        with ThreadPoolExecutor(6) as pool:  # straight to storage, which the request limit does not count
            list(pool.map(lambda x: self.send("PUT", x[0]["presigned_url"], x[1][0], {"Content-Type": "image/jpeg"}), zip(ups, rows)))
        t = self.call("POST", "/buckets/photos/uploads/confirm/batch", {"confirmations": [
            {"upload_id": u["upload_id"], "file_size_bytes": len(j)} for u, (j, _) in zip(ups, rows)]})
        pause, end = 1, time.time() + 600
        while True:
            t = self.call("GET", "/tasks/" + t["task_id"])
            if str(t.get("status")).upper() in DONE:
                break
            if time.time() > end:
                raise Refused(200, "the uploads were still being confirmed after 10 minutes")
            self.tick()
            time.sleep(pause)
            pause = min(pause * 1.5, 5)
        made = {o.get("upload_id"): o.get("object_id") for o in t.get("outputs") or [] if isinstance(o, dict)}
        bad = {o.get("upload_id"): str(o.get("error") or o)[:200] for o in (t.get("additional_data") or {}).get("failed_uploads") or [] if isinstance(o, dict)}
        return [(made[u["upload_id"]], None) if made.get(u["upload_id"]) else (None, bad.get(u["upload_id"]) or t.get("error") or "the upload was not confirmed") for u in ups]


def number(x):
    return x if isinstance(x, (int, float)) and x == x else None


def sidecar(path):
    """Google Takeout's facts for a file. It cuts long names ('x.jpg.supplemental-metad.json') and moves a copy's
    number ('x(1).jpg' has 'x.jpg.supplemental-metadata(1).json'), and an edited copy shares its original's."""
    folder, name = os.path.split(path)
    stem, ext = os.path.splitext(name)
    copy = re.search(r"\(\d+\)$", stem)
    n = copy.group(0) if copy else ""
    names = [name, re.sub(r"-edited$", "", stem) + ext]
    if n:
        names = [stem[: -len(n)] + ext] + names
    full = [b + s + (n if i == 0 else "") + ".json" for i, b in enumerate(names) for s in (".supplemental-metadata", "")] + [name + ".json", stem + ".json"]
    listing = sidecar.seen.get(folder)
    if listing is None:
        listing = sidecar.seen[folder] = {f for f in os.listdir(folder) if f.endswith(".json")}
        if len(sidecar.seen) > 50:
            sidecar.seen = {folder: listing}
    hit = next((f for f in full if f in listing), None)
    if not hit:  # a cut name: the longest .json whose name begins this file's full sidecar name
        want = names[0] + ".supplemental-metadata"
        cut = [f for f in listing if (b := f[:-5][: -len(n)] if n and f[:-5].endswith(n) else f[:-5]) and len(b) >= 40 and want.startswith(b) and bool(n) == f[:-5].endswith(")")]
        hit = max(cut, key=len, default=None)
    if not hit:
        return {}
    try:
        with open(os.path.join(folder, hit), encoding="utf-8") as f:
            d = json.load(f)
    except (OSError, ValueError):
        return {}
    if not isinstance(d, dict):
        return {}
    out = {}
    try:
        out["taken_at"] = int((d.get("photoTakenTime") or {})["timestamp"]) * 1000
    except (KeyError, TypeError, ValueError):
        pass
    g = d.get("geoData") or {}
    if g.get("latitude") or g.get("longitude"):  # 0,0 is how Takeout writes "no place"
        out["latitude"], out["longitude"] = number(g.get("latitude")), number(g.get("longitude"))
    if d.get("description"):
        out["description"] = str(d["description"])[:2000]
    return out
sidecar.seen = {}


def run(args):
    return subprocess.run(args, capture_output=True, timeout=300, stdin=subprocess.DEVNULL)


def when(text):
    """'2024:06:10 12:00:00' has no zone: read as this machine's."""
    try:
        t = datetime.strptime(str(text).strip("\0 ")[:19], "%Y:%m:%d %H:%M:%S").timestamp() * 1000
        return int(t) if t > 0 else None
    except (ValueError, OverflowError):
        return None


def photo(path):
    """(facts, [(None, jpeg)]) for a photo."""
    try:
        from PIL import Image, ImageOps
    except ImportError:
        return photo_sips(path)
    try:
        import pillow_heif
        pillow_heif.register_heif_opener()
    except ImportError:
        if path.lower().endswith((".heic", ".heif")):
            return photo_sips(path)
    with Image.open(path) as im:
        ex = im.getexif()
        sub, gps = ex.get_ifd(0x8769), ex.get_ifd(0x8825)
        facts = {"taken_at": when(sub.get(0x9003) or ex.get(0x0132) or ""),
                 "camera": " ".join(str(ex.get(t) or "").strip("\0 ") for t in (0x010F, 0x0110)).strip()[:80] or None,
                 "marked": "screenshot" in str(sub.get(0x9286) or "").lower(),
                 "front": "front" in str(sub.get(0xA434) or "").lower()}
        try:
            deg = lambda v: float(v[0]) + float(v[1]) / 60 + float(v[2]) / 3600
            lat, lon = deg(gps[2]) * (-1 if gps.get(1) == "S" else 1), deg(gps[4]) * (-1 if gps.get(3) == "W" else 1)
            if lat == lat and lon == lon and (lat or lon):
                facts["latitude"], facts["longitude"] = lat, lon
        except (KeyError, TypeError, ZeroDivisionError, IndexError, ValueError):
            pass
        turned = ex.get(0x0112) in (5, 6, 7, 8)
        facts["px_width"], facts["px_height"] = im.size[::-1] if turned else im.size
        im.draft("RGB", (SIDE * 2, SIDE * 2))
        im = ImageOps.exif_transpose(im).convert("RGB")
        im.thumbnail((SIDE, SIDE))
        out = io.BytesIO()
        im.save(out, "JPEG", quality=85)
    return facts, [(None, out.getvalue())]


def photo_sips(path):
    with tempfile.TemporaryDirectory() as t:
        out = os.path.join(t, "o.jpg")
        try:
            r = run(["/usr/bin/sips", "-Z", str(SIDE), "-s", "format", "jpeg", path, "--out", out])
            info = run(["/usr/bin/sips", "-g", "pixelWidth", "-g", "pixelHeight", "-g", "creation", path]).stdout.decode("utf-8", "replace")
        except FileNotFoundError:
            raise ValueError("this Python cannot read pictures: pip install pillow pillow-heif") from None
        if not os.path.exists(out):
            raise ValueError((r.stderr or r.stdout).decode("utf-8", "replace").strip()[:200] or "the picture could not be read")
        g = dict(re.findall(r"(\w+): (.+)", info))
        with open(out, "rb") as f:
            return {"taken_at": when(g.get("creation", "")), "px_width": int(g.get("pixelWidth") or 0) or None, "px_height": int(g.get("pixelHeight") or 0) or None}, [(None, f.read())]


def video(path):
    """(facts, [(second, jpeg)...]) for a video: frames spread evenly, away from its ends."""
    p = json.loads(run(["ffprobe", "-v", "error", "-show_format", "-show_streams", "-of", "json", path]).stdout or b"{}")
    v = next((s for s in p.get("streams", []) if s.get("codec_type") == "video"), None)
    if not v:
        raise ValueError("the file has no video in it")
    dur = float(p.get("format", {}).get("duration") or v.get("duration") or 0)
    turn = next((int(d["rotation"]) for d in v.get("side_data_list", []) if "rotation" in d), 0)
    w, h = v.get("width"), v.get("height")
    facts = {"px_width": h if turn % 180 else w, "px_height": w if turn % 180 else h, "duration_s": round(dur, 2)}
    tags = {k.lower(): t for k, t in p.get("format", {}).get("tags", {}).items()}
    try:
        t = datetime.fromisoformat(tags.get("creation_time", "").replace("Z", "+00:00"))
        facts["taken_at"] = int(t.timestamp() * 1000) if t.year > 1971 else None
    except ValueError:
        pass
    m = re.match(r"([+-]\d+\.\d+)([+-]\d+\.\d+)", tags.get("com.apple.quicktime.location.iso6709") or tags.get("location") or "")
    if m:
        facts["latitude"], facts["longitude"] = float(m[1]), float(m[2])
    n = max(1, min(FRAMES, int(dur // 4) + 1))
    out = []
    for i in range(n):
        at = dur * (i + 0.5) / n
        r = run(["ffmpeg", "-v", "error", "-threads", "2", "-ss", f"{at:.2f}", "-i", path, "-frames:v", "1", "-vf",
                 f"scale='min({SIDE},iw)':'min({SIDE},ih)':force_original_aspect_ratio=decrease", "-f", "image2pipe", "-c:v", "mjpeg", "-q:v", "4", "-"])
        if r.stdout:
            out.append((round(at, 2), r.stdout))
    if not out:
        raise ValueError(r.stderr.decode("utf-8", "replace").strip()[:200] or "no frame could be read")
    return facts, out


def identity(path):
    """The file's own id, the same in every library. A large file is known by its size and its two ends."""
    size, h = os.path.getsize(path), hashlib.sha256()
    with open(path, "rb") as f:
        if size <= 32 << 20:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
        else:
            h.update(str(size).encode()); h.update(f.read(4 << 20)); f.seek(-(4 << 20), 2); h.update(f.read())
    return h.hexdigest()[:24]


def kind(path, facts):
    """What the file itself says it is. An iPhone names a screenshot IMG_1234.PNG and marks it inside."""
    if facts.get("marked") or re.search(r"screen.?(shot|recording|capture)", os.path.basename(path), re.I):
        return "screenshot"
    return "selfie" if facts.get("front") else None


def percent(batch):
    """How far a running batch is, where the instance says (Mixpeek's BatchProgress, in the batch or in its tiers)."""
    found = [batch.get("progress")] + [t.get("progress") or t.get("performance") for t in batch.get("tier_tasks") or []]
    got = [p["percent"] for p in found if isinstance(p, dict) and isinstance(p.get("percent"), (int, float))]
    return round(min(100, got[0])) if got else None


class Status:
    """What the tab draws. Written at most twice a second, and always when a phase ends."""
    def __init__(self, home, **first):
        self.path, self.last = os.path.join(home, "status.json"), 0
        self.d = {"state": "running", "phase": "scanning", "found": 0, "done": 0, "indexed": 0, "skipped": 0, "failed": 0, "failures": [],
                  "current": None, "eta_s": None, "started": time.time(), "pid": os.getpid(), "error": None, **first}
        self.write(True)

    def write(self, force=False, **k):
        self.d.update(k)
        if not force and time.time() - self.last < 0.5:
            return
        self.last = self.d["updated"] = time.time()
        with open(self.path + ".tmp", "w") as f:
            json.dump(self.d, f)
        os.replace(self.path + ".tmp", self.path)

    def fail(self, name, why):
        self.d["failed"] += 1
        self.d["failures"] = (self.d["failures"] + [{"file": name, "error": str(why)[:300]}])[-100:]


def quote(api, st, batch):
    """Mixpeek's own price for a batch, shown on the page, and refused here when the library's budget cannot cover it:
    said before anything is indexed, not found out half way."""
    try:
        usd = float(api.call("POST", f"/buckets/photos/batches/{batch}/estimate-cost", {})["estimated_usd"])
        left = (api.call("GET", "/namespaces/" + api.ns).get("budget") or {}).get("headroom_monthly_usd")
    except (Refused, KeyError, TypeError, ValueError):
        return  # no estimate is no reason to stop: Mixpeek holds its own limits
    if isinstance(left, (int, float)) and usd > left:
        raise ValueError(f"Mixpeek wants ${usd:.2f} for this and the library has ${left:.2f} of its monthly budget left. Raise the budget in Mixpeek Studio, or add fewer photos.")
    st.write(True, cost_usd=round((st.d.get("cost_usd") or 0) + usd, 2))


UNPACKED = "Unpacked by amux"


def unpack(folder, st, stop):
    """Every zip of photos under this folder, into one tree beside them. A file already there whole is left alone, so a
    stopped run carries on. The zips are kept."""
    found, parts = [], {}
    for root, dirs, files in os.walk(folder):
        dirs[:] = sorted(d for d in dirs if not d.startswith(".") and d != UNPACKED)
        for f in sorted(files):
            if re.match(r"takeout-.*\.zip\.(crdownload|download|part)$", f, re.I) or re.match(r"takeout-.*\.(crdownload|part)$", f, re.I):
                raise ValueError(f"{f} is still downloading. Add the folder again when every part has arrived.")
            if f.lower().endswith(".zip") and not f.startswith("."):
                found.append(os.path.join(root, f))
                m = re.match(r"(takeout-.+-)(\d{3})\.zip$", f, re.I)
                if m:
                    parts.setdefault(m[1], set()).add(int(m[2]))
    for name, have in parts.items():  # the last part's number is not known, a hole before it is
        lost = sorted(set(range(1, max(have) + 1)) - have)
        if lost:
            raise ValueError(f"Part {', '.join(map(str, lost))} of {name.rstrip('-')} is missing. Without it some photos would have no date. Download it, then add the folder again.")
    work, need, to = [], 0, os.path.realpath(os.path.join(folder, UNPACKED))
    for path in found:
        try:
            with zipfile.ZipFile(path) as z:
                rows = [i for i in z.infolist() if not i.is_dir() and os.path.splitext(i.filename)[1].lower() in PHOTO | VIDEO | {".json"}]
        except (zipfile.BadZipFile, OSError) as e:
            raise ValueError(f"{os.path.basename(path)} is damaged or incomplete ({e}). Download it again.") from None
        if not any(os.path.splitext(i.filename)[1].lower() != ".json" or i.filename.startswith("Takeout/") for i in rows):
            continue
        for i in rows:
            out = os.path.realpath(os.path.join(to, i.filename))
            if not out.startswith(to + os.sep):
                continue  # a name that climbs out of the folder
            if not (os.path.exists(out) and os.path.getsize(out) == i.file_size):
                work.append((path, i.filename, out))
                need += i.file_size
    free = shutil.disk_usage(folder).free
    if need > free - (1 << 30):
        raise ValueError(f"Unpacking needs {need / 1e9:.1f} GB and this disk has {free / 1e9:.1f} GB free. Move the zip files to a larger disk.")
    st.write(True, phase="unpacking", found=len(work), done=0)
    z, at = None, None
    try:
        for n, (path, name, out) in enumerate(work):
            if stop["now"]:
                raise Stopped()
            if at != path:
                if z:
                    z.close()
                z, at = zipfile.ZipFile(path), path
            st.write(done=n, current=os.path.basename(name))
            os.makedirs(os.path.dirname(out), exist_ok=True)
            try:
                with z.open(name) as src, open(out + ".part", "wb") as dst:
                    shutil.copyfileobj(src, dst, 1 << 20)
            except (zipfile.BadZipFile, EOFError) as e:
                os.remove(out + ".part")
                raise ValueError(f"{os.path.basename(path)} is damaged ({e}). Download it again.") from None
            os.replace(out + ".part", out)
    finally:
        if z:
            z.close()


def scan(folder):
    out = []
    for root, dirs, files in os.walk(folder):
        dirs[:] = sorted(d for d in dirs if not d.startswith("."))
        out += [os.path.join(root, f) for f in sorted(files) if not f.startswith(".") and os.path.splitext(f)[1].lower() in PHOTO | VIDEO]
    return out


FACES, FACE_VECTOR = "face_identity_extractor", "insightface__arcface"


def load(path, empty):
    try:
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    except (OSError, ValueError):
        return empty


def find_people(api, st, home, stop):
    """Faces in every picture of the library, then who is who, in people.json. A picture is sent once: Mixpeek
    looks again, and bills again, at one it found no face in. The names stay in people-edits.json here and are never sent."""
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))  # -I leaves it off; it is amux's own folder
    import people
    st.write(True, phase="preparing")
    api.namespace(FACES)
    if not api.has("/collections/faces"):
        api.call("POST", "/collections", {
            "collection_name": "faces", "description": "One document per face, for People.",
            "source": {"type": "bucket", "bucket_ids": [api.call("GET", "/buckets/photos")["bucket_id"]]},
            "feature_extractor": {"feature_extractor_name": FACES, "version": "v1", "input_mappings": {"image": "image"},
                                  "field_passthrough": [{"source_path": "photo_id"}]}})
    faces_in = api.call("GET", "/collections/faces")["collection_id"]
    rows = api.all("/buckets/photos/objects/list")
    objects, sizes = [o["object_id"] for o in rows], {o.get("photo_id"): (o.get("px_width"), o.get("px_height")) for o in rows}
    if not objects:
        raise ValueError("There are no photos in this library yet.")
    out, edits = os.path.join(home, "people.json"), load(os.path.join(home, "people-edits.json"), {})
    sent_file = os.path.join(home, "people-sent.json")
    sent = set(load(sent_file, []))
    objects, size = [o for o in objects if o not in sent], BATCH["mixpeek"]
    st.write(True, phase="faces", found=len(objects))
    for i in range(0, len(objects), size):
        if stop["now"]:
            raise Stopped()
        part = objects[i:i + size]
        api.run(part, faces_in, lambda v: st.write(batch_percent=percent(v)))
        sent.update(part)
        with open(sent_file + ".part", "w", encoding="utf-8") as f:
            json.dump(sorted(sent), f)
        os.replace(sent_file + ".part", sent_file)
        st.write(True, done=i + len(part), batch_percent=None)
    st.write(True, phase="grouping")
    faces = {}
    for d in api.all("/collections/faces/documents/list", return_vectors=True):
        v, b, (w, h) = d.get(FACE_VECTOR), d.get("bbox") or {}, sizes.get(d.get("photo_id"), (None, None))
        if not v or not d.get("photo_id"):
            continue
        box = None
        if w and h and all(k in b for k in ("x1", "y1", "x2", "y2")):
            shrunk = min(1, SIDE / max(w, h))  # the box is on the preview that was sent
            box = [round(min(1, max(0, b[k] / (n * shrunk))), 4) for k, n in (("x1", w), ("y1", h), ("x2", w), ("y2", h))]
        faces[d["document_id"]] = {"id": d["document_id"], "photo_id": d["photo_id"], "vector": v, "quality": d.get("quality_score"), "box": box}
    before = load(out, {}).get("groups") or {}
    groups = people.carry(people.group(faces.values(), joined=edits.get("joined") or []), before)
    with open(out + ".part", "w", encoding="utf-8") as f:
        json.dump({"people": people.describe(groups, faces), "groups": groups, "faces": len(faces), "at": time.time()}, f)
    os.replace(out + ".part", out)


def main():
    a = argparse.ArgumentParser()
    for n in ("endpoint", "namespace", "home"):
        a.add_argument("--" + n, required=True)
    what = a.add_mutually_exclusive_group(required=True)
    what.add_argument("--dir")
    what.add_argument("--people", action="store_true")
    a.add_argument("--provider", choices=list(BATCH), default="minipeek")
    a = a.parse_args()
    os.makedirs(a.home, exist_ok=True)
    st = Status(a.home, dir=a.dir, namespace=a.namespace, job="people" if a.people else "import")
    stop = {"now": False}
    signal.signal(signal.SIGTERM, lambda *_: stop.update(now=True))
    api = Api(a.endpoint, a.namespace, os.environ.get("PHOTOS_API_KEY"), st.write)
    api.provider = a.provider
    bulk, size = a.provider == "mixpeek", BATCH[a.provider]
    index_path = os.path.join(a.home, "index.jsonl")
    done = set()
    if os.path.exists(index_path):
        with open(index_path, encoding="utf-8") as f:
            for line in f:
                try:
                    done.add(json.loads(line)["photo_id"])
                except (ValueError, KeyError):
                    continue  # a line cut by a crash: that file is indexed again
    waiting, objects, unsent, lost, rates = [], [], [], {}, {"t": time.time(), "n": 0}

    def send(at_least=1):
        """The pictures read so far, as objects, a full call at a time."""
        while len(unsent) >= at_least:
            part = unsent[:BULK]
            for (_, f), (oid, why) in zip(part, api.add_many(part)):
                if oid:
                    objects.append((oid, f["photo_id"]))
                else:
                    lost[f["photo_id"]] = why
            del unsent[:BULK]

    def flush(index):
        """Submit what was uploaded and wait for it, so 'indexed' means searchable."""
        send()
        for row in [w for w in waiting if not any(pid == w["photo_id"] for _, pid in objects)]:
            st.fail(os.path.basename(row["path"]), lost.get(row["photo_id"], "it was not uploaded"))
            waiting.remove(row)
        if not objects:
            return
        st.write(True, phase="indexing", batch_percent=None, eta_s=None)
        # Named, or the batch would run every collection on this bucket: faces cost extra and are asked for on their own.
        b = api.call("POST", "/buckets/photos/batches", {"object_ids": [o for o, _ in objects], "collection_ids": [photos_in]})
        if bulk:
            quote(api, st, b["batch_id"])
        api.call("POST", f"/buckets/photos/batches/{b['batch_id']}/submit", {})
        pause = 0.3
        while True:
            v = api.call("GET", f"/buckets/photos/batches/{b['batch_id']}")
            if str(v.get("status")).upper() in DONE:
                break
            st.write(batch_percent=percent(v))
            time.sleep(pause)
            pause = min(pause * 1.5, 5)
        bad = {f.get("object_id"): f.get("error") or "no reason given" for f in v.get("failed_objects") or []}
        whole = str(v.get("status")).upper() not in ("COMPLETED", "COMPLETED_WITH_ERRORS") or (not bad and v.get("documents_written") == 0)
        for row in waiting:
            errs = [bad[o] for o, pid in objects if pid == row["photo_id"] and o in bad]
            mine = sum(pid == row["photo_id"] for _, pid in objects)
            if whole or len(errs) == mine:
                st.fail(os.path.basename(row["path"]), errs[0] if errs else str(v.get("failure_reason") or v.get("error") or f"the batch ended {v.get('status')} and wrote nothing"))
            else:
                index.write(json.dumps(row) + "\n")
                done.add(row["photo_id"])
                st.d["indexed"] += 1
        index.flush()
        waiting.clear(); objects.clear()
        st.write(True, phase="reading", batch_percent=None)

    try:
        if a.people:
            find_people(api, st, a.home, stop)
            st.write(True, state="done", phase="done", batch_percent=None, finished=time.time())
            return 0
        unpack(a.dir, st, stop)
        files = scan(a.dir)
        st.write(True, found=len(files), done=0, phase="preparing")
        if not files:
            raise ValueError("There are no photos or videos in this folder.")
        api.prepare()
        photos_in = api.call("GET", "/collections/photos")["collection_id"]
        st.write(True, phase="reading")
        with open(index_path, "a", encoding="utf-8") as index:
            for i, path in enumerate(files):
                if stop["now"]:
                    raise Stopped()
                name = os.path.basename(path)
                left = len(files) - i
                eta = (time.time() - rates["t"]) / rates["n"] * left if rates["n"] >= 5 else None
                st.write(current=name, done=i, eta_s=eta and round(eta))
                try:
                    pid = identity(path)
                    if pid in done or any(w["photo_id"] == pid for w in waiting):
                        st.d["skipped"] += 1
                        continue
                    is_video = os.path.splitext(path)[1].lower() in VIDEO
                    facts, pics = video(path) if is_video else photo(path)
                    facts.update(sidecar(path))
                    fields = {k: v for k, v in {**facts, "photo_id": pid, "media_type": "video" if is_video else "photo", "file_name": name,
                                                "kind": kind(path, facts)}.items() if v is not None and k in FIELDS}
                    rows = [(jpeg, {**fields, **({} if at is None else {"frame_at": at})}) for at, jpeg in pics]
                    mine = [] if bulk else [(api.add(f"{pid}-{n}.jpg", *row), pid) for n, row in enumerate(rows)]
                except Refused:
                    raise  # the instance, not this file: the next one would fail the same way
                except Exception as e:  # noqa: BLE001 - one unreadable file is named and the rest go on
                    st.fail(name, e)
                    continue
                objects += mine
                waiting.append({"photo_id": pid, "path": path, "media_type": fields["media_type"]})
                rates["n"] += 1
                if bulk:
                    unsent += rows
                    send(BULK)
                if len(waiting) >= size:
                    flush(index)
            flush(index)
        st.write(True, state="done", phase="done", done=len(files), current=None, eta_s=None, finished=time.time())
        return 0
    except Stopped:
        st.write(True, state="stopped", current=None, eta_s=None, finished=time.time())
        return 3
    except Exception as e:  # noqa: BLE001 - said on the page, with the run's counts kept
        st.write(True, state="failed", current=None, eta_s=None, error=str(e)[:500], finished=time.time())
        print(f"import failed: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
