# Granola, Wispr Flow and Athena: what they do, what amux took

Date: 2026-12-23. Companion to `fireflies-vs-amux-2026-12-23.md`. Earlier Athena studies: `athena-mac-app-teardown.md`, `athena-vs-amux-2026-12-20.md`.

## How they were studied

Read from the copies installed on the owner's Mac. None was launched, no personal data was opened and no server was called.

| App | Version | Craft Anything 0.7.0 |
|---|---|---|
| Granola | 7.971.5 | Electron (ev_1afa7f49…, fuses ev_e49f508a…) |
| Wispr Flow | 1.6.1483 | Electron (ev_0b0522a3…, fuses ev_a743ef48…) |
| Athena | 0.1.1804 | Electron (ev_74f24185…, fuses ev_2b472d7e…) |

Much of Granola and some of Wispr Flow is switched by settings from their servers. The numbers here are the ones in the apps. What each company has turned on for real users is unknown.

## Granola: meetings

- **Noticing a call.** A helper asks macOS every second which apps use the microphone and matches about 40. It asks after 2 s, holds back in a lobby, and stays quiet for 120 s after asking.
- **Ending.** When no app holds the microphone it stops within 5 minutes of the calendar end. Otherwise a model reads the transcript and decides whether the meeting is over.
- **Sound.** Microphone and system sound, 16 kHz mono in 100 ms pieces. Sound is not kept by default.
- **Words.** Deepgram by default, with two other services to fall back on. Two minutes of sound are held for replay after a dropped connection.
- **Names.** It reads the active speaker from Zoom, Teams or Meet. On a two-person Zoom call it uses the other person's name.
- **Notes.** Typed notes and the transcript go to a server prompt. Templates give the headings, and longer meetings get more of them.

## Wispr Flow: dictation

- **Start.** Key down starts the microphone, the context request and the connection together. No early listening was found, and no speech model on the Mac.
- **Context.** App, address, words on screen and 500 characters each side of the cursor. Text-box contents are on by default. amux sends the app and window title unless more is switched on.
- **Paste.** The clipboard hands the text over when an app asks for it. That is how it knows a paste worked.
- **Speech commands.** "Press enter" at the end sends the message.
- **Limit.** A warning at 19 minutes and a stop at 20.
- **Selected text.** Shortcuts and speech rewrite a selection in place.

## Athena: dictation, what changed since 0.1.1686

- `join`: reads what is before the cursor, then fits the space and the first capital.
- `paste-armed`: a paste helper is started early, so the paste itself is quick.
- The speech stream opens before it is needed, and stops doing so after repeated waste.

## What amux took

| Piece | From | Where in amux |
|---|---|---|
| The other person's name on a two-person call | Granola | `only_other`, `them_name`; from the calendar event, and it can be corrected |
| Note formats, picked for you or by you | Granola | `FORMATS`; seven shapes |
| Cleanup before the paste, with the app as context | Wispr Flow, Athena | Mac bar to `/api/dictation/clean` |
| Space, capital and full stop fitted to the cursor | Athena | `dictJoin` |
| Knowing whether the paste landed | Wispr Flow | `ClipboardOffer` |
| "Press enter" at the end | Wispr Flow | `dictPressEnter`, off by default |
| "Scratch that" | Wispr Flow (it shows a tip for the phrase) | `scratch_that` |
| A warning one minute before the limit | Wispr Flow | Mac bar |

amux already had: listening before the hold is confirmed, speech recognition on the Mac, a dictionary that learns from edits, snippets, and muting other sound.

## Not taken yet, in order

1. **Rewrite selected text by voice** (Wispr Flow). The biggest gap left in dictation.
2. **Off the record** (Granola). Hearing the phrase offers to delete from that point. amux keeps the sound, so the sound must go too.
3. **A smarter end of meeting** (Granola). Use the calendar end and the last lines to tell a dropped call from a finished one.
4. **Names on group calls** (Granola). Needs the active speaker from the call app, which breaks when that app changes.
5. **A brief before a meeting** (Granola): past recordings with the same people and what was left open.
6. **A writing style per kind of app** (Wispr Flow).
7. **Leave your side out while you are muted in the call** (Granola).
