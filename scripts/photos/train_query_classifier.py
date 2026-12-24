#!/usr/bin/env python3
"""Train the Photos tab's query classifier: what a plain-language search asks for beside its subject.

Two heads, each a linear softmax over hashed word and character n-grams:
  media  any | photo | video
  kind   any | screenshot | document | selfie
Dates are parsed by rule (crates/amux-server/src/api/photos_query.rs); a rule is exact there.

Training rows are generated from the templates below. The scores printed are on HELD_OUT, written by hand and never
generated, beside a keyword baseline. Run: OMP_NUM_THREADS=1 python3 scripts/photos/train_query_classifier.py
"""
import base64, json, os, random, re, sys
os.environ.setdefault("OMP_NUM_THREADS", "1")
import numpy as np

BUCKETS = 2048
HEADS = {"media": ["any", "photo", "video"], "kind": ["any", "screenshot", "document", "selfie"]}
OUT = os.path.join(os.path.dirname(__file__), "../../crates/amux-server/src/api/photos_query_model.json")

def fnv(s):
    h = 2166136261
    for b in s.encode():
        h = ((h ^ b) * 16777619) & 0xFFFFFFFF
    return h

def features(q):
    words = re.findall(r"[a-z0-9]+", q.lower())
    out = {fnv("w:" + w) % BUCKETS for w in words}
    out |= {fnv("b:" + a + " " + b) % BUCKETS for a, b in zip(words, words[1:])}
    for w in words:
        p = "<" + w + ">"
        out |= {fnv("c:" + p[i:i + 4]) % BUCKETS for i in range(max(1, len(p) - 3))}
    return sorted(out)

SUBJ = """my dog|the beach|a sunset|snow|mountains|birthday cake|the wedding|grandma|a red car|the lake|our trip to paris|mexico|new york|the cat sleeping|kids playing|a concert|fireworks|dinner with friends|the ocean|a bicycle|flowers|the office|christmas tree|halloween costumes|a baby laughing|skiing|surfing|hiking|a waterfall|city at night|the garden|a boat|pizza|coffee|horses|the stadium|people dancing|rain|autumn leaves|a bridge|the airport|my apartment|a guitar|swimming pool|sushi|a motorcycle|the desert|mom and dad|graduation|a football game|a train|the zoo|puppies|a barbecue|camping|the skyline|a movie theater|video games|a photo booth|a picture frame|a film camera|the paper lantern|a screen door|a selfie stick|a tv screen|a document shredder|a recording studio""".split("|")
WHEN = ["", "", "", " last summer", " from 2019", " in march", " yesterday", " last week", " in 2021", " from last year", " this winter"]
T = {
 ("any", "any"): ["{s}{w}", "{s} {w}", "show me {s}{w}", "find {s}{w}", "when did i see {s}", "everything with {s}{w}", "{s} at night", "best of {s}{w}", "where was {s}", "all my memories of {s}", "looking for {s}{w}", "that time with {s}"],
 ("photo", "any"): ["photos of {s}{w}", "pictures of {s}{w}", "pics of {s}{w}", "{s} photos{w}", "{s} pictures", "a picture of {s}", "show me pictures with {s}", "images of {s}{w}", "snapshots of {s}", "still photos of {s}", "find the photo of {s}{w}", "that photo with {s}", "{s} pics"],
 ("video", "any"): ["videos of {s}{w}", "video of {s}{w}", "clips of {s}{w}", "{s} videos{w}", "{s} clip", "footage of {s}{w}", "movies of {s}", "show me videos with {s}", "find the clip where {s}", "recordings of {s}", "the video where we saw {s}", "slow motion of {s}", "timelapse of {s}", "filmed {s}{w}", "vid of {s}", "vids of {s}"],
 ("any", "screenshot"): ["screenshot of {n}{w}", "screenshots of {n}", "screenshots{w}", "screen shot of {n}", "screen capture of {n}", "screengrab of {n}", "{n} screenshot", "my screenshots with {n}", "that screenshot about {n}", "screen caps of {n}", "find the screenshot of {n}{w}"],
 ("any", "document"): ["{d}{w}", "photo of {d}{w}", "picture of my {d}", "my {d}", "scan of the {d}", "scanned {d}", "the {d} from {p}", "{d} from {p}", "find my {d}", "documents{w}", "paperwork{w}", "where is my {d}"],
 ("any", "selfie"): ["selfies{w}", "selfie with {q}{w}", "selfies with {q}", "my selfie at {l}", "selfies at {l}{w}", "group selfie at {l}", "mirror selfie{w}", "photos i took of myself{w}", "pictures of myself at {l}", "front camera pics of me", "me and {q} selfie"],
}
N = ["a tweet", "the map", "a text conversation", "my calendar", "an error message", "a recipe", "bank app", "slack", "flight details", "a chat", "directions", "the game score", "an instagram post", "code"]
D = ["receipt", "receipts", "passport", "driver license", "invoice", "tax form", "insurance card", "boarding pass", "contract", "business card", "handwritten notes", "whiteboard notes", "parking ticket", "id card", "lease", "prescription", "menu", "bill", "vaccination card", "w2"]
P = ["the restaurant", "the dentist", "target", "the hotel", "work", "2020", "the garage"]
Q = ["my brother", "dany", "friends", "mom", "the team", "a celebrity", "my girlfriend"]
L = ["the beach", "the eiffel tower", "the gym", "home", "the party", "times square"]

def rows(rng, n):
    out, keys = [], list(T)
    for i in range(n):
        k = keys[i % len(keys)]
        out.append((rng.choice(T[k]).format(s=rng.choice(SUBJ), w=rng.choice(WHEN), n=rng.choice(N), d=rng.choice(D), p=rng.choice(P), q=rng.choice(Q), l=rng.choice(L)), k))
    return out

# (query, media, kind): written by hand. "photo of my passport" is kind document with media any: the phrase names the
# thing, and a scan saved as a video does not exist to exclude.
HELD_OUT = [tuple(x.split("|")) for x in """golden hour over the harbor|any|any
kayaking with jess|any|any
the green couch we almost bought|any|any
thanksgiving 2018|any|any
what did my old bedroom look like|any|any
a man holding an umbrella|any|any
dog wearing a sweater|any|any
central park in the snow|any|any
steak on a grill|any|any
the video store on 5th street|any|any
old polaroid camera on a shelf|any|any
laptop with stickers|any|any
nephew learning to walk|any|any
car dashboard with warning light|any|any
rooftop bar in brooklyn last june|any|any
northern lights|any|any
someone jumping into a pool|any|any
my first apartment in 2016|any|any
empty subway platform|any|any
tattoo ideas|any|any
pictures from our honeymoon|photo|any
wedding photos by the lake|photo|any
any pics of the old truck|photo|any
photo of a double rainbow|photo|any
baby pictures of liam|photo|any
images with a lighthouse|photo|any
portrait photos of my sister|photo|any
the picture where everyone is laughing|photo|any
black and white photos|photo|any
panorama pictures of the canyon|photo|any
pics from the ferry|photo|any
photographs of tulips|photo|any
videos from the ferry|video|any
clips of the kids singing|video|any
video of dad opening his present|video|any
drone footage over the valley|video|any
that video where the cat falls off the table|video|any
concert videos 2022|video|any
short clips of waves|video|any
slow mo of the golf swing|video|any
time lapse of clouds|video|any
home movies from the cabin|video|any
the vid of us karaoke|video|any
recorded speech at the wedding|video|any
screenshot of the wifi password|any|screenshot
screenshots from my phone about the apartment|any|screenshot
screen grab of the zoom call|any|screenshot
the uber receipt screenshot|any|screenshot
old screenshots of memes|any|screenshot
screen captures of the dashboard|any|screenshot
that screenshot of the airbnb address|any|screenshot
screenshotted tweets|any|screenshot
my passport|any|document
photo of my social security card|any|document
receipt from home depot|any|document
the rental agreement|any|document
scanned birth certificate|any|document
picture of the electricity bill|any|document
handwritten recipe card|any|document
business cards from the conference|any|document
boarding pass to denver|any|document
the menu at the thai place|any|document
car insurance paperwork|any|document
notes on the whiteboard|any|document
selfies in the car|any|selfie
selfie with the taxi driver|any|selfie
mirror selfies at the gym|any|selfie
me taking a selfie on the bridge|any|selfie
selfies with grandma|any|selfie
group selfie new years eve|any|selfie""".split("\n")]

def baseline(q):
    w = set(re.findall(r"[a-z0-9]+", q.lower()))
    media = "video" if w & {"video", "videos", "clip", "clips", "footage"} else "photo" if w & {"photo", "photos", "picture", "pictures", "pics", "images"} else "any"
    kind = "screenshot" if w & {"screenshot", "screenshots"} else "selfie" if w & {"selfie", "selfies"} else "document" if w & {"document", "documents", "receipt", "receipts", "passport", "invoice"} else "any"
    return {"media": "any" if kind != "any" else media, "kind": kind}

def dense(qs):
    X = np.zeros((len(qs), BUCKETS), np.float32)
    for i, q in enumerate(qs):
        f = features(q)
        if f:
            X[i, f] = 1 / np.sqrt(len(f))
    return X

def fit(X, y, k, steps=400, lr=6.0, l2=2e-4):
    W, b = np.zeros((X.shape[1], k), np.float32), np.zeros(k, np.float32)
    Y = np.eye(k, dtype=np.float32)[y]
    weight = (len(y) / (k * np.bincount(y, minlength=k)))[y][:, None].astype(np.float32)
    for _ in range(steps):
        Z = X @ W + b
        P = np.exp(Z - Z.max(1, keepdims=True)); P /= P.sum(1, keepdims=True)
        G = (P - Y) * weight / len(y)
        W -= lr * (X.T @ G + l2 * W); b -= lr * G.sum(0)
    return W, b

def f_scores(gold, pred, labels):
    out = {}
    for l in labels:
        tp = sum(g == p == l for g, p in zip(gold, pred)); fp = sum(p == l != g for g, p in zip(gold, pred)); fn = sum(g == l != p for g, p in zip(gold, pred))
        pr, rc = tp / (tp + fp) if tp + fp else 0.0, tp / (tp + fn) if tp + fn else 0.0
        out[l] = [(1 + b * b) * pr * rc / (b * b * pr + rc) if pr + rc else 0.0 for b in (1, 2)]
    return [float(np.mean([v[i] for v in out.values()])) for i in (0, 1)]

def main():
    rng = random.Random(7)
    data = rows(rng, 6000)
    seen = {q.strip() for q, _ in data}
    held = [h for h in HELD_OUT if h[0] not in seen]
    X, XT = dense([q for q, _ in data]), dense([h[0] for h in held])
    model = {"buckets": BUCKETS, "heads": {}}
    print(f"trained on {len(data)} generated queries, scored on {len(held)} hand-written ones")
    for hi, (head, labels) in enumerate(HEADS.items()):
        y = np.array([labels.index(k[hi]) for _, k in data])
        W, b = fit(X, y, len(labels))
        scale = float(np.abs(W).max() / 127)
        Q = np.clip(np.round(W / scale), -127, 127).astype(np.int8)
        gold = [h[1 + hi] for h in held]
        pred = [labels[i] for i in (XT @ (Q.astype(np.float32) * scale) + b).argmax(1)]
        base = [baseline(h[0])[head] for h in held]
        for name, p in (("model", pred), ("keywords", base)):
            f1, f2 = f_scores(gold, p, labels)
            print(f"  {head:5} {name:8} accuracy {np.mean([g == q for g, q in zip(gold, p)]):.3f}  macro F1 {f1:.3f}  macro F2 {f2:.3f}")
        for h, g, p in zip(held, gold, pred):
            if g != p:
                print(f"    miss: {h[0]!r} is {g}, model said {p}")
        model["heads"][head] = {"labels": labels, "scale": scale, "bias": [round(float(v), 5) for v in b], "weights": base64.b64encode(Q.tobytes()).decode()}
    if "--write" in sys.argv:
        with open(OUT, "w") as f:
            json.dump(model, f); f.write("\n")
        print(f"wrote {os.path.relpath(OUT)} ({os.path.getsize(OUT) / 1024:.0f} KB)")

if __name__ == "__main__":
    main()
