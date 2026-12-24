#!/usr/bin/env python3
"""Index a folder of photos and videos into a Photos library, on minipeek or Mixpeek.

    PHOTOS_API_KEY=... import_photos.py --endpoint URL --namespace NS --dir FOLDER --home DIR

amux runs this for the Photos tab (POST /api/photos/import). It works the same on both: they take the same calls.
For each file it reads the date, place and size (Google Takeout's .json beside the file, else EXIF, else the
container), makes a JPEG of at most 1024 px (a video: up to 6 frames), uploads that, and submits a batch every
BATCH files. Originals never leave this machine.

<home>/status.json is rewritten as it goes; the tab draws its progress from it. <home>/index.jsonl keeps one row per
indexed file, so a second run skips what is done and a stopped run resumes. Exit 0 done, 1 could not run, 3 stopped.
"""
import argparse, hashlib, io, json, os, re, signal, subprocess, sys, tempfile, time, urllib.error, urllib.request
from datetime import datetime

PHOTO = {".jpg", ".jpeg", ".png", ".webp", ".gif", ".heic", ".heif", ".tif", ".tiff", ".bmp"}
VIDEO = {".mp4", ".mov", ".m4v", ".avi", ".mkv", ".webm", ".3gp", ".mts", ".mpg", ".mpeg"}
SIDE, FRAMES, BATCH = 1024, 6, 16
FIELDS = {"photo_id": "string", "media_type": "string", "taken_at": "number", "width": "number", "height": "number",
          "duration_s": "number", "latitude": "number", "longitude": "number", "file_name": "string", "camera": "string",
          "description": "string", "kind": "string", "frame_at": "number"}
URI = "mixpeek://multimodal_extractor@v1/vertex_multimodal_embedding"
DONE = {"COMPLETED", "COMPLETED_WITH_ERRORS", "FAILED", "CANCELED", "CANCELLED"}


class Refused(Exception):
    """The instance answered and said no."""


class Stopped(Exception):
    pass


class Api:
    def __init__(self, endpoint, namespace, key):
        self.base, self.ns, self.key = endpoint.rstrip("/"), namespace, key

    def send(self, method, url, data=None, headers=None):
        for attempt in range(4):
            try:
                with urllib.request.urlopen(urllib.request.Request(url, data=data, method=method, headers=headers or {}), timeout=180) as r:
                    return r.read()
            except urllib.error.HTTPError as e:
                text = e.read().decode("utf-8", "replace")[:300]
                if e.code != 429 and e.code < 500 or attempt == 3:
                    raise Refused(f"HTTP {e.code}: {text}") from None
            except OSError as e:
                if attempt == 3:
                    raise Refused(f"no answer: {e}") from None
            time.sleep(2 ** attempt)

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
            if "HTTP 404" in str(e):
                return False
            raise

    def prepare(self):
        """The bucket, collection and retriever a Photos library is made of; only what is missing is created."""
        if not self.has("/buckets/photos"):
            props = {k: {"type": t} for k, t in FIELDS.items()}
            self.call("POST", "/buckets", {"bucket_name": "photos", "description": "Photos and video frames, one picture each.",
                                           "bucket_schema": {"properties": {"image": {"type": "image", "required": True}, **props}}})
        if not self.has("/collections/photos"):
            self.call("POST", "/collections", {
                "collection_name": "photos", "description": "One document per photo or video frame.",
                "source": {"type": "bucket", "bucket_ids": [self.call("GET", "/buckets/photos")["bucket_id"]]},
                "feature_extractor": {"feature_extractor_name": "multimodal_extractor", "version": "v1", "input_mappings": {"image": "image"},
                                      "field_passthrough": [{"source_path": k} for k in FIELDS],
                                      "parameters": {"run_multimodal_embedding": True}}})
        if not self.has("/retrievers/photo_search"):
            self.call("POST", "/retrievers", {
                "retriever_name": "photo_search", "description": "Photos and videos for a plain-language query.",
                "collection_identifiers": ["photos"], "input_schema": {"query": {"type": "text", "required": True}},
                "stages": [{"stage_name": "find", "stage_id": "feature_search", "stage_type": "filter", "config": {
                    "stage_id": "feature_search", "parameters": {"final_top_k": 200, "searches": [
                        {"feature_uri": URI, "top_k": 200, "query": {"input_mode": "text", "value": "{{INPUT.query}}"}}]}}}]})

    def add(self, name, jpeg, fields):
        up = self.call("POST", "/buckets/photos/uploads", {"filename": name, "content_type": "image/jpeg", "file_size_bytes": len(jpeg),
                                                           "blob_property": "image", "skip_duplicates": False, "object_metadata": fields})
        self.send("PUT", up["presigned_url"], jpeg, {"Content-Type": "image/jpeg"})
        got = self.call("POST", f"/buckets/photos/uploads/{up['upload_id']}/confirm", {})
        if not got.get("object_id"):
            raise Refused(f"the upload made no object: {got.get('message')}")
        return got["object_id"]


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
                 "camera": " ".join(str(ex.get(t) or "").strip("\0 ") for t in (0x010F, 0x0110)).strip()[:80] or None}
        try:
            deg = lambda v: float(v[0]) + float(v[1]) / 60 + float(v[2]) / 3600
            lat, lon = deg(gps[2]) * (-1 if gps.get(1) == "S" else 1), deg(gps[4]) * (-1 if gps.get(3) == "W" else 1)
            if lat == lat and lon == lon and (lat or lon):
                facts["latitude"], facts["longitude"] = lat, lon
        except (KeyError, TypeError, ZeroDivisionError, IndexError, ValueError):
            pass
        turned = ex.get(0x0112) in (5, 6, 7, 8)
        facts["width"], facts["height"] = im.size[::-1] if turned else im.size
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
            return {"taken_at": when(g.get("creation", "")), "width": int(g.get("pixelWidth") or 0) or None, "height": int(g.get("pixelHeight") or 0) or None}, [(None, f.read())]


def video(path):
    """(facts, [(second, jpeg)...]) for a video: frames spread evenly, away from its ends."""
    p = json.loads(run(["ffprobe", "-v", "error", "-show_format", "-show_streams", "-of", "json", path]).stdout or b"{}")
    v = next((s for s in p.get("streams", []) if s.get("codec_type") == "video"), None)
    if not v:
        raise ValueError("the file has no video in it")
    dur = float(p.get("format", {}).get("duration") or v.get("duration") or 0)
    turn = next((int(d["rotation"]) for d in v.get("side_data_list", []) if "rotation" in d), 0)
    w, h = v.get("width"), v.get("height")
    facts = {"width": h if turn % 180 else w, "height": w if turn % 180 else h, "duration_s": round(dur, 2)}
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
    if re.search(r"screen.?(shot|recording|capture)", os.path.basename(path), re.I):
        return "screenshot"
    return None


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


def scan(folder):
    out = []
    for root, dirs, files in os.walk(folder):
        dirs[:] = sorted(d for d in dirs if not d.startswith("."))
        out += [os.path.join(root, f) for f in sorted(files) if not f.startswith(".") and os.path.splitext(f)[1].lower() in PHOTO | VIDEO]
    return out


def main():
    a = argparse.ArgumentParser()
    for n in ("endpoint", "namespace", "dir", "home"):
        a.add_argument("--" + n, required=True)
    a = a.parse_args()
    os.makedirs(a.home, exist_ok=True)
    st = Status(a.home, dir=a.dir, namespace=a.namespace)
    stop = {"now": False}
    signal.signal(signal.SIGTERM, lambda *_: stop.update(now=True))
    api = Api(a.endpoint, a.namespace, os.environ.get("PHOTOS_API_KEY"))
    index_path = os.path.join(a.home, "index.jsonl")
    done = set()
    if os.path.exists(index_path):
        with open(index_path, encoding="utf-8") as f:
            for line in f:
                try:
                    done.add(json.loads(line)["photo_id"])
                except (ValueError, KeyError):
                    continue  # a line cut by a crash: that file is indexed again
    waiting, objects, rates = [], [], {"t": time.time(), "n": 0}

    def flush(index):
        """Submit what was uploaded and wait for it, so 'indexed' means searchable."""
        if not objects:
            return
        st.write(True, phase="indexing")
        b = api.call("POST", "/buckets/photos/batches", {"object_ids": [o for o, _ in objects]})
        api.call("POST", f"/buckets/photos/batches/{b['batch_id']}/submit", {})
        pause = 0.3
        while True:
            v = api.call("GET", f"/buckets/photos/batches/{b['batch_id']}")
            if str(v.get("status")).upper() in DONE:
                break
            st.write()
            time.sleep(pause)
            pause = min(pause * 1.5, 5)
        bad = {f.get("object_id"): f.get("error") or "no reason given" for f in v.get("failed_objects") or []}
        whole = str(v.get("status")).upper() not in ("COMPLETED", "COMPLETED_WITH_ERRORS") or (not bad and v.get("documents_written") == 0)
        for row in waiting:
            errs = [bad[o] for o, pid in objects if pid == row["photo_id"] and o in bad]
            mine = sum(pid == row["photo_id"] for _, pid in objects)
            if whole or len(errs) == mine:
                st.fail(os.path.basename(row["path"]), errs[0] if errs else f"the batch ended {v.get('status')} and wrote nothing")
            else:
                index.write(json.dumps(row) + "\n")
                done.add(row["photo_id"])
                st.d["indexed"] += 1
        index.flush()
        waiting.clear(); objects.clear()
        st.write(True, phase="reading")

    try:
        files = scan(a.dir)
        st.write(True, found=len(files), phase="preparing")
        if not files:
            raise ValueError("There are no photos or videos in this folder.")
        api.prepare()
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
                                                "kind": kind(path, facts)}.items() if v is not None}
                    mine = [(api.add(f"{pid}-{n}.jpg", jpeg, {**fields, **({} if at is None else {"frame_at": at})}), pid) for n, (at, jpeg) in enumerate(pics)]
                except Refused:
                    raise  # the instance, not this file: the next one would fail the same way
                except Exception as e:  # noqa: BLE001 - one unreadable file is named and the rest go on
                    st.fail(name, e)
                    continue
                objects += mine
                waiting.append({"photo_id": pid, "path": path, "media_type": fields["media_type"]})
                rates["n"] += 1
                if len(waiting) >= BATCH:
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
