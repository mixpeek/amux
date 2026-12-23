# Phone calls

Owner request (owner, 2026-11-12): "real-time outbound calling on my behalf", built
end to end from existing amux primitives, with calling as a first-class surface: "a tab
for workers (or global) ... which captures the capability, call logs, etc."

Owner, 2026-12-23: "reverse engineer the Grokbot application in order to build the Amux
calls functionality that allows me to make outbound calls", and "the calling should go into
a worker and use a workers context (calls are associated with workers)".

## What a call is

**A call belongs to a worker.** The owner places one from that worker's Calls tab (or the
global one, naming the worker), or the worker asks for one. A voice model holds the
conversation. It starts from what the worker knows, can ask the worker a question mid-call,
and when it ends the worker is told the outcome and carries on.

```
owner or worker ──▶ amux ──▶ call bridge ──▶ Twilio ──▶ phone
                     │  ▲        │  ▲
     worker's sidecar┘  └ live   ▼  │ audio (WebSocket)
     (brief, lookups)   state   xAI realtime voice
```

## The worker's context

It reaches the voice two ways, both through the worker's Converse sidecar
(`<worker>@converse`), which has the worker's directory, memory and history:

1. **The brief.** When the owner gives only a goal, the sidecar writes the facts the call
   needs before it is dialed. They become the call's context, shown in the drawer. A worker
   placing its own call writes the context itself.
2. **`ask_worker`**, a tool the voice has. The question goes to the sidecar, and its answer
   goes back into the call, within 75 seconds.

The voice is never handed the worker's terminal, board or messages. Whoever answers the
phone can say anything to it, so it holds only what the call needs. The sidecar is told each
time that an outsider may hear the answer, and its words pass the secret mask.

## Pieces, mapped to primitives

| Need | Primitive | Where |
|---|---|---|
| Keys (Twilio SID, token, from-number; xAI key) | connectors | the `phone` connector |
| Start a call | dashboard, CLI | New call; `amux call <number> --stdin` |
| Approval for a worker's call outside the company | the email gate's rule | a held call shows in the Calls tab |
| Results | filesystem, CRM, events | transcript file, CRM interaction `call`, `call.completed` |
| See, steer and review | dashboard | the Calls tab and each worker's own Calls tab |

## The call bridge

`crates/amux-server/src/api/calls_bridge.py`, embedded in the server. Twilio streams call
audio over a WebSocket to a public address, and the bridge relays it to xAI
(`wss://api.x.ai/v1/realtime`, `grok-voice-latest`).

**amux starts it on this machine when a call is about to be dialed** (`calls_bridge.rs`).
Tailscale Funnel makes it public only while it runs, and it exits after 30 minutes without a
call. It is its own process group, so a call survives an amux restart, which every deploy is.
Setting `AMUX_CALL_BRIDGE_URL` uses one on a server instead (`cloud/call-bridge/`).

Cloudflare's account-free quick tunnel was tried first. On 2026-12-23 none of the names it
gave out got a public DNS record (two were watched for 70 seconds each).

**amux asks; the bridge never has to reach amux.** The first design had the bridge post
events and results to amux's public address. On the owner's Mac that address did not exist
(the tunnel was unregistered) and amux's auth refuses a request from outside that carries
only a call token, so no result would have arrived. Now:

1. `POST <bridge>/calls`: `{call_id, to, from, instructions, voice, max_minutes, worker,
   transfer_to}`, answers `{provider_sid}`.
2. `GET <bridge>/calls/<id>?rev=N&wait=20`: the call as it stands, held until it is newer
   than `rev`: `{rev, phase, transcript, question, transfer, result}`.
3. `POST <bridge>/calls/<id>/control`: `{action: hangup | context | answer | transfer, text,
   qid}`.

A bridge on a server is still given `result_url` and a per-call token when amux has a public
address, and may push `/events` and `/result` as before. A result is taken once.

## In the call

The voice has five tools. A transcript line is either speech or one of these actions.

| Tool | What happens |
|---|---|
| `press_keys` | keypad tones, for phone menus and extensions |
| `ask_worker` | a fact, from the worker's sidecar |
| `ask_owner` | a decision: a push to the owner's phone, answered in the Calls tab within 90 s |
| `transfer_to_owner` | rings `AMUX_CALL_TRANSFER_TO`, else `AMUX_OWNER_PHONE`; if nobody picks up the voice comes back and carries on |
| `end_call` | hangs up once the goodbye has been heard, with the outcome |

From amux, while somebody is on the line: hang up, tell the call something, answer its
question, transfer to me. The owner may do all of it. The call's own worker may do all but
answer a question put to the owner. No other worker may touch it.

## What Grok Bot does, and what we took

Read from Grok Bot 1.13.1's own app bundle on 2026-12-23. No code was copied. The dialing
and the voice run on its servers, so only its surface can be seen from the app:

| Grok Bot | amux |
|---|---|
| Tools `PhoneCall`, `HangUpPhoneCall`, `SharePhoneCallContext`, `PresentCallQuestion` | `POST /api/calls`, and `/control` with `hangup`, `context`, `answer` |
| Server calls to check a number, hang up, transfer, retry a recording | premium-rate numbers refused, hang up, transfer |
| Transcript actions `pressed`, `shared`, `asked`, `replied`, `transfer` | the same five |
| "Your call is asking you", answered in chat or by text while the call waits | `ask_owner`: a push and the Calls tab |
| An approval card for each call, and one for sharing context | a worker's call is held; the owner's own is not |
| Recording with a waveform | not built, see below |

It has nothing like `ask_worker`: a Grok Bot call is briefed by the bot that places it.

## States

`requested` → `held` (needs the owner) → `approved` → `dialing` → `in_progress` →
`completed` | `no_answer` | `busy` | `failed` | `canceled`.

A call the owner places skips `held`, and so does one to a number on the allowlist (their
own numbers, company numbers). `approved` shows as "preparing": the brief is being written
and the bridge is coming up. Every other number is held until the owner approves that exact call (number,
goal, worker), the same rule as an external email. A standing approval can cover a
recurring kind of call. A worker can never approve.

## Instructions the voice model gets

Built by amux, not the worker, so the disclosure cannot be dropped:

1. "You are an AI assistant calling on behalf of Alex Owner." First sentence of
   every call, always.
2. The worker's goal and context.
3. Limits from the request (do not agree to payments, do not share personal data
   beyond what the context names, hang up after `max_minutes`).
4. "If you cannot complete the goal, say you will follow up, and end politely."

## The Calls tab

A global tab, one row per call, newest first: when, worker, who (contact name from the
CRM, else the number), goal, status chip, duration, outcome. Filter chips: worker,
status. A held call has Approve / Decline inline. A row opens a drawer with the goal,
the transcript (speaker turns), the outcome and summary, and links to the worker and
the CRM contact. While the call is live the drawer follows it and carries the controls. The worker's own view gets the same list filtered to it. On a phone it
keeps the one-row rule: filters scroll sideways in the top bar.

## Events

`call.requested`, `call.held`, `call.started`, `call.question`, `call.completed` (with `status`,
`outcome`, `worker`, `to`, `contact`). Documented in the event catalog, so
`amux subscribe "a call to a customer ends without a booking"` compiles.

## Testing

- `cloud/call-bridge/test_controls.py`: the bridge against a scripted voice model and phone
  line, no keys: menus, questions, transfer, hang-up, and a voice that drops.
- `crates/amux-server/tests/calls.rs`, `calls_live.rs`: the amux side against stand-in
  bridges, one that pushes and one that is asked.
- `e2e/calls-tab.spec.ts`: the tab, a worker's own tab, and a live call's drawer.
- `cloud/call-bridge/test_bridge.py`, `test_amux_e2e.py`: real xAI voices on both ends. Need
  `XAI_API_KEY`.
- The real proof is one call to the owner's own phone.

## Needs the owner

- A Twilio account and number, and an xAI API key. Both are money.
- Legal: the AI disclosure is built in. Automated calls to people who did not agree to them
  fall under the TCPA in the US.
- Recording is not built. Some states need everyone's consent, so it needs a spoken notice
  and the owner's decision. The transcript is kept either way.
