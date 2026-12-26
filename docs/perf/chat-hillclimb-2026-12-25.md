# Chat hillclimb, 2026-12-25

Owner requests: "Profile and hillclimb the speed of chats (scratch/home chats and work chats)
and make sure anytime we have chat it uses the same primitives", then the chat UI, streaming
and formatting, then a chat whose last words were "Waiting on that query".

The Mac ran at load 30 to 130 on 28 cores throughout. Ratios hold better than absolute times.

## Where a turn's time went

| Phase | Measured before | Change |
|---|---|---|
| A worker's Chat context, built before the model starts | 2.2, 9.8 and 28.5 s (three logged turns) | read together; git no longer waited on past 0.4 s (`chat_worker/git_facts.rs`) |
| Claude Code start to first word | 4.0 to 6.3 s cold, 1.8 to 2.2 s in a process already up | booted while you type (`chat_worker/warm.rs`) |
| Output noticed by the server | every 100 ms | every 16 ms while text flows, 80 ms when quiet |
| Last word to "done" on the page | 1.6 to 3.7 s | the page stops saying "responding" at the provider's `result` |
| Reading a chat's history | 8 to 18 ms warm, up to 1.8 s cold: it walked every chat's rows | 0.1 to 0.5 ms, the lane's own rows |

`git status` alone was 3.8 s in amux and 25 to 32 s in mixpeek, so every mixpeek Chat message
sat through its 5 s timeout and was then told "0 changed files", which was false.

Every reply now stores `timing` (`warm`, `prompt_ms`, `started_ms`, `first_ms`,
`first_text_ms`, `answered_ms`) and `chat_turn_completed` logs it.

## The page

`node scripts/chat-bench.mjs <old static dir>`, a 120-message chat, runs in the order old, new,
new, old:

| | Before | After |
|---|---|---|
| One stream event redrawn | 55 to 71 ms | 1.0 to 1.1 ms |
| Sending a message | 55 to 80 ms | 16 to 17 ms |
| A reply finishing | 52 to 58 ms | 23 to 25 ms |
| Paints for a 1,842 character reply arriving in 120 character bursts | 16 | 134 to 142 |

A message whose HTML did not change keeps its element. Text that has arrived is revealed over
about a fifth of a second. A chat opens on its newest 60 messages and loads earlier ones as you
scroll up. While the stream is up, the 15 s re-read of the whole history is gone.

## An answer nobody saw

A model can start a background job, say it is waiting and end its turn. The CLI stays up and
answers when the job ends. amux had stopped reading and deleted the output file, so that
answer was lost. Five chat turns in that day's log ended this way. `chat_worker/background.rs`
follows the output to its end, across a server restart, and records each later answer as a
reply of its own.

## One set of primitives

| Surface | Engine | Stream | Drawn by |
|---|---|---|---|
| Home chats, a worker's Chat tab, chat workers | `chat_worker.rs` | `_chatStream` | `_chatRender` |
| Converse | `chat_worker.rs` | `_chatStream` (had its own) | voice |
| Home requests | Messages | none | `_chatBubble` (had the Messages post) |
| MDAI "talk to this node" | its own structured edit | none | `_chatBubble`, `_chatMarkdown` (had its own bubble) |
| Home Work, before its terminal is up | terminal | none | `_chatBubble` (had its own copy) |

Home Work stays a raw terminal, as asked on 2026-12-22. Its page now loads while the CLI boots
instead of after it. People's channels in Messages keep their own layout.

## Not done

- Codex chats always start cold: `codex exec` takes no message after it starts.
- A message sent while a background job is running starts a second process on the same
  conversation, as before. Both answers are shown.
- The first message of a chat opened by voice or the API is cold.
