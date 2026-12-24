# Converse: capability issues and expectations

The owner's running list of what Converse (the voice mode that acts as a worker:
`ios/AmuxApp/Sources/ConverseBridge.swift`, `ConverseCore.swift`, and the page's
Converse view in `crates/amux-dashboard/static/app.js`) has to do. Each entry
names the expectation, when the owner set it, and how to check it. New entries
go at the bottom with the next number. An entry stays until the owner retires
it; record status changes under the entry instead of deleting it.

## 1. Offline and spotty networks

Set by the owner, 2026-12-12 (MSG-144749, MSG-144754).

- Converse keeps working when the connection drops and when it comes back.
- Nothing said is lost, and nothing is sent or transcribed twice.
- Transcription (conversion) and the steps around it pick up safely after a
  reconnect: audio taken while offline is queued and processed once.

How to verify: in the iOS simulator and in the e2e suite, take audio with no
network, cut the connection mid-turn, restore it, and confirm every utterance
is processed exactly once and the queue drains.

Status: open.

## 2. A dedicated Converse sidecar is the default target

Set by the owner, 2026-12-12 (MSG-144754).

- By default Converse talks to its own sidecar, separate from the worker's chat
  and its terminal.
- Converse sends to the terminal or to chat only when the owner asks for that,
  never on its own.
- Converse keeps a log of every interaction.

How to verify: start Converse on a worker and confirm nothing reaches the
terminal or chat until the owner asks; confirm each exchange appears in the
Converse log.

Status: open (2026-12-12).

Status: built 2026-12-13. Converse's questions go to its own sidecar, `<worker>@converse`, which runs on the Chat tab's engine (the worker's directory, model, flags, rules and vault) with its own conversation and state. `ask_chat` uses the Chat tab and `tell_worker` uses the terminal, and each only when the owner asks. Every exchange, tool call and log event is saved with the conversation.

Status: retired 2026-12-19 by the owner (entry 14): the sidecar added friction. The voice now acts as the worker directly and messages the worker itself.

## 3. Without a board, an internal ledger

Set by the owner, 2026-12-12 (17:49, and restated the same evening).

- A worker whose board is off (an isolated worker starts that way) cannot track issues as
  board cards. Until such workers get a board path, Converse issues are tracked
  in this file, and Converse uses worker-scoped APIs where they exist.
- Prefer amux primitives (files, schedules, messages, memories) over anything new.

How to verify: an isolated worker can record and read a Converse issue with no
board call, and the record is a file in the repo.

Status: superseded 2026-12-13 (owner: Converse should not keep "its own
ledger independent of the board"). Tasks go on the worker's board, the one
shared record. A worker without a board gets one explicitly (records only),
from itself, from a peer with a reason, or from the owner. See
`docs/design/task-handoff.md`. This file stays as the owner's specification
for Converse, not as a task tracker.

## 4. Every worker capability, as chat has

Set by the owner, 2026-12-12.

- Converse can use any worker-scoped capability chat can: peek, dictation,
  schedules, the terminal, tasks and the like.
- Converse can make every tool call the worker can make.

How to verify: from Converse, peek a worker, start a dictation, create and
list a schedule, send to the terminal on request, and read the worker's tasks;
each succeeds and is logged.

Status: open (2026-12-12).

Status: built 2026-12-13. The voice has the worker's amux tools (`amux_*` as the worker, scoped by its reach and boundaries), `worker_status`, `read_terminal`, `worker_board`, `ask_worker` (sidecar), `ask_chat` and `tell_worker`. Typed text reaches the voice the same way speech does, in the browser and in the iOS app.

## 5. The live output comes first

Set by the owner, 2026-12-12.

- The Converse screen gives most of its space to the real-time output of what
  Converse is capturing and sending.
- That output is rich and streams fast.
- The toggle between transcript and log stays.

How to verify: during a Converse run the live output updates as speech and
actions happen, with no visible lag, on a 375 px phone and a desktop.

Status: open (2026-12-12).

Status: built 2026-12-13. The hero (robot, title and chips) is gone. One slim status row sits above the transcript, which shows the whole conversation (up to 200 turns) and gets most of the height. The settings start folded behind Voice, and the retention notice moved inside them. On a phone, Type swaps the controls row for a typing bar, so there is still one row below.

## 6. Search and history

Set by the owner, 2026-12-12.

- Search across everything Converse has captured and sent.
- Previous runs, listed by date, for each worker.

How to verify: a phrase from a past run is found by search, and that run opens
from the worker's history by its date.

Status: open (2026-12-12).

Status: built 2026-12-13. `GET /api/converse/search?q=&worker=` matches every word of the query against what was said, the log events and the tool calls. The history sidebar has a search box whose results open the run.

## 7. A global Converse page

Set by the owner, 2026-12-12.

- One page lists every Converse run across all workers.

How to verify: runs from two workers both appear on the page, newest first,
and each opens.

Status: open (2026-12-12).

Status: API built 2026-12-13 (`GET /api/converse/conversations`, every worker's runs, newest first). The page itself is still open.

## 8. A robust peek

Set by the owner, 2026-12-12.

- Converse can view a worker's peek.
- The peek API returns everything peek shows, the same way over HTTP, MCP and
  any other surface, and its answer is easy to follow.

How to verify: the same peek read over HTTP and over MCP returns the same
content, and the response says how much it holds (lines, whether it is the
current screen only).

Status: open.

## 9. Current state and a real understanding of the work

Set by the owner, 2026-12-13.

- Converse answers from the worker's state now, not from a snapshot taken
  when the call began.
- It understands what the worker is doing well enough to explain it, and it
  is powered by the worker's own tools.
- It follows current practice for voice agents.

How it is built (current practice, 2026):

- A fast voice model holds the conversation and hands anything that needs
  reading or reasoning to a strong backend agent through a tool. Here the
  voice is OpenAI Realtime and the backend is the worker's chat companion
  (`ask_worker`), which has the worker's files, code and tools. OpenAI's
  voice-agent guide calls this delegation. Speaking rules live in the voice
  prompt; the work lives in the backend.
- Live context. The call polls `GET /api/converse/<worker>/context` every 12
  seconds. When a fact changes (status, card, open cards, messages, latest
  reply), the page adds a `[live update]` system item that asks for no reply.
  Facts are compared with their ages removed, so a ticking clock is not
  counted as a change. The native iOS call gets the same update through the
  bridge's `inject` op.
- `worker_status`, an instant read-only tool, gives the voice the same facts
  whenever it needs them. The prompt tells it to call this tool before
  answering any "what is it doing" question.
- The delegate hears the conversation. An `ask_worker` request carries the
  recent turns (up to 3000 characters), so the chat answers the question the
  owner actually asked.
- The prompt follows OpenAI's Realtime prompting structure: role, tone,
  keeping current, tools with preambles, confirmation (reads freely, writes
  after one sentence of intent, "done" only after a tool succeeds), and
  unclear audio.
- Semantic VAD (`eagerness: auto`) ends a turn when the thought is finished,
  so a pause mid-sentence is not taken as the end of the turn.

How to verify: `e2e/converse.spec.ts` (OpenAI Realtime test). An age change
sends nothing. A status change sends one system item holding only that fact.
An `ask_worker` request carries the owner's transcribed words. On a live
call, ask "what is it doing right now" while the worker changes state, and
the answer names the new state.

Status: built 2026-12-13. Open items:

- `ask_worker` still holds the turn while the chat works (up to 150 s). The
  next step is to make it asynchronous: return at once, then add the answer
  and a reply when it lands.
- The native iOS `inject` op needs the next iOS build.

## 10. Per-worker settings, and the microphone is never left on

Set by the owner, 2026-12-13.

- Voice, personality and an idle auto end are set per worker, with sensible
  defaults: the server's voice (marin), the default personality, and 5
  minutes. Every one of them reaches the call. The OpenAI voice and the tone
  of the instructions come from the mint, and the idle clock runs on the page
  and natively in the iOS app.
- A call ends by itself after the idle time with no one talking, no reply
  playing and no tool running. 0 means never.
- On iOS the call keeps running while the app is minimized (the native call
  runs under the audio background mode). The app polls the worker's live
  context itself, so that continues in the background too.
- Dictation releases the microphone when the take ends, on the Mac (the bar
  listens only while fn is held) and on the iPhone (the page stops its tracks,
  and the app deactivates its audio session so other audio resumes).

How to verify: `e2e/converse.spec.ts` ("per-worker settings stick ...")
checks the defaults, changes every setting through the form, checks that
each one sticks after a reload and that a bad value is refused, ends an idle
call by itself, sends typed text to the voice, and finds the run by search.
`ConverseCoreTests` checks the native idle clock, typed text and the
changed-facts diff.

Status: built 2026-12-13. The native pieces (idle end, context polling,
typing, releasing the audio session after dictation) reach the phone with
the next iOS app build.

## 11. The voice reaches everything its worker has

Set by the owner, 2026-12-18: "converse in worker is still buggy ... it can
access everything a worker can it can open sidecar review peek outputs
everything".

- Sidecars. `worker_sidecar` lists, opens, reads, types to, presses keys in,
  stops and starts the worker's named sidecars, through the routes the
  Sidecars tab uses. Opened with a task, it types the task once the sidecar's
  prompt is drawn. A name that fits none or several is answered with the
  choices.
- The newest lines. A terminal read (the worker's or a sidecar's) keeps its
  newest end when it is too long for voice. It used to keep the oldest.
- Nothing is out of reach because it is long. A cut result says which part it
  is, and `read_more` reads the next one from the conversation's tool log.
- Every tab of the worker view (messages, steering, outputs, files, tasks,
  memory, schedules, outbound, git, logs, transcripts) reads through
  `amux_call` as the worker.
- A result is always spoken. A tool that answered before the reply that called
  it had finished asked OpenAI for the next reply too early and was refused.
  The page now asks once that reply is done.
- A question to the sidecar agent (`ask_worker`) no longer holds back the
  answers of the quick tools called with it.

How to verify: `e2e/converse-reach.spec.ts` drives the real tool route with
nothing stubbed (with `AMUX_E2E_TMUX_SPAWN=1` the sidecars are live
terminals). `e2e/converse.spec.ts` checks the reply order in a call. On a live
call, say "open a sidecar called review and have it review the last change",
then "what did the review say".

Status: built 2026-12-18. Open item: the native iOS call asks for its next
reply in its own code, so the reply-order fix there needs an iOS build.

Status: 2026-12-22. The iOS app now holds a tool result's `response.create`
until the running reply's `response.done`, as the page does
(`ConverseCoreTests.testAResultDuringAnActiveReplyWaitsForItsDone`). It reaches
the phone in the next TestFlight build.

## 12. GPT-Live is the voice, and it can be shown things

Set by the owner, 2026-12-19: "integrate gpt-live-1.2 the new voice model (this
one has differences from the realtime model we used)".

- The voice is `gpt-live-1.2` (`AMUX_CONVERSE_REALTIME_MODEL`). It listens while
  it speaks. The server opens the call from the page's offer, so the OpenAI key
  and the session setup stay on the server (`converse_live.rs`).
- The voice has no tools. It hands work to a second model
  (`AMUX_CONVERSE_BACKEND_MODEL`, default `gpt-6-sol`), which has the same worker
  tools and the same refusals as before.
- **Show** shares the camera, or a screen or window, with the voice during a
  call. Nothing is captured until it is pressed, and Stop turns the camera off.
- A refused Live session continues on `gpt-realtime-2.1`, and the log says so.
- The iPhone app's own call stays on `gpt-realtime-2.1`. Live over a WebSocket
  takes only the real API key, so the app would need a relay on this server.
- Cost (OpenAI, 2026-12-19): $0.05 a minute, $0.07 while sharing a view, plus the
  tokens of the second model. The saved conversation shows the minutes used.

How to verify: `e2e/converse.spec.ts` ("Converse (GPT-Live)"), then one real
call: ask for the worker's status, talk over the answer, and show it a screen.

Status: built 2026-12-19.

## 13. One call, one sidecar, scoped to its worker

Set by the owner, 2026-12-18 (MSG-156614, MSG-156618, MSG-156622, MSG-156638,
MSG-156643).

- Work goes through the sidecar. The call's first request opens it, on a fresh
  conversation. It stays open for the call and closes when the call ends, with
  any turn still running. Named sidecars the voice opened in that call close
  too. The owner's own sidecars are never touched. A call nobody ended (a
  closed page, a crashed phone) is over after 15 minutes with no sign of life.
- The voice says that hanging up stops the work, when it sees that coming.
- Same reach as the worker. The call starts with the names of every worker its
  worker may message. A message the owner asked for is sent without asking
  again.
- Orientation without digging. The voice always has the question on screen with
  its choices, the newest lines of the terminal, the status, the card and the
  latest reply. A question appearing or being answered is a live update. The
  terminal is read when asked, because it redraws every second.
- A sidecar starts with its worker's rules plus a short note: which worker it
  belongs to, how to see that worker's terminal, cards and settings, and its
  limits.
- A sidecar messages exactly the workers its worker can. It reads only its own
  worker's sessions, cards, messages, logs and files (`sidecar_scope.rs`).
  `amux peek` refuses another worker too.

Limit, stated plainly: the read rule covers the amux API and `amux peek`. A
sidecar's CLI runs as the same macOS user as every worker, so its own file
tools are told the rule and are not held to it. Holding them needs an OS
sandbox.

How to verify: `e2e/converse-sidecar-session.spec.ts`. In the log:
`converse_sidecar_opened`, `converse_sidecar_stopped`,
`converse_named_sidecars_stopped`, `sidecar_read_refused`.

Status: built 2026-12-18. The open and close part was first built by amux-cloud
on 2026-12-16 (9563596b3) and never landed.

## 14. No sidecar: the voice acts as the worker, and the call is logged in Messages

Set by the owner, 2026-12-19 (MSG-157658): "this sidecar thing that we created
is ... introducing too much friction"; Converse "should have access to
everything that the worker has access to", with "a log of the messages that
the converse service sends. Maybe that should be in the messages tab". This
retires entry 2 (a dedicated Converse sidecar as the default target) and
the voice's use of entry 13's per-call sidecar: the voice no longer has
ask_worker, so no call opens one. Entry 13's reach, its read scope for
sidecars and the closing of named sidecars at the end of a call still hold.

What OpenAI documents for GPT-Live (developers.openai.com, guides `live`,
`live-delegation`, `voice-server-controls`, read 2026-12-19):

- The voice delegates to a Responses model that carries function tools; the
  app returns each result with `response.item.create` and then
  `response.create`.
- A server can attach to a browser-started session
  (`wss://api.openai.com/v1/live/sessions/{id}/attach`, the API key) and run
  the tools there. "If both connections receive a function-call event,
  execute the function once." The attach replays the last 3 seconds, so
  events are deduplicated by `event_id`.
- Results that arrive later go in as `session.commentary.append` (spoken) or
  `session.thinking.append` (quiet), each at most 500 tokens.

How it is built:

- No second agent. `ask_worker` (to `<worker>@converse`, up to 150 s) and
  `ask_chat` are gone from the tool list. The model that calls the tools reads
  the worker's files itself (`worker_files`: list, read, search, as the
  worker), its terminal, board and sidecars, and the amux API as the worker.
- The worker is messaged (`tell_worker`) for what only it knows or work it
  should do. Its reply comes back into the call as commentary when it lands.
- Other workers: `message_worker` sends as the worker to any worker it may
  message (its groups); one outside its reach is refused with the send path's
  reason.
- The server runs the tools (`converse_sideband.rs`). The page carries the
  audio and posts each call too; a call id runs once whoever asks
  (`run_once`). If the attach fails, or a deploy restarts the server mid-call,
  the page gives OpenAI the result instead.
- The log: each call is one thread in the caller's direct message with the
  worker (`d:<worker>|<person>`) in Messages: what the owner said, what the
  voice said, each tool used and the worker's replies. A log line is never
  delivered to the worker and never sends a push.

How to verify: `cargo test -p amux-server --lib -- converse` (the sideband
against a stub attach socket: one result per call, one next reply). Then one
real call on a private server with a real worker: ask about a file, have the
worker asked something, message a worker in its group and one outside it, and
read the thread in Messages.

Status: built 2026-12-19. The native iOS call (Realtime over WebSocket) cannot
be attached to: its tools run through the app, and its log is written from its
saves (`converse_log.rs`), as are typed lines. Open: the `<worker>@converse`
lane is no longer used by OpenAI calls; its code and the page's `ask_worker`
handler can be removed.

## 15. A call that cannot connect says why

Found 2026-12-22 (the owner's 6:15 PM screenshot: a call on a customer worker that
showed "Nothing has happened yet"). The OpenAI account amux uses ran out of
credits. OpenAI still mints the session key, then sends `insufficient_quota` /
`credit_balance_exhausted` on the socket and closes it with code 1013. The
iPhone app treated the close as a network drop, reset its retry count before
the socket had proven itself, and re-minted a key every few seconds with no
audio and nothing on screen.

- An error no reconnect can fix (no credits, a bad key, no such model) ends
  the call and says what to do, in the app (`ConverseCore.fatalCodes`) and on
  the page (`_VX_FATAL`).
- The app counts a connection only after OpenAI's first event, and a network
  change no longer resets the retry count, so a refused socket stops after 5
  tries.
- Each native reconnect and error reaches the server log as a
  `converse_native_reconnect` / `converse_native_error` beacon, with OpenAI's
  reason.
- The app's saved record carries `audio_in_ms`, `audio_out_ms` and audio
  tokens. Before, every native call logged zero audio whether or not audio
  flowed.
- The app's user agent is `AmuxApp/<build>`, so a report names the build.

How to verify: `ConverseCoreTests` (no-credits, ordinary-error and audio-count
cases) and `e2e/converse-fatal.test.mjs`. On a live call with no credits, the
call ends with "The OpenAI account amux uses has no credits left".

Status: built 2026-12-22. Converse itself works again once the account has
credits.
