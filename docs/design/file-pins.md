# File viewer pins from the API

Owner, 2026-12-15: "Make sure workers can pin files to their file viewer via api
and thats saved on the server. Pinned to group, worker or global or whatever."

## What already existed

The file viewer's Pinned shortcuts were already scoped and stored on the server, as
`/api/prefs` keys the dashboard reads (app.js `_filesBm*`):

| scope | prefs key |
|---|---|
| one worker's file view | `files_bookmarks::<worker>` |
| a group | `files_bookmarks@group:<group>` |
| everyone | `files_bookmarks` |

Each value is a JSON list of `{label, path, type}`. A worker's file view shows its own
pins, then each of its groups', then the global ones, each path once.

What a worker lacked was a safe way to write them. `/api/prefs` replaces the whole value, so
two writers drop each other's pins, and it checks neither who is writing nor which scope.

## /api/file-pins (api/file_pins.rs)

- `GET /api/file-pins?worker=<w>` (default: the calling worker): its layers and the merged
  list, nearest scope first. `?scope=<scope>` returns one layer.
- `POST /api/file-pins {"path": "/abs/path", "scope": "...", "label": "..."}` adds a pin.
- `DELETE /api/file-pins {"path": "/abs/path", "scope": "..."}` removes one.

`scope` is `worker` (the caller, the default), `worker:<name>`, `group:<name>` or `global`.
Each add or removal is one read-modify-write inside one store write, so concurrent pins do not
clobber each other. The path must be absolute and exist; its type (file or dir) is read from
disk. A pin records `by` (the worker, or `owner`) and `at`. The first global pin starts from the
viewer's defaults (.amux, Home, Downloads) rather than replacing them.

Who may write:

- a worker: its own list, any group it is in (CC_TAGS), and the global list; never another
  worker's list. From a group or the global list it removes only what it pinned.
- the owner (owner bearer, or an invited member): any scope, any pin.
- no worker identity and no owner bearer: refused (`owner_proof_required`).

Logged: `file_pin_added`, `file_pin_removed`, and WARN `file_pin_scope_refused`,
`file_pin_remove_refused`, `file_pin_unproven_refused`.

## CLI

```bash
amux files pin <path> [--group <name> | --global | --worker <name>] [--label <text>]
amux files unpin <path> [--group <name> | --global | --worker <name>]
amux files pins [worker]
```

`amux pin` is a different thing: an always-on-top overlay window, or with `--worker` the
worker's Pinned launcher list (`/api/pinned`).

Test: `crates/amux-server/tests/file_pins_api.rs`.
