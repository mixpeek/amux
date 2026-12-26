# Building a feature on the platform

## Start here: one folder, one file

Most features keep things, let people and workers do a few things to them, and show a list. That needs no code:

```bash
amux feature new my-feature       # a working example to change
amux feature check my-feature     # says everything that is wrong, in words
amux feature add my-feature       # it works now, under your own name
amux feature do ~<you>.repairs report '{"unit": "4B"}'
amux feature ls                   # what you may use, with every action
```

Nothing outside the folder changes. `feature.json` has:

| Part | What it says |
|---|---|
| `name`, `title`, `about` | `name` is small letters, digits and `_`. `about` is one sentence for people. A worker picks a tool by its names, fields and what it sets, and never sees sentences somebody else wrote, so choose names that say what they are |
| `keeps` | A `table` for things people edit: `text`, `date`, `number`, `whole`, `yes-no`. A `stream` for fast data that never ends: the same without `date`, plus `keep_hours` and `max_mb` |
| `actions` | Each has a `name`, an `about`, what it `does` and its `effect` |
| `shows` | The field that names a thing, and the fields in a list |

| `does` | `effect` | Takes |
|---|---|---|
| `add` | `write` | The fields in `input` |
| `change` | `write` | `key` and `version` as they were read, and the fields in `input` |
| `list` | `read` | The fields in `input`, to match, and `limit` |
| `remove` | `destroy` | `key` and `version`. A person does this, never a worker |

An `input` field can have `needed`, `least`, `most` (a number's size or a text's length) and `one_of`. `set` holds what
the action writes itself, or for a list, what has to match exactly, capitals included. `needed` on a list's field makes
that filter compulsory.

- **A date** is a day, `2026-12-31`. In `set` and `only_if` it can also be `"today"`.
- **A list** gives the newest first and 100 of them; a request can say `limit`, 1 to 1000. For a table it can also have
  `only_if`, such as `[["due", "<", "today"]]` for what is overdue (`is`, `is not`, `<`, `<=`, `>`, `>=`), and `sort`,
  such as `"due"`, or `"-due"` for the latest first.
- **To change one thing,** send back the `key` and `version` its list gave, both whole numbers:
  `{"key": 3, "version": 1, "cost": 12.5}`. If somebody changed it since, you get 409 and how it is now.
- **The folder** can have any name. It is `name` in the file that counts.

A list from a table answers `{"rows": [{"key": 3, "version": 1, "values": {...}}], "count": 1}`.

A stream has only `add` and `list`. Each event gets its number `n` and the time it arrived `at` (milliseconds) by
itself, and a list gives both. `keep_hours` is 1 to 2160 (90 days) and `max_mb` 1 to 1024; when it is full the oldest
go. Text is cut at 4,096 bytes. To send many at once or wait for the next, use `/api/streams` with the same `store`.

```json
"keeps": { "kind": "stream", "fields": [["host", "text"], ["bytes", "whole"]], "keep_hours": 24, "max_mb": 50 }
```

**What you get:** a screen (`/api/features/<app>.<name>/page`) with its lists, forms and buttons, kept current; an address for each action (`POST /api/features/<app>.<name>/<action>`), permissions, a record of who
did what, and for a table history, undo, export and an event for each change (`docs/design/table-artifacts.md`).
Nobody else can use it until its store is shared: `POST /api/access/grants` with the `store` id that `add` printed.
Fields can be added later. One that holds things cannot be dropped.

**Not here yet:** a rule across things (refuse a loan while the tool is out), one feature's things pointing to
another's, and `today` for a stream. Say so if you need one: it is added here for everybody.

Needing more than this is normal. The rest of this page is for features with code of their own.

## When you write code

Read this before you design one. The rules are `VISION.md` A18 to A25; where it is all going is
`docs/design/platform-plan.md`. This page is what to reach for **today**, so that what you build moves onto the
rest of the platform without being rewritten.

**What is live here:** the platform is landing in pieces. A row below is usable when its route is in
`curl -sk "$(amux url)/api/debug/routes"`. Until then, use the "Until then" column. It is chosen so the move is small.

| You need | Use | Until then |
|---|---|---|
| To keep things people edit | A shared table: `POST /api/tables` (`api/tables.rs`). It gives ids, versions, permissions, history, undo, export and a live feed | A table in `amux.db` with a permanent opaque id, a `version`, and who made and changed each row. Never key on a name or a path |
| To know who is asking | `front_door::who`, or `from_the_owner` and `from_a_person` (`api/front_door.rs`) | `standing_approvals::is_owner_request`. Never read `x-amux-session` to decide what somebody may do: anyone can send it, and leaving it off is not being the owner |
| To decide who may do what | `access::allow` with a verb. It answers with a permit the store asks for | One function in one place, refusing by default, that you can replace with that call |
| Something to happen when data changes | Nothing: a change to a shared table is an event already | `emit_event` with a dotted name such as `repair.done`, carrying ids and never contents |
| To act at a time or on an event | `/api/schedules` and `/api/subscriptions`, today | |
| Judgment | A worker, by name: `POST /api/definitions/<name>/run`, or `amux.worker(name).run(input)` in an app (`api/definitions.rs`). It has no tools and no data yet, and is off unless `AMUX_WORKER_DEFINITIONS=1`. Lookup on highlighted text and calls like it are the exception (A24) | `amux.ask`, or a message to the worker |
| To reach somebody outside | The outbound gate (`/api/outbound`), today | |
| To say what a thing was made from, or where it is used | `lineage::record` in the write that makes it; from an app, `POST /api/access/{id}/used` (`api/lineage.rs`) | Keep the parent's permanent id beside the thing |
| To show it in another app or in chat | An address and a kind in `static/artifact.js` (`docs/design/artifact-embeds.md`), today | |
| To open it as a spreadsheet, or take one in | `/api/tables/import` and `/api/tables/{id}/export`; a list with its own store joins `api/rows.rs` | |
| A setting | The Scope tab: worker, then group, then global, today | |
| Fast data that never ends (logs, metrics, captures) | A stream: `POST /api/streams` (`api/streams.rs`). You name the fields and set a time and a size limit; it gives batches, filters, a live read (`wait=25`) and permissions | A file of its own outside `amux.db`, append only, with a time limit and a size limit from the first day. Never a row per event in `amux.db` |

## Five habits that make the move free

1. **One permanent id** for each thing, never reused. Names and paths are labels.
2. **Every write says who:** the person, the worker and the app the server proved, and what asked for it.
3. **One door to your data.** All reads and writes go through one module. Moving the store then changes one file.
4. **Send ids, not contents,** in events, notices and links. Whoever receives one reads with their own rights.
5. **Say the effect of each action:** read, write, destroy or send. Destroying and sending wait for approval.

## If the platform does not do what you need

Extend the shared part, in the same change or before it. If your feature has to touch wiring that every feature
touches, that is a gap in the platform: log it in `frustrations.md` with `AREA: platform`, and say so in the commit.

Today a new feature still has to add its route to `api/mod.rs` and to `api/request_log.rs`. One declaration will
replace both (`docs/design/platform-plan.md`, "Adding a feature").
