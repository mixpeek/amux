# amux with no connection

Owner, 2026-12-25: "use amux entirely offline, write notes, voice recorder, etc. and then when I go online it
just reliably syncs everything." Page: `static/state/readcache.mjs`, `static/state/overlay.mjs`, the outbox and
"Every read" in `app.js`. Tests: `e2e/offline-everything.test.mjs`, `e2e/offline-everything.spec.ts`,
`tests/dashboard-outage-recovery.mjs`. What waits is shown by `background-operations.md`.

## Reading

Every read is kept on the device as it is used (IndexedDB `amux-reads`, 300 MB, least recently used first out)
and asked of the network first. With no connection the last good answer is used at once; when amux was not
answering a moment ago, after 2.5 s. A refusal is shown, never hidden by a copy.

- **Read ahead,** when idle on a good link and at most every 6 hours: notes with their text, the journal, the
  calendar, recordings and the conversation list. Workers' output already was (`_offlinePrefetch`).
- **Never kept:** secrets, sign-in, terminals, streams, logs, diagnostics. Signing out clears the rest.
- **The worker list and the board** keep their own copies. Their answers are how the page knows amux is there.
- The app itself (page, code, icons, libraries) is kept by the service worker, so it opens with no connection.

## Changing

A change goes to the outbox, and `overlay.mjs` lays what is waiting over every read. The outbox is the only
record, so what is shown and what will be sent cannot disagree. A new entry or event has an id made on the
device; when amux names it, waiting changes and open screens follow. Later saves of one file join the first.

| When it is sent | |
| --- | --- |
| Order | A change waits for an earlier one about the same thing (a rename waits for the note) |
| Twice | Each change has one id for every attempt; the server runs it once |
| amux out of reach | Tried again for as long as it takes, up to a minute apart, and at once when it is back |
| The server fails (500) | 5 tries, then it says so and waits for Retry |
| A name is taken | The next free name |
| A file changed meanwhile | Both are kept: yours is saved beside it as "(offline copy ...)" |
| Refused | It stays in Background with the reason, Retry and Discard |
| Old | What a person wrote is kept for a year. A command to a worker waits for a person after a week |

**Sent now or not at all** (`_OUTBOX_NOW`, `_OUTBOX_SKIP`): secrets, which must not sit in a queue in plain
text; keystrokes, git pushes, checkouts, calls, boxes and clean-ups, which must not happen hours after the
press; sign-ins and previews, which need their answer. Offline these say that they need a connection.

The recorder, dictation and uploads have their own queues, because audio does not fit this one.

## Limits

- A browser that is not installed as an app may clear its storage: Safari after 7 days without a visit
  ([web.dev](https://web.dev/articles/storage-for-the-web)). Add amux to the home screen, or use the Mac or iPhone app.
- A service worker needs a trusted certificate. Without one, an open page works offline and a reload does not.
- A new chat, a terminal, a model run and search need amux.
- Changes are sent while amux is open. Background Sync is not used: iOS lacks it, and a second sender raced the first.
- A file bigger than 12 MB, and images inside a conversation, are not kept.
