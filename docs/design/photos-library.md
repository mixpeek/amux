# A photo library: what Photos reads

A library is a namespace on minipeek (this machine) or Mixpeek (hosted). Both answer the same API, so `crates/amux-server/src/integrations/mixpeek.rs` has one client for the two. The person connects either or both, and one is active at a time (`GET /api/photos/connections`).

The namespace holds:

- a collection named `photos`, one document per photo or video;
- a retriever named `photo_search` with one text input, `query`.

A document's fields. Only `document_id` and a picture are required. A missing field shows as "Not available", and a filter on it leaves the item out.

| Field | Meaning |
|---|---|
| `photo_id` | stable across libraries (a hash of the file). Favorites and albums are keyed by it, and a search returns one item per `photo_id` |
| `media_type` | `photo` or `video` |
| `thumbnail_url` or `image_url` | the grid's picture. A video's is one of its frames |
| `full_url`, `video_url` | what the viewer opens |
| `taken_at` | Unix milliseconds |
| `width`, `height`, `duration_s` | pixels and seconds |
| `latitude`, `longitude`, `place`, `camera`, `file_name`, `description` | as recorded |
| `labels` | a list of words, shown as Things |
| `kind` | `screenshot`, `document` or `selfie`, else absent |

## Search

The whole phrase goes to `photo_search`. Beside it, amux reads what the phrase asks for (`api/photos_query.rs`): photo or video, screenshot, document or selfie, and dates. A 19 KB linear model reads the first two and rules read the dates. Those become filters on what the retriever returned, shown as chips the person can remove.

The filters run after retrieval, so a narrow one over a large library can leave few results. Moving them into the retriever is the next step once both backends take optional filters.

Retrain: `OMP_NUM_THREADS=1 python3 scripts/photos/train_query_classifier.py --write`. It prints scores on hand-written queries beside a keyword baseline.

## Media

Mixpeek's documents carry signed `https` addresses and the browser loads them itself. minipeek names files on this machine, so they come through `/api/photos/media`, which asks minipeek for the file. minipeek serves only files a document in the namespace names. amux passes on pictures and video only, 4 MB at a time.
