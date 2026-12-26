# A photo library: what Photos reads

A library is a namespace on minipeek (this machine) or Mixpeek (hosted). Both answer the same API, so `crates/amux-server/src/integrations/mixpeek.rs` has one client for the two. The person connects either or both, and one is active at a time (`GET /api/photos/connections`).

The namespace holds:

- a collection named `photos`, one document per photo or video;
- a retriever named `photo_search` with one text input, `query`.
- optionally, a retriever named `photo_similar` with one text input, `document_id`. The viewer's Similar strip asks it for photos that look like the open one. Without it the strip goes by shared labels, place and time. Importing any folder again adds it to an older library.

A document's fields. Only `document_id` and a picture are required. A missing field shows as "Not available", and a filter on it leaves the item out.

| Field | Meaning |
|---|---|
| `photo_id` | stable across libraries (a hash of the file). Favorites and albums are keyed by it, and a search returns one item per `photo_id` |
| `media_type` | `photo` or `video` |
| `thumbnail_url` or `image_url` | the grid's picture. A video's is one of its frames |
| `full_url`, `video_url` | what the viewer opens |
| `taken_at` | Unix milliseconds |
| `px_width`, `px_height`, `duration_s` | pixels and seconds. `width` and `height` are read too, but Mixpeek's `image_extractor` overwrites those with nothing |
| `latitude`, `longitude`, `place`, `camera`, `file_name`, `description` | as recorded |
| `labels` | a list of words, shown as Things |
| `kind` | `screenshot`, `document` or `selfie`, else absent |

## Search

The whole phrase goes to `photo_search`, which drops what scores under a low floor. amux then keeps the matches close to the best one of that search (`near_best`), because one word scores far lower than a sentence about the same photo. Beside it, amux reads what the phrase asks for (`api/photos_query.rs`): photo or video, screenshot, document or selfie, and dates. A 19 KB linear model reads the first two and rules read the dates. Those become filters on what the retriever returned, shown as chips the person can remove.

The filters run after retrieval, so a narrow one over a large library can leave few results. Moving them into the retriever is the next step once both backends take optional filters.

Retrain: `OMP_NUM_THREADS=1 python3 scripts/photos/train_query_classifier.py --write`. It prints scores on hand-written queries beside a keyword baseline.

## People

On a Mixpeek library, **Find people** in Explore groups photos by who is in them. It runs only when asked, after showing the price, because it costs extra and Mixpeek then holds a vector for each face.

`import_photos.py --people` sends each picture once to a second collection, `faces` (`face_identity_extractor`), reads all the face vectors back, and `people.py` groups them here. A face under 0.3 quality is ignored. Two faces are one person at a cosine of 0.45, a starting point: on 12 public photos the closest two different people scored 0.297, and nobody appeared twice. Set it on a real library.

Results, names and merges live beside the import files: `people.json`, `people-edits.json`, `people-sent.json`. Names are never sent. A group keeps its id between runs, and people merged by hand stay merged.

minipeek has no People: its face extractor needs a package amux does not install.

## Media

Mixpeek's documents carry signed `https` addresses and the browser loads them itself. minipeek names files on this machine, so they come through `/api/photos/media`, which asks minipeek for the file. minipeek serves only files a document in the namespace names. amux passes on pictures and video only, 4 MB at a time.

## Connecting

- **New to Mixpeek:** an email and a tick on the terms (`POST /api/photos/signup`). amux makes the account, keeps its key, and shows what only a person can do: save a card and press Confirm in Mixpeek's email. It checks every 5 seconds, then makes the library and opens Add photos.
- **With a key:** paste it. The address and library name are filled in. A library that does not exist is made.
- A library nothing was added to is empty, never an error.

## Place names

A photo with coordinates and no place gets the name of the nearest city within 40 km, worked out in amux (`api/photos_places.rs`) from `~/.amux/photos/places.tsv`. Coordinates are never sent anywhere to be named. `scripts/photos/build_places.py` makes the file from GeoNames (CC BY 4.0, credit them). Without it photos keep their coordinates and have no place.

## Adding photos

Drop files or folders on the tab, or name a folder on the computer amux runs on. `scripts/photos/import_photos.py` does the work for both backends, as its own process, so an amux deploy does not stop it.

Zip files, as Google Takeout makes, are unpacked first into `Unpacked by amux` beside them, every part before any photo is read, because Google can put a photo and its `.json` in different parts. A missing, unfinished or damaged part stops the import and says which.

1. It finds every photo and video under the folder and hashes each. A hash already in the library is skipped.
2. It reads the date, place and size: Google Takeout's `.json` beside the file first, then EXIF or the video's own tags.
3. It makes a JPEG of at most 1024 px. A video gives up to 6 frames, each a document with the video's `photo_id`, and a search returns the video once.
4. It uploads these and submits a batch, 16 files at a time on minipeek and 500 on Mixpeek, waiting for each. "Searchable" in the progress card counts files whose batch finished.

Found always ends as indexed + already here + failed, and each failure keeps its reason. Stopping, a crash or a restart loses at most one batch; importing the same folder again resumes.

Files live in `~/.amux/photos/import/<provider>-<namespace>/`: `status.json` (progress), `index.jsonl` (one row per file), `import.log`. The viewer opens originals from the index. HEIC opens as its preview.

Batch sizes differ because the two charge differently. minipeek is free and reports nothing while a batch runs, so small batches are its progress. Mixpeek bills each batch at least $0.05 and limits a new account to few requests a minute, so 100 pictures share one upload call and one confirm call, and a rate limit is waited out as long as it asks.

Mixpeek uses `image_extractor` (SigLIP base). minipeek uses `amux_photos` when it has it, else the same `image_extractor`. A library keeps the extractor it was made with, since vectors of two models do not compare.

## The amux_photos extractor

`scripts/photos/amux_photos.py` is a minipeek plugin for photos and videos: a search vector, labels for Things, and `kind`. It runs SigLIP2 base (Apache 2.0) as two 8-bit files, 106 MB for photos and 286 MB for text, with no torch.

To use it: build the files with `scripts/photos/build_amux_photos.py`, copy `amux_photos.py` into minipeek's plugin folder, and start minipeek with `AMUX_PHOTOS_MODEL` naming the folder. It needs `tokenizers` below 1.0. On Apple silicon use an arm64 Python: an Intel one under translation took 2 to 3 times as long on the same model.

Measured 2026-12-24 on the Flickr 1k test, 1,670 captions of 334 photos kept out of choosing the cutoff, by minipeek's scorer:

| Model | F1 | F2 | Right photo first |
|---|---|---|---|
| SigLIP2 base, full | 0.667 | 0.734 | 78.7% |
| `amux_photos`, the same in 8 bits | 0.661 | 0.728 | 78.1% |
| MobileCLIP2 S2 (licence allows research only) | 0.635 | 0.710 | 74.4% |
| SigLIP base | 0.638 | 0.700 | 74.6% |
| LAION CLIP B/32 | 0.541 | 0.625 | 65.6% |

Labels: F1 0.615 over 50 words on 500 unseen photos, counting a word as true when 2 of a photo's 5 captions use it. Not measured yet: `kind`, and how a video is split into moments.
