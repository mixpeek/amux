"""People: which faces in a library are the same person. Pure functions; import_photos.py does the reading and writing.

A group keeps its id from one run to the next, so a name given to it stays. What the owner did by hand is kept as pairs
of faces ("these two are one person") and wins over the scores.
"""
import hashlib

# Mixpeek's own quality score. In 24 faces from 12 public photos, every back of a head, patch of shirt or speck was
# under 0.3 and every usable face at or over it (2026-12-24).
MIN_QUALITY = 0.3
# Cosine of two face vectors at which they are one person. The closest two different people in that set scored 0.297.
# No person appeared twice in it, so this is a starting point to be set on a real library.
SAME = 0.45
LEAST = 2  # photos a person must be in to be shown


def unit(v):
    n = sum(x * x for x in v) ** 0.5 or 1.0
    return [x / n for x in v]


def group(faces, same=SAME, joined=()):
    """[{id, photo_id, vector, quality}] -> lists of face ids, one list per person.

    Best faces first, each joins the person whose average it is closest to. An average, and not the nearest single
    face, so one odd picture between two people does not chain them together. Two faces in one photo are two people,
    unless the owner joined them.
    """
    try:
        import numpy as np
    except ImportError:
        np = None
    people, home = [], {}
    for f in sorted(faces, key=lambda f: (-(f.get("quality") or 0), f["id"])):
        if (f.get("quality") or 0) < MIN_QUALITY:
            continue
        v = np.asarray(unit(f["vector"]), dtype="f4") if np is not None else unit(f["vector"])
        best, at = same, None
        if people:
            if np is not None:
                sums = np.stack([p["sum"] for p in people])
                scores = (sums @ v) / np.linalg.norm(sums, axis=1)
            else:
                scores = [sum(a * b for a, b in zip(unit(p["sum"]), v)) for p in people]
            for i, s in enumerate(scores):
                if s >= best and f["photo_id"] not in people[i]["photos"]:
                    best, at = float(s), i
        if at is None:
            people.append({"sum": v, "faces": [f["id"]], "photos": {f["photo_id"]}})
            at = len(people) - 1
        else:
            p = people[at]
            p["sum"] = p["sum"] + v if np is not None else [a + b for a, b in zip(p["sum"], v)]
            p["faces"].append(f["id"])
            p["photos"].add(f["photo_id"])
        home[f["id"]] = at
    out = [p["faces"] for p in people]
    for a, b in joined:
        if a in home and b in home and home[a] != home[b]:
            keep, gone = sorted((home[a], home[b]))
            for x in out[gone]:
                home[x] = keep
            out[keep], out[gone] = out[keep] + out[gone], []
    return [g for g in out if g]


def carry(groups, before):
    """{group id: face ids}: each group takes the id of the earlier group it shares most faces with; the rest get new ones."""
    old = {f: gid for gid, fs in before.items() for f in fs}
    claims = []
    for i, g in enumerate(groups):
        n = {}
        for f in g:
            if f in old:
                n[old[f]] = n.get(old[f], 0) + 1
        claims += [(-c, gid, i) for gid, c in n.items()]
    out, used, named = {}, set(), set()
    for _, gid, i in sorted(claims):
        if gid not in used and i not in named:
            out[gid] = groups[i]
            used.add(gid)
            named.add(i)
    for i, g in enumerate(groups):
        if i not in named:
            out["p" + hashlib.sha256(min(g).encode()).hexdigest()[:12]] = g
    return out


def cover(face_ids, faces):
    """The clearest face, and where it sits in its picture as fractions, so any size of that picture can be cropped."""
    f = max((faces[i] for i in face_ids), key=lambda f: (f.get("quality") or 0, f["id"]))
    return {"photo_id": f["photo_id"], "box": f.get("box")}


def describe(groups, faces):
    """What the page draws, most photos first."""
    out = []
    for gid, ids in groups.items():
        photos = sorted({faces[i]["photo_id"] for i in ids})
        if len(photos) >= LEAST:
            out.append({"id": gid, "photo_ids": photos, "faces": ids, "cover": cover(ids, faces)})
    return sorted(out, key=lambda p: (-len(p["photo_ids"]), p["id"]))
