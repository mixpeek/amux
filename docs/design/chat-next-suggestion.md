# Chat: a suggested next message

Owner, 2026-12-23 (MSG-164664): "chat should have a suggested next thing. It should be
reliant on whatever the native model that is being used is, similar to how workers have the
terminal, which has the next thing."

## What the native apps do (measured on this Mac, 2026-12-23)

**Claude Code 2.1.357.** The terminal's ghost text is the CLI's own prompt suggestion, and
print mode exposes it: `--prompt-suggestions true` (needs `-p --output-format stream-json`)
adds one line after the turn's `result`:

```
{"type":"result", ..., "result":"43", "total_cost_usd":0.0105}
{"type":"prompt_suggestion","suggestion":"And one between 50 and 60?","uuid":"184aeaf3-...","session_id":"f1354fa6-..."}
```

Measured on haiku, resumed `-p` turn: the suggestion came 1.6 s after the result, then the
process exited. The first turn of a new conversation produced none (the CLI skips it), and
so did a one-shot `-p` with no prior turn. The CLI makes the call itself, with the session's
model and cache; amux pays nothing extra and cannot see that cost (`total_cost_usd` covers
the turn only). The binary also names the internals: `prompt_suggestion_generate`,
`promptSuggestionUnusedStreak` (it backs off when suggestions go unused) and
`skip_prompt_suggestion`.

**Codex CLI 0.180 (`codex exec --json`).** No suggestion event. A turn is
`thread.started`, `turn.started`, `item.completed` (agent_message), `turn.completed`, and
the binary has no suggestion strings.

**ChatGPT.app (which now bundles the Codex app, `Contents/Resources/app.asar`).** Its
suggestions are "ambient suggestions" on the Codex home page, separate from follow-ups after
a turn. They come from a separate model call (`ambientSuggestionsModel: "gpt-6-luna"`, from
the dynamic config `codex-app-model-routing`), and a second call classifies each candidate
for safety ("Classify Codex ambient suggestion candidates for policy safety"). The feature is
behind a flag (`ambientSuggestions`, default false) and a setting
(`ambient-suggestions-enabled`, false in `~/.codex/config.toml` here). Nothing in the app
suggests the next message after a chat reply.

## Design

The suggestion comes from the chat's own provider and model, with no call amux makes on
its own (ethos 2 and 9):

- **Claude:** every chat turn passes `--prompt-suggestions true`, and `chat_stream.rs` turns
  the `prompt_suggestion` line into a `suggestion` event. This is the same text the worker's
  terminal shows. The flag is only passed when the installed CLI's `--help` lists it, checked
  once per server process, because an older CLI rejects an unknown option and the turn would
  fail (`chat_suggestions_supported` / `chat_suggestions_unsupported`). The turn waits up to
  10 s past its result for the suggestion (`SUGGESTION_EXIT_GRACE`) and stops waiting as soon
  as it arrives. A CLI that decides on none exits at once.
- **Codex:** it has no native suggestion, so the same turn is asked for one. The prompt Codex
  reads ends with an instruction to close the reply with `amux-next: <next message>`.
  `split_next` cuts trailing marker lines from the reply before any client sees it (a Codex
  message arrives whole). It costs a few output tokens and no second call.
- A second model call per turn was rejected. Neither provider needs one, and it would bill
  every finished turn whether or not anyone looks.

The suggestions (at most 3) are saved on the assistant message as `suggestions` with
`suggestion_source` (`provider` or `in_turn`), so a reload shows them. Each finished turn
logs `chat_suggestion_produced`, `chat_suggestion_missing` or `chat_suggestion_dropped`
(failed or stopped turn).

**Dashboard:** the newest reply's suggestions show as dashed chips under it, on the owner's
side. Tapping a chip or pressing Tab in an empty box puts the text in the message box with
the caret at its end. It never sends. The chips hide while the box has text and go away when
a turn starts, and a failed or stopped reply shows none. `chat_suggestion_used` is tracked
when one is taken.

**Off switch:** `AMUX_CHAT_SUGGESTIONS=0` at any scope (worker, group, global) or in the
server env.

## Tests

- `chat_stream.rs`: a real Claude `result` + `prompt_suggestion` pair, a Codex reply with an
  `amux-next:` line (cut from every delta), and `split_next` edge cases.
- `e2e/chat-next-suggestion.spec.ts`: tap and Tab fill the box and send nothing, typing hides
  the chips, and a busy, failed or older reply shows none. It runs on desktop, mobile and
  ios-safari.
