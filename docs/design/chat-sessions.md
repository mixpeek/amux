# Chat sessions: conversations that are not workers

Owner, 2026-12-20 (MSG-159186): "Create a new ux like Athena's exclusively for
chat but within amux. Create a new global tab for it. It should not be workers.
... It should just be chat sessions ... make sure you leverage the primitives we
have - just no workers. Point of chat is just to have something that's universal
and spans things and maybe optionally I can push a chat to a worker."

## What a chat session is

A conversation the owner has with a model, from the **Chat** tab. It has a
title, a provider and model, its messages, and a record of where it was pushed.
It has no tmux pane, no worktree, no board of its own, no schedules, no steering
queue and no status in the fleet. It never appears in `/api/sessions`,
`amux workers`, the worker counts, board dispatch or the Messages fleet.

## Why it is not a ninth primitive

The eight primitives (board, workers, schedulers, filesystem, groups, memories,
environment, messages) are what a chat talks *about* and acts *through*. A chat
session is a conversation over them: each turn runs the owner's model with the
amux CLI on its path, so it reads and changes the board, files, memory,
schedules, messages, the calendar, the CRM, groups and the environment exactly
as the owner's CLI would. It adds no new thing to schedule, dispatch, own or
permission. Pushing a chat to a worker is a message (the normal send path) or a
new worker seeded with a first prompt (the normal create path).

## One engine

The chat turn engine in `chat_worker.rs` is keyed by a *lane*, not by a worker:
a chat worker's lane is its name, a worker's Chat tab is `<worker>@chat`, its
Converse sidecar `<worker>@converse`. A chat session is a fourth lane kind,
`<id>@thread`, where `id` is a lowercase ULID. `@` is refused in a worker name
(`valid_session_name`), so a chat key can never be a worker and nothing that
lists workers can see it.

Everything the engine does per turn is shared: the queue, detached turns that
survive a server restart, streaming (`chat_stream.rs`, SSE with `epoch:seq`
cursors), interrupt, recovery, and the persisted messages (`session_events`
rows of type `chat.message` under the lane key). The engine's few lane seams
(`parse_env`, `load_meta`, `update_meta`, `lane_exists`, the prelude, start and
status reporting) gain a thread branch; nothing else changes.

The dashboard reuses the existing chat renderer (`_chatRender`,
`_chatPaintLive`, block-memoized markdown, tool cards, the outbox composer path)
mounted in the Chat tab's own pane instead of the worker peek.

## Where it lives

- Record and engine state: one JSON file per chat,
  `<amux home>/chat/threads/<id>.json` (title, pinned, archived, shared,
  provider, model, pushes, plus the engine's `chat_*` keys). Written atomically
  (temp file and rename) under one process lock. No migration.
- Messages: `session_events` under `<id>@thread`, as for every chat lane.
- Turns run in the folder picked beside the model when the chat started (`dir`), else in
  one neutral folder, `<amux home>/chat/home`, with Claude Code's
  auto-memory off (a chat reads amux memory with `amux memory`; it does not
  write private notes beside it).

## Provider, model, access

A new chat takes the owner's default model (`get_default_model`) on Claude, or
the provider and model chosen in the tab. It runs on the owner's own account
and the global scope environment, like a worker's headless turn. Its tools: the
amux CLI (`Bash(amux:*)`), Read, Grep and Glob, the amux logs and uploads
folders, web search and web fetch. When Settings starts new workers in YOLO mode
(`yolo_default`), a chat runs every tool without asking too: a headless turn has nobody
to answer a permission prompt. `AMUX_CHAT_THREAD_FLAGS` (global scope) adds launch flags, such as a
permission mode, for every chat.

Each turn's prompt starts, on a fresh conversation, with a short block saying
what it is (an amux chat, not a worker), what it can reach, and the mention
rule: `@name` in the owner's message names a worker; the chat reads it with
`amux peek` and only sends to it when the owner asks.

## Push to worker

`POST /api/chats/{id}/push`:

- `{"worker": "<name>"}` sends the chat to an existing worker through the
  normal send handler (`send_post`, the owner's headers), so it is recorded,
  deduped and queued like any owner message.
- `{"new_worker": {"name": "...", "dir": "..."}}` creates a worker through the
  normal create handler with the chat as its first prompt (`"start": false`
  creates it stopped, with the prompt waiting for its first start).

The message is computed, not summarised by a model: the chat's title, the
owner's last request, the last reply (clipped), an optional note, and the path
of the full transcript, written to `<amux home>/chat/threads/<id>.md` at push
time. The chat records each push (`pushes`: worker, time, mode, msg_id) and the
tab links to the worker.

## The tab

`#tab-chat` and `#chat-view` (app.js `_chatx*`). The conversation is drawn by
the same renderer a chat worker's peek uses: `_chatMount(key, 'chatx-body')`
mounts it into the tab instead of `#peek-body`, and the peek only unmounts a
chat it mounted itself. The composer sends through `doSend`, so the outbox,
retries and pending bubbles are the worker composer's. Files attach through the
upload sink and ride the message as `@path`; `@worker` completes from the
worker list. A phone shows the list and the conversation as two screens, each
with one row of controls above. Chats are a family in the command palette
(`kind: chat`). Like any new tab, it starts hidden for a saved layout and shows
for a new one.

## Access

Owner only by default. Every `/api/chats` route and every lane route for an
`@thread` key refuses a caller carrying a lane identity (`x-amux-session` or
`x-amux-worker`) unless it is a signed-in person (`caller_is_person`), with
`chat_thread_refused`. A chat the owner marks `shared` can be read (not sent
to) by agents.

## Log signals

`chat_thread_created`, `chat_thread_turn_completed`, `chat_thread_turn_failed`
(beside the engine's own `chat_turn_completed` / `chat_turn_failed`),
`chat_thread_pushed`, `chat_thread_push_failed`, `chat_thread_refused`,
`chat_thread_deleted`.

## Tests

- `crates/amux-server/tests/chat_threads.rs`: create, send through the real
  engine with a fake provider, the reply persisted; the sessions list and the
  sessions folder never contain the chat; a lane caller is refused; rename,
  pin, search, push to an existing worker and to a new one.
- `e2e/chat-sessions.spec.ts`: create a chat, send, the reply streams in,
  rename, push to a worker, on desktop and mobile.
