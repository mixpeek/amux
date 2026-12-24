---
description: Use when you need to interact with the amux system — manage board tasks, check sessions/workers, send emails, message via Telegram, automate browsers, work with CRM contacts, or use journal/files/org/torrents/graph/SQL/dictation
allowed-tools: Bash, Read, Edit, Write
argument-hint: [board|memory|sessions|workers|schedule|notes|email|gmail|calendar|telegram|journal|files|org|groups|torrents|graph|map|sql|dictation|tts|habits|review|connectors|browser|crm|help] [args...]
---

# /amux — amux Session Integration

You are running inside an **amux** managed Claude Code session. amux is a local multiplexer that manages multiple Claude sessions, a shared kanban board, notes, CRM, scheduler, email, browser automation, and per-session memory.

**Base URL:** `$AMUX_URL` (self-signed TLS — always use `curl -sk`)

---

## Board (tasks / issues)

```bash
# List all items
curl -sk $AMUX_URL/api/board | python3 -m json.tool

# Add item
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"title":"...", "desc":"...", "status":"todo", "session":"SESSION_NAME"}' \
  $AMUX_URL/api/board

# Update item
curl -sk -X PATCH -H 'Content-Type: application/json' \
  -d '{"status":"doing"}' $AMUX_URL/api/board/ITEM_ID

# Delete item
curl -sk -X DELETE $AMUX_URL/api/board/ITEM_ID

# Claim a task atomically (prevents two sessions taking same task)
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"session":"SESSION_NAME"}' $AMUX_URL/api/board/ITEM_ID/claim
```

Statuses: `backlog` · `todo` · `doing` · `done` (plus any custom columns)

---

## Sessions

```bash
# List sessions
curl -sk $AMUX_URL/api/sessions | python3 -m json.tool

# Send a message to a session
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"text":"your message"}' $AMUX_URL/api/sessions/SESSION_NAME/send

# Peek at a session's terminal output
curl -sk "$AMUX_URL/api/sessions/SESSION_NAME/peek?lines=100"
```

**Modern equivalent:** `/api/workers/*` is the canonical, still-growing
replacement for parts of this API — `send` in particular is "the canonical
spelling... promoted out of the catch-all" per its own source comment.
Prefer it for new code; `/api/sessions/*` still works (legacy alias) and
isn't going anywhere yet.

```bash
curl -sk $AMUX_URL/api/workers | python3 -m json.tool          # list
curl -sk $AMUX_URL/api/workers/WORKER_ID                       # get one
curl -sk -X PATCH -H 'Content-Type: application/json' \
  -d '{"desc":"..."}' $AMUX_URL/api/workers/WORKER_ID           # update
curl -sk -X POST $AMUX_URL/api/workers/WORKER_ID/start          # start
curl -sk -X POST $AMUX_URL/api/workers/WORKER_ID/stop           # stop
curl -sk $AMUX_URL/api/workers/WORKER_ID/peek                   # peek
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"text":"your message"}' $AMUX_URL/api/workers/WORKER_ID/send
curl -sk $AMUX_URL/api/workers/WORKER_ID/dead-letters            # undelivered sends
```

---

## Memory

```bash
# Read this session's memory
curl -sk $AMUX_URL/api/sessions/SESSION_NAME/memory

# Update this session's memory
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"content":"# My Notes\n..."}' $AMUX_URL/api/sessions/SESSION_NAME/memory

# Read/write global memory (shared across all sessions)
curl -sk $AMUX_URL/api/memory/global
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"content":"..."}' $AMUX_URL/api/memory/global
```

---

## Scheduler (recurring / one-time tasks)

Schedule commands to run in sessions at specific times or on a cron schedule.

```bash
# List all schedules
curl -sk $AMUX_URL/api/schedules | python3 -m json.tool

# Create a one-time schedule
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{
    "title": "Weekly analytics",
    "session": "gtm-videos",
    "command": "Run the weekly analytics report",
    "kind": "tmux",
    "sched_type": "once",
    "run_at": "2026-04-10T09:00"
  }' $AMUX_URL/api/schedules

# Create a recurring schedule (cron expression)
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{
    "title": "Weekly video check",
    "session": "gtm-videos",
    "command": "Check video pipeline status and post summary to board",
    "kind": "tmux",
    "sched_type": "recurring",
    "schedule_expr": "0 9 * * 1"
  }' $AMUX_URL/api/schedules

# Update a schedule
curl -sk -X PATCH -H 'Content-Type: application/json' \
  -d '{"enabled": 1}' $AMUX_URL/api/schedules/SCHED_ID

# Delete a schedule
curl -sk -X DELETE $AMUX_URL/api/schedules/SCHED_ID

# View recent runs
curl -sk $AMUX_URL/api/schedules/runs | python3 -m json.tool

# Trigger a schedule immediately
curl -sk -X POST $AMUX_URL/api/schedules/SCHED_ID/run
```

**Fields:** `title`, `session` (target session name), `command` (text sent to session), `kind` (`tmux`), `sched_type` (`once`|`recurring`), `schedule_expr` (cron: `min hour dom month dow`), `run_at` (ISO datetime for one-time), `watch` (0/1: watch output after send), `watch_timeout` (seconds), `done_pattern` (regex to detect completion), `done_action` (`disable`|`reschedule`), `once` (fire one time: a local `YYYY-MM-DDTHH:MM`, RFC 3339, or a delay like `in 20m`, `+90s`, `1h30m`; delays round UP to the next minute), `when` (a shell check run before each scheduled fire of a tmux schedule: exit 0 delivers, anything else skips the fire without spending `max_runs`), `when_once` (default true: disable after the first fire whose check passed).

### Wake yourself later: `amux wake`

Use this instead of Claude Code's ScheduleWakeup, `/loop` and Monitor until-loops.
It creates a tmux schedule for `$AMUX_SESSION`; the prompt is read from stdin and never shell-evaluated.

| Claude tool | amux equivalent |
|---|---|
| `ScheduleWakeup(1200, prompt)` | `amux wake 20m --stdin` |
| `/loop 5m prompt` | `amux wake --every 5m --stdin` |
| self-paced loop | end each turn with `amux wake <next delay> --stdin` |
| Monitor until-loop, "wake me when X" | `amux wake --when '<check>' --stdin` (checks every 2m, fires once, stops after 24h unless `--until`) |
| wake on a file or CI run | `amux watch add file\|ci ...` |
| list / cancel wakeups | `amux wake --list`, `amux wake --cancel SCHED-N` |

A busy worker gets the prompt at its next turn boundary. A `when` check that fails wakes nobody and costs nothing; Run now in the dashboard skips the check. `amux wake help` has the flags.

---

## Notes (documents / reference material)

**Corrected 2026-08-28** — this section previously documented a
`/api/notes*` family that does not exist on the running server (confirmed
live: 404 on both `/api/notes` and `/api/notes/test`, and `GET
/api/debug/routes` lists no such family). Notes are backed by
`/api/memories` (the `memories` primitive) instead — see
`skills/amux-worker.md`'s "Gap found" section for the full investigation.

```bash
# List all notes
curl -sk $AMUX_URL/api/memories | python3 -m json.tool

# Read a note
curl -sk $AMUX_URL/api/memories/MEMORY_ID

# Create a note (global scope; memory_type "reference" fits documents best)
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"scope":{"level":"global"},"name":"my-note","content":"# Title\n\nBody text here","memory_type":"reference"}' \
  $AMUX_URL/api/memories

# Update a note's content
curl -sk -X PATCH -H 'Content-Type: application/json' \
  -d '{"content":"updated body"}' \
  $AMUX_URL/api/memories/MEMORY_ID

# Delete a note (soft-delete: content stays, deleted_at is set)
curl -sk -X DELETE $AMUX_URL/api/memories/MEMORY_ID
```

There is no pin verb on `/api/memories`. For a scripted client rather than
raw curl, `skills/amux-worker/scripts/amux-worker.sh notes <verb>` wraps
all of the above.

---

## Email (via Mail.app)

Accounts: owner@mixpeek.com · personal@example.com

```bash
# Read inbox (returns recent messages with subject, from, date, body, message_id)
curl -sk "$AMUX_URL/api/email/inbox?account=owner@mixpeek.com&count=20&days=7"
# Params: account (filter to one account), count (max messages, default 20), days (lookback, default 7)

# Send email (validates email format, optional from account)
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"to":"x@example.com","subject":"Hi","body":"...","from":"owner@mixpeek.com"}' \
  $AMUX_URL/api/email/send

# Reply to an existing email (by message_id from inbox response)
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"message_id":"<msg-id-from-inbox>","body":"Thanks!","reply_all":false}' \
  $AMUX_URL/api/email/reply

# Sync email → calendar events (background AI extraction)
curl -sk -X POST $AMUX_URL/api/email/sync

# Get extracted calendar events
curl -sk $AMUX_URL/api/email/events
```

**Workflow for replying:** call `/api/email/inbox` first to find the message, then use its `message_id` field in `/api/email/reply`.

---

## Gmail (OAuth — distinct from the Email/Mail.app section above)

This talks to the Gmail API directly via OAuth, not Mail.app — a separate,
per-account credential path. Use this when you specifically need Gmail
(labels, thread view) rather than whatever's in Mail.app. Live on this
server (`crates/amux-server/src/api/gmail.rs` + `gmail_auth.rs`); undocumented
here until 2026-08-30 despite being real — verify against `GET
/api/debug/routes` before trusting any *other* connector section below, since
several (Calendar, Secrets, GitHub, Mattermost) describe features that exist
only on still-open PR branches and are NOT live on this checkout.

```bash
# Connected accounts / start OAuth flow (returns a URL to open) / disconnect
curl -sk $AMUX_URL/api/gmail/accounts
curl -sk $AMUX_URL/api/gmail/auth
curl -sk -X DELETE $AMUX_URL/api/gmail/account

# Inbox / labels / a specific thread
curl -sk $AMUX_URL/api/gmail/inbox
curl -sk $AMUX_URL/api/gmail/labels
curl -sk $AMUX_URL/api/gmail/thread/THREAD_ID

# Send
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"to":"x@example.com","subject":"Hi","body":"..."}' \
  $AMUX_URL/api/gmail/send
```

---

## Calendar (plain events store)

A CRUD store for calendar events (`crates/amux-server/src/api/calendar.rs`),
independent of any external calendar account — not to be confused with
the email-sync-extracted events under `/api/email/events` above, or with
a **full two-way Google Calendar sync**, which does not exist on this
server yet (see "Not yet deployed" below). This one just holds events you
create directly and publishes them as a read-only `.ics` feed real
calendars (Google, Apple) can subscribe to — one-way out, nothing syncs
back in.

```bash
# List / create / update / delete
curl -sk $AMUX_URL/api/cal-events
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"title":"Standup","start":"2026-09-01T09:00:00Z","end":"2026-09-01T09:15:00Z","location":"...","description":"...","rrule":"...","all_day":false}' \
  $AMUX_URL/api/cal-events
curl -sk -X PATCH -H 'Content-Type: application/json' \
  -d '{"location":"Room 2"}' $AMUX_URL/api/cal-events/EVT_ID
curl -sk -X DELETE $AMUX_URL/api/cal-events/EVT_ID
```

`title` and `start` are the only required fields on create; everything
else (`end`, `location`, `description`, `rrule`, `all_day`) is optional.
`PATCH` accepts any subset of the same fields.

**The `.ics` feed:** `GET /api/calendar.ics` — see CLAUDE.md's "iCal sync"
section. Events only (not schedules/board), and its real subscription URL
(S3-hosted, random key) lives only in `server.env` — never commit the
actual URL, the repo is public.

---

## Not yet deployed (exists in code, not live on this server)

Three connectors have real, merged-or-in-review code but **are not
reachable on the currently running server** — verify against `GET
/api/debug/routes` before trusting any of this, and don't assume "merged
to `main`" means "live": this checkout's build source only advances when
someone explicitly moves it there (CLAUDE.md's Deploy section) — a PR
merging to `main` does not redeploy the running binary.

- **Mattermost** (`/api/connectors/mattermost/*`) — login/password auth
  against a self-hosted server, via the generic `/api/connectors/*`
  family (also used for Google/Slack-shaped auth). Code merged to `main`
  as of PR #164 (2026-08-30) but not yet built into the running server.
- **Encrypted secrets store** (`/api/secrets/*`) — age/X25519 at rest,
  decrypted once at startup. Still an open PR (#163) as of 2026-08-30.
- **Full two-way Google Calendar sync** (`/api/gcal/*`) — distinct from
  the plain `/api/cal-events` store above; syncs read/write against the
  real Google Calendar API, multi-account. Still an open PR (#160) as of
  2026-08-30, and also an open product question (amux already has a
  one-way `.ics` feed — whether it should also own two-way write access
  to a real calendar is not yet decided).

Once any of these actually lands on the running server, give it its own
section above (following the Gmail/Telegram pattern) rather than just
deleting this note — the next person needs to know it changed, not just
that it now works.

---

## Telegram

Bot connector — **inbound** via long-polling
(`runtime_jobs::telegram_poll`; `GET /api/telegram/status` reports
last-poll time/error and routing counts), **outbound** via
`POST /api/telegram/send`. The bot token itself is a connector credential
(`api/connectors.rs`'s `telegram` row, `TELEGRAM_BOT_TOKEN` env — set it via
`POST /api/connectors/telegram/credentials`), not managed by this section.

**Linking a chat to a session** happens two ways:
- From Telegram itself: send `/link <session-name>` to the bot in that chat.
  The bot validates the session exists (against the live lane list) and
  confirms in-chat.
- From the API (owner only), e.g. pre-linking a `chat_id` found via
  Telegram's own `getUpdates` before the bot has received anything from it:
  `POST /api/bridge/links` with `{"platform":"telegram","conversation":"<chat_id>","target":"<worker>"}`.

A link is a chat bridge link (`bridge_links`, the same table every chat
platform uses; `GET /api/bridge` lists them). Once linked, any other text
sent to the bot in that chat is posted in the worker's thread, which
delivers it, and the worker's answer is sent back to the chat. A chat that
sends text before linking gets a one-line nudge back (`/link
<session-name>` first), never silently dropped.

**Routing to a specific lane from Telegram** — start a message with `@lane_name` to
route it to that lane instead of your default mapped session. Example: `@frontstage
what's the status?` sends the message to the `frontstage` session. If the lane name
is unknown or misspelled, the message still routes to your mapped session (never
silently dropped) but you get an inline reply back naming the bad mention and
listing known lanes — e.g. `@fronstage` (typo for `frontstage`) replies with
`Note: '@fronstage' isn't a known lane — delivered to 'amux' instead. Known lanes: ...`
rather than silently landing in the wrong place with no signal (fixed 2026-08-30,
found via a real typo'd message during testing).

```bash
curl -sk $AMUX_URL/api/telegram/status                          # bot_token_set, mapping_count (Telegram links), last_poll_at, last_error, messages_routed/unlinked
curl -sk $AMUX_URL/api/bridge                                   # every chat link, Telegram's included
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"platform":"telegram","conversation":"123456","target":"SESSION_NAME"}' \
  $AMUX_URL/api/bridge/links                                     # manually link a chat_id to a session (owner only)
curl -sk -X DELETE $AMUX_URL/api/bridge/links/telegram/CHAT_ID    # unlink (owner only)

# Outbound: session -> Telegram. Exactly one of session (resolved to its
# most-recently-linked chat) or chat_id.
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"session":"SESSION_NAME","text":"your message"}' \
  $AMUX_URL/api/telegram/send
```

**A session's outbound target is whichever chat linked it most recently** —
if two chats `/link` the same session, the newer link wins for
`{"session":...}` sends (both chats still deliver inbound either way
regardless). Pass `chat_id` directly in `/send` to disambiguate or to reach
a chat that never linked a session at all.

The worker's answer to a message from a linked chat goes back by the chat
bridge on its own. `POST /api/telegram/send` is for anything else a session
or hook chooses to send.

**Any worker can reply to Telegram** — the connector is available to all sessions
equally. If you want your session to send replies back to Telegram (e.g., in response
to messages routed via `@your-session-name` mentions), call the send endpoint:

```bash
# From your session: reply to a message routed from Telegram
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"session":"your-session-name","text":"Your reply here"}' \
  $AMUX_URL/api/telegram/send

# Or target a specific chat directly (if you know the chat_id)
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"chat_id":123456,"text":"Direct message"}' \
  $AMUX_URL/api/telegram/send

# With HTML formatting (bold, italic, code, etc.)
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"session":"your-session-name","text":"<b>Bold</b> reply","parse_mode":"HTML"}' \
  $AMUX_URL/api/telegram/send
```

Messages sent from your session resolve to the most-recently-linked chat for that
session (if multiple chats linked the same session, the newest one wins). The API
returns `{"sent": true}` on success or an error if the chat doesn't exist or the
network fails. Ethos rule 8 applies: **you decide when and what to send** — no
automatic forwarding.

If `/link` or a manual mapping ever comes back with a write/database error,
that is a real bug, not transient contention — every DB write in this
codebase goes through the single writer thread (`Store::write_async`, see
`db/mod.rs`); a `state.store.read()` connection has `query_only=ON`
permanently and cannot legitimately succeed on retry where it just failed.

---

## Browser Automation

Start with `amux browser profiles` (or `--all` for synthetic QA and deprecated
profiles). Every row explains identity, role, purpose, scope and cookie evidence.
Choose the account matching the task, not merely the profile with the most cookies.
Work, personal, customer and restricted identities are not interchangeable. QA
personas are for testing; deprecated profiles are for recovery.

`amux browser for https://example.com` recommends a profile and explains why.
For a required account, query `/api/browser/profile-for?url=...&identity=...&role=...`
with `X-Amux-Session: $AMUX_SESSION`. The response includes `selection` and `choices`
so the worker can make the final choice. Unexpired cookies do not prove live auth;
verify the account on the opened page before acting.

```bash
amux browser route start '{"profile":"<chosen-name>","url":"https://example.com"}'
amux browser route state
amux browser route shot  # inspect the PNG
amux browser route action '{"action":"click","selector":"<observed-selector>"}'
amux browser route stop
```

There are two surfaces: the browser, then the computer (a sandboxed desktop with
a real window). `amux browser route advance '{"reason":"..."}'` moves the page to
the computer; a page that opens on a bot check moves by itself and says `moved`.
Every failure carries `next`, the command to run: never repeat a refused call
unchanged. A failed action is never replayed after a move, so observe first. Scope
refusals stay refusals on both. A busy profile is joined in a tab of your own.
Cookies move to the computer; localStorage and IndexedDB do not. A CAPTCHA, a
password or a 2-step prompt is the owner's.

---

## CRM / People

```bash
# Add a contact
amux crm add "Name" company=X email=Y role=Z phone=P linkedin=L
# or: curl -sk -X POST -H 'Content-Type: application/json' \
#   -d '{"name":"Name","company":"X","notes":"context"}' \
#   $AMUX_URL/api/crm/contacts

# Update / view / log interaction / list / follow-ups
amux crm update PPL-1 email=Y company=Z
amux crm get PPL-1
amux crm log PPL-1 "discussed partnership"
amux crm list
amux crm fu
```

**When to use what:**
- Person / contact → `amux crm add`
- Document / reference → `/api/memories` (see Notes section above)
- Task / action item → `/api/board`
- Recurring automation → `/api/schedules`
- Telegram chat <-> session link, or a message out to Telegram → `/api/telegram/*`
- Gmail specifically (not Mail.app) → `/api/gmail/*`
- Standalone calendar event (not a board/schedule item) → `/api/cal-events/*`
- Mattermost, secrets, or full two-way Google Calendar sync → not live yet, see "Not yet deployed" above
- Journal entry, org/team, files, torrents, graph/map, SQL, dictation/TTS, habits/review/local-models → see the sections below

---

## Journal

`/api/journal` over the live `journal_entries`/`journal_media` tables —
distinct from Notes (`/api/memories`, reference documents) and from CRM
interaction logs (`amux crm log`). Entry ids are `JRN-N`.

```bash
curl -sk $AMUX_URL/api/journal                          # list
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"title":"...","body":"..."}' $AMUX_URL/api/journal
curl -sk $AMUX_URL/api/journal/JRN_ID                    # get one
curl -sk -X PATCH -H 'Content-Type: application/json' \
  -d '{"body":"..."}' $AMUX_URL/api/journal/JRN_ID
curl -sk -X DELETE $AMUX_URL/api/journal/JRN_ID           # soft delete
curl -sk $AMUX_URL/api/journal/tags                       # tag counts
```

**Media upload is JSON + base64, NOT multipart** (a different shape from
the Files section below — this matches what the dashboard's journal tab
actually sends):

```bash
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"data":"data:image/png;base64,iVBORw0K...","name":"photo.jpg"}' \
  $AMUX_URL/api/journal/JRN_ID/media
curl -sk $AMUX_URL/api/journal/media/MEDIA_ID              # serve
curl -sk -X DELETE $AMUX_URL/api/journal/media/MEDIA_ID     # hard delete (file + row)
```

---

## Files — one browse API, one upload path

Browse with `/api/fs` (absolute paths, deny-set checked) and fetch bytes with
`/api/file/raw`. Upload with the chunked `/api/upload` protocol, which streams,
resumes and never overwrites. The `.mdai` engine lives at `/api/mdai`.

```bash
curl -sk "$AMUX_URL/api/fs/list?path=$HOME/some/dir"
curl -sk "$AMUX_URL/api/file/raw?path=$HOME/some/file&download=1" -o out
curl -sk -X POST -H 'Content-Type: application/json' -d '{"path":"..."}' $AMUX_URL/api/fs/mkdir
curl -sk -X POST -H 'Content-Type: application/json' -d '{"from":"a","to":"b"}' $AMUX_URL/api/fs/rename

# Upload: start, PUT each 5 MB chunk, finish into a folder
id=$(curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"name":"local.txt","size":'"$(wc -c < local.txt)"',"chunks":1}' $AMUX_URL/api/upload/start | jq -r .id)
curl -sk -X PUT --data-binary @local.txt "$AMUX_URL/api/upload/$id/chunk/0"
curl -sk -X POST "$AMUX_URL/api/upload/$id/finish?dir=$HOME/some/dir&name=local.txt"   # -> {path, name, url}
```

Retired spellings still answer and are counted (`GET /api/debug/legacy-routes`
says who still calls them): `/api/files?path=` (= `/api/fs/list`),
`/api/files/download` (= `/api/file/raw?download=1`), `/api/files/upload` and
`/api/fs/upload` (written by the chunked path's writer), `/api/files/mdai/*`
(= `/api/mdai/*`). Do not write new callers against them.

---

## Org / Team

`/api/org` — a single-workspace org model (multi-workspace is not a thing
here, one org per install). `GET` lazily creates the singleton row on
first call. Invites expire in 7 days.

```bash
curl -sk $AMUX_URL/api/org                               # gets or creates
curl -sk -X PATCH -H 'Content-Type: application/json' -d '{"name":"..."}' $AMUX_URL/api/org
curl -sk $AMUX_URL/api/org/members
curl -sk -X DELETE $AMUX_URL/api/org/members/MEMBER_ID
curl -sk $AMUX_URL/api/org/invites                        # excludes used/expired
curl -sk -X POST -H 'Content-Type: application/json' -d '{"email":"..."}' $AMUX_URL/api/org/invites
curl -sk -X DELETE $AMUX_URL/api/org/invites/TOKEN
```

## Groups

Fleet groups — **derived live from each session's `CC_TAGS` env var, never
a stored list** (a second table would drift the moment someone edited one
side and not the other). A session caller (`X-Amux-Worker` header) only
sees same-tag sessions; the dashboard (no header) sees everything.

```bash
curl -sk $AMUX_URL/api/groups                              # list + config-usage hint
curl -sk $AMUX_URL/api/groups/GROUP_NAME/config
curl -sk -X PATCH -H 'Content-Type: application/json' \
  -d '{"goal":"...","department":"sales","kpis":[...],"human_cost":300000}' \
  $AMUX_URL/api/groups/GROUP_NAME/config
```

---

## Torrents

`/api/torrents` drives a local aria2c JSON-RPC daemon. **Every route
honestly 503s with the exact start command if aria2c isn't running** —
that's the "how do I use this" answer on a fresh box, not an error to work
around.

```bash
curl -sk $AMUX_URL/api/torrents                            # list
curl -sk -X POST -H 'Content-Type: application/json' -d '{"uri":"magnet:..."}' $AMUX_URL/api/torrents
curl -sk $AMUX_URL/api/torrents/config                      # download dir etc
curl -sk -X DELETE $AMUX_URL/api/torrents/GID
curl -sk "$AMUX_URL/api/torrents/GID/file" -o out            # range-request streaming
curl -sk -X POST $AMUX_URL/api/torrents/GID/pause            # or resume, etc (action)
```

---

## Graph (mind-map) / Map (location)

Two unrelated "map" concepts sharing naming — `/api/graph` is a node/edge
mind-map (Obsidian-vault-importable); `/api/map` is a location-pin map
backed by a plain JSON file, not a table.

```bash
# Graph: /api/graph/fleet is PROJECTED live from sessions, never stored
curl -sk $AMUX_URL/api/graph/fleet
curl -sk $AMUX_URL/api/graph/GRAPH_ID                       # {"nodes":[...],"edges":[...]}
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"path":"/path/to/vault"}' $AMUX_URL/api/graph/GRAPH_ID/import-vault  # REPLACES the graph

# Map: whole-document GET/POST, additive pin POST, place search
curl -sk $AMUX_URL/api/map
curl -sk -X POST -H 'Content-Type: application/json' -d '{"pins":[...],...}' $AMUX_URL/api/map
curl -sk -X POST -H 'Content-Type: application/json' -d '{"lat":0,"lng":0,"label":"..."}' $AMUX_URL/api/map/pins
curl -sk "$AMUX_URL/api/map/search?q=coffee+near+me"          # Google Places, falls back to Nominatim
```

---

## Models: run a model on this server, an endpoint, or a device

`/api/inference` (the Models tab). A model is a registry entry (`source`:
`ollama`, `hf` for transformers.js, or `openai` for an OpenAI-compatible URL;
`tasks`: `generate`, `classify`, `embed`; `runs_on`: where it may run). A
runtime is where it runs: `server` (Ollama), `endpoint`, or a device runner
(an open amux window: `browser`, `ios`, `mac`, or its id). Adding, changing
and installing models is the owner's; listing and running is open to workers.

```bash
curl -sk $AMUX_URL/api/inference/models      # each model, where it may run, whether it is installed there
curl -sk $AMUX_URL/api/inference/runtimes    # each runtime, its status and what it holds
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"model":"mobilebert-zero-shot","input":"the heater died","labels":["positive","negative"]}' \
  $AMUX_URL/api/inference/run                # target optional; output {label,scores} | {text} | {embedding,dims}
```

A refusal has a `code` (`unknown_model`, `not_allowed_here`, `wrong_runtime`,
`runtime_offline`, `task_not_supported`) and says what to change. Full
reference: `docs/models.md`.

---

## SQL browser — raw access to the live database, use with care

`/api/sql` runs against the SAME SQLite database backing board/sessions/
everything else in this file. **The read/write split is enforced by
SQLite itself, not by inspecting your query text**: a non-`write` request
runs on a connection opened `SQLITE_OPEN_READ_ONLY`, so the engine refuses
any write outright — there's no keyword blocklist to route around, but
also no correctness guarantee beyond "did you set `write` honestly."

```bash
curl -sk $AMUX_URL/api/sql/schema                          # table+column list
curl -sk "$AMUX_URL/api/sql/rows?table=board"                # browse one table
curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"sql":"SELECT * FROM board LIMIT 5","write":false}' $AMUX_URL/api/sql
```

Prefer the purpose-built API (`/api/board`, `/api/cal-events`, etc.) for
anything that has one — this is for the cases nothing else covers.

---

## Dictation / Text-to-speech

Both are **honest-503 if their engine isn't configured** — audio/text is
never fabricated. Dictation: Whisper (local, warm subprocess) preferred,
Gemini as fallback/AI-edit engine. TTS: `AMUX_TTS_ENGINE` (`say`|`piper`|
`auto`) — macOS `say` by default where present, Piper elsewhere.

```bash
curl -sk -X POST --data-binary @audio.wav $AMUX_URL/api/dictate    # one-shot transcribe
curl -sk $AMUX_URL/api/dictation/history
curl -sk $AMUX_URL/api/dictation/dict                        # custom-word dictionary
curl -sk $AMUX_URL/api/dictation/config

curl -sk -X POST -H 'Content-Type: application/json' \
  -d '{"text":"Hello","voice_id":"..."}' $AMUX_URL/api/tts    # -> {url,size,engine,voice}
curl -sk $AMUX_URL/api/tts/voices
```

---

## Small utility APIs

Thin, single-purpose — one JSON blob or a couple of routes each.

```bash
# Habits — one JSON array, whole-document replace (PUT overwrites everything)
curl -sk $AMUX_URL/api/habits
curl -sk -X PUT -H 'Content-Type: application/json' -d '[{"name":"...","...":"..."}]' $AMUX_URL/api/habits

# Weekly review — trend data + a markdown digest
curl -sk "$AMUX_URL/api/review/week?days=7"
curl -sk "$AMUX_URL/api/review/digest?file=..."

# Locally installed Ollama models — empty array (never an error) if the
# daemon/binary isn't present
curl -sk $AMUX_URL/api/ollama/models
```

---

## Connectors (generic OAuth/credential framework)

The framework Mattermost/Gmail-adjacent auth sits on top of — see "Not yet
deployed" above for which providers are actually live. `GET
/api/connectors` shows every registered provider's connection status and
which env vars it needs (masked, never the value).

```bash
curl -sk $AMUX_URL/api/connectors                          # every provider + status
curl -sk $AMUX_URL/api/connectors/accounts                  # connected accounts, all providers
# Setting a connector's credentials is the owner's (a worker is refused 403):
# ask the owner to paste the key in the Connectors tab.
curl -sk -X POST $AMUX_URL/api/connectors/PROVIDER_ID/test
```

---

## Determining the Current Session Name

```bash
echo $AMUX_SESSION
# or: tmux display-message -p '#S' | sed 's/^amux-//'
```

## Instructions

The user's request is: **$ARGUMENTS**

Parse the arguments to determine what the user wants:

- **`board`** or **`board list`** → list current board items, grouped by status
- **`board add <title>`** → add an item to the board; infer session from current tmux session
- **`board done <id>`** → mark an item done
- **`memory`** or **`memory show`** → show current session's memory content
- **`memory update`** → read the current MEMORY.md, extract useful facts from recent context, update via API
- **`sessions`** → list all amux sessions with their status
- **`workers`** → list/get/update workers via the modern `/api/workers` API
- **`schedule list`** → list all schedules
- **`schedule add <title>`** → create a new schedule interactively
- **`notes`** → list notes
- **`email send`** → compose and send an email
- **`gmail`** → Gmail OAuth account status / inbox / send
- **`calendar`** or **`cal`** → list/create/update/delete a standalone event via `/api/cal-events`
- **`telegram`** → Telegram bot status / link a chat to a session / send a message via `/api/telegram`
- **`journal`** → journal entries via `/api/journal`
- **`files`** → browse via `/api/fs`, download via `/api/file/raw`, upload via chunked `/api/upload` (see Files section)
- **`org`** → org/team/members/invites via `/api/org`
- **`groups`** → fleet group list/config via `/api/groups`
- **`torrents`** → torrent status/add/control via `/api/torrents` (needs aria2c running)
- **`graph`** or **`map`** → mind-map (`/api/graph`) or location map (`/api/map`)
- **`models`** → list models and runtimes, or run one, via `/api/inference` (see Models section)
- **`sql`** → browse schema/rows or run a query via `/api/sql`
- **`dictation`** or **`tts`** → transcribe audio or synthesize speech
- **`habits`** or **`review`** → habit tracking / weekly review data
- **`connectors`** → generic connector framework status via `/api/connectors`
- **`browser`** → browser automation help
- **`crm`** → CRM operations
- **`help`** or empty → show a brief summary of available /amux commands and APIs
- **anything else** → interpret as a natural language amux action and execute it

Always:
1. Determine the current session name first (use `$AMUX_SESSION` or `tmux display-message` or ask)
2. Use `curl -sk` (self-signed cert)
3. Format output clearly — tables for lists, key facts for status
4. After adding/updating anything, confirm with the ID and brief summary
