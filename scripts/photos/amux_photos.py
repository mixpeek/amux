"""amux_photos@v1: one small extractor for a personal photo library, photos and videos alike.

In:  a row with `image` or `video` (an address minipeek can read).
Out: a photo is one document; a video is one per distinct moment, at most MOMENTS. Each has
  _vectors.photo_vec  SigLIP2 base, 768 numbers; a text search is embedded by the same model's text half
  labels              words for Things, from words.json, each kept above its own cutoff
  kind                screenshot, document or selfie, else absent
  frame_at            seconds into the video
  image_url or source_video_url  the file it came from

Models are two ONNX files with 8-bit weights in AMUX_PHOTOS_MODEL (photo.int8.onnx, text.int8.onnx, tokenizer.json,
words.json). Needs onnxruntime, numpy, pillow and tokenizers below 1.0 (1.0 has no encode). No torch. Weights: google/siglip2-base-patch16-224, Apache 2.0.
"""
import io
import json
import os
import subprocess
from functools import lru_cache
from pathlib import Path

import numpy as np

MOMENTS, LOOK = 6, 24  # moments kept from a video, and frames looked at to find them
SAME = 0.88            # two frames at least this alike show one moment (a first guess: measure on real videos)
HERE = Path(os.environ.get("AMUX_PHOTOS_MODEL") or Path(__file__).resolve().parent)
KINDS = {"screenshot": ["a screenshot of a phone app", "a screenshot of a computer screen", "a screenshot of a text conversation"],
         "document": ["a photo of a printed document", "a photo of a paper receipt", "a scanned page of text", "a photo of a handwritten note"],
         "selfie": ["a selfie of a person holding the phone at arm's length", "a selfie of friends close to the camera"],
         "": ["a photo of people", "a photo of a place", "a photo of food", "a photo of an animal", "a photo of an object", "a photo of a landscape"]}


@lru_cache(None)
def _model(name):
    import onnxruntime as ort
    so = ort.SessionOptions()
    so.intra_op_num_threads = int(os.environ.get("AMUX_PHOTOS_THREADS") or 4)
    return ort.InferenceSession(str(HERE / f"{name}.int8.onnx"), so, providers=["CPUExecutionProvider"])


@lru_cache(None)
def _tokens():
    from tokenizers import Tokenizer
    return Tokenizer.from_file(str(HERE / "tokenizer.json"))


def token_ids(texts):
    """64 ids each, as the model was trained: lower case, the end mark kept when cut, zeros after it."""
    out = np.zeros((len(texts), 64), dtype=np.int64)
    for row, t in zip(out, texts):
        ids = _tokens().encode(t.lower()).ids
        if len(ids) > 64:
            ids = ids[:63] + ids[-1:]
        row[:len(ids)] = ids
    return out


def pixels(im):
    from PIL import Image
    a = np.asarray(im.convert("RGB").resize((224, 224), Image.BILINEAR), dtype=np.float32)
    return (a / 127.5 - 1).transpose(2, 0, 1)


def photo_vectors(ims):
    x = np.stack([pixels(i) for i in ims])
    return np.concatenate([_model("photo").run(None, {"pixel_values": x[i:i + 8]})[0] for i in range(0, len(x), 8)])


def text_vectors(texts):
    ids = token_ids(texts)
    return np.concatenate([_model("text").run(None, {"input_ids": ids[i:i + 16]})[0] for i in range(0, len(ids), 16)])


@lru_cache(None)
def _words():
    w = json.loads((HERE / "words.json").read_text())
    return np.array(list(w["words"].values())), list(w["words"]), text_vectors([w["prompt"].format(x) for x in w["words"]])


@lru_cache(None)
def _kinds():
    names = [k for k, ps in KINDS.items() for _ in ps]
    return names, text_vectors([p for ps in KINDS.values() for p in ps])


def labels(v, most=8):
    cut, words, vectors = _words()
    over = vectors @ v - cut
    return [words[i] for i in np.argsort(-over)[:most] if over[i] >= 0]


def kind(v, margin=0.02):
    """The best-matching kind, only when it beats every everyday photo by a margin."""
    names, vectors = _kinds()
    s = vectors @ v
    i = int(np.argmax(s))
    rest = max(x for x, n in zip(s, names) if n == "")
    return names[i] if names[i] and s[i] - rest >= margin else None


def frames(path):
    """[(second, picture)] spread evenly over a video, read in one pass."""
    from PIL import Image
    p = json.loads(subprocess.run(["ffprobe", "-v", "error", "-show_entries", "format=duration", "-of", "json", path],
                                  capture_output=True, timeout=120).stdout or b"{}")
    dur = float(p.get("format", {}).get("duration") or 0)
    n = max(1, min(LOOK, int(dur) + 1))
    every = max(dur, 0.1) / n
    side = 448
    r = subprocess.run(["ffmpeg", "-v", "error", "-threads", "2", "-i", path, "-frames:v", str(n), "-vf",
                        f"fps=1/{every:.4f},scale={side}:{side}", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"], capture_output=True, timeout=600)
    size = side * side * 3
    out = [(round((i + 0.5) * every, 2), Image.frombytes("RGB", (side, side), r.stdout[i * size:(i + 1) * size]))
           for i in range(len(r.stdout) // size)]
    if not out:
        raise ValueError(r.stderr.decode("utf-8", "replace").strip()[:200] or "no frame could be read")
    return out


def moments(vectors):
    """Which frames to keep: the first, then whichever is least like those kept, until the rest all look like one."""
    keep = [0]
    while len(keep) < MOMENTS:
        near = (vectors @ vectors[keep].T).max(1)
        i = int(np.argmin(near))
        if near[i] >= SAME:
            break
        keep.append(i)
    return sorted(keep)


def describe(v):
    k = kind(v)
    return {"labels": labels(v), "_vectors": {"photo_vec": v.tolist()}} | ({"kind": k} if k else {})


def extract(path, is_video):
    from PIL import Image
    if not is_video:
        with Image.open(path) as im:
            return [describe(photo_vectors([im])[0])]
    fr = frames(path)
    vectors = photo_vectors([f for _, f in fr])
    return [describe(vectors[i]) | {"frame_at": fr[i][0]} for i in moments(vectors)]


def query(value, what, output):
    if what == "text":
        return text_vectors([value])[0]
    from PIL import Image
    return photo_vectors([Image.open(io.BytesIO(value))])[0]


try:
    from minipeek import extractor
except ImportError:
    extractor = None  # used on its own, as the tests do

if extractor:
    @extractor("amux_photos", "v1", vectors={"photo_vec": 768}, query=query, reads=["video|image"], pieces="moment",
               description="Photos and videos of a personal library: a search vector, things in it, and its kind.")
    def run(row, params, ctx):
        names = params.get("input_mappings") or {}
        video = row.get(names.get("video", "video"))
        src = video or row.get(names.get("image", "image"))
        if not src:
            raise ValueError("the row has neither image nor video")
        got = extract(str(ctx.media.local_path(src)), bool(video))
        # Where the picture is, under the names minipeek serves files by: without one a library has nothing to show.
        where = {"source_video_url": src} if video else {"image_url": src}
        # the importer's own word (a file named Screenshot) stands over a guess from the picture
        return [where | {k: v for k, v in d.items() if not (k == "kind" and row.get("kind"))} for d in got]
