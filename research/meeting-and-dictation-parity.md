# Meetings and dictation: every capability of Fireflies, Granola, Wispr Flow and Athena, and where amux stands

Asked for in MSG-164008, MSG-164194 and MSG-164643 (owner, 2026-12-23): go through each app's full experience and its marketed features, and put them in amux.

Marketed features were read from each company's site and help pages on 2026-12-23. How each app works inside: `fireflies-vs-amux-2026-12-23.md`, `granola-wispr-athena-vs-amux-2026-12-23.md`.

**State:** `have` was in amux before; `built` is written and not on main yet; `next` and `later` are the order of work; `no` is left out, with the reason.
**Used:** the feature was tried in the real app, not only read about.

## Meetings

| Capability | Fireflies | Granola | Wispr | Athena | amux |
|---|---|---|---|---|---|
| Record a call with no bot, both sides | yes | yes | yes | yes | built |
| Notice a call and offer to record | yes | yes | yes | yes | built |
| Stop when the call ends | yes | yes | yes | yes | built |
| Screen with the sound in one recording | paid | no | no | yes | built |
| A notetaker that joins from a link | yes, used | no | no | yes | next 1 |
| Notetaker joins from the calendar | yes | no | no | yes | next 1 |
| Notice in the call's chat, with pause and leave | yes, used | yes | consent text | yes | next 1 |
| Live words | 1.0 to 2.2 s, used | yes | yes | yes | built |
| Notes that build during the call | yes, used | no | no | no | next 2 |
| Catch up, summarize so far, action items, ask | paid credits | yes | yes | in chat | built |
| Suggested questions during the call | paid credits | yes | no | no | next 2 |
| Speaker names from the call | yes, used | yes | yes | yes | built for two people; next 1 for groups |
| Your mic left out while you are muted | yes | in code | no | no | next 3 |
| Your typed notes merged with the AI's | yes | yes | yes | no | built |
| Note formats | yes | templates | no | no | built |
| Saved prompts run on one or many meetings | AI Skills | Recipes | Ask Wispr | in chat | next 4 |
| Questions across all meetings | paid | yes | yes | yes | next 4 |
| Brief before a meeting | paid | paid | no | no | next 4 |
| Follow-up email drafted | paid | paid | no | yes | next 4, held for the owner to send |
| Pictures of what others share | paid | yes | Meet only | video | later |
| Off the record | no | paid | no | no | later |
| A phrase that adds a follow-up in the call | no | yes | no | yes | later |
| Talk time, pace, questions, fillers | yes | no | no | no | built |
| Import from another notetaker | no | no | yes | no | later |
| Share a note by link, folders | yes | yes | yes | yes | recordings by link: have; folders: later |
| Meetings given to someone who acts on them | integrations | integrations | MCP | procedures | have (workers) |
| Compliance certificates, single sign-on tiers | yes | yes | yes | yes | no: a company matter, outside Record |

## Dictation

| Capability | Fireflies | Granola | Wispr | Athena | amux |
|---|---|---|---|---|---|
| Hold a key and speak in any app | yes | yes | yes | yes | have |
| Hands-free with a double tap | yes | yes | yes | yes | with the `speech-to` change |
| Recognition on the Mac, works offline | no | no | not found | no | have |
| Words cleaned before they are pasted | yes | yes | yes | yes | built |
| Fitted to the sentence at the cursor | not checked | not checked | not checked | yes | built |
| Says when a paste did not land | yes | not checked | yes | no | built |
| Dictionary that learns from your edits | yes | terms | yes | yes | have |
| Snippets | yes | no | yes | yes | have |
| Drops fillers, spoken lists | yes | yes | yes | yes | have |
| "Scratch that", "press enter" | press enter | no | both | no | built |
| "2, actually 3" becomes 3 | not checked | no | yes | no | next 5 |
| Rewrite selected text by voice | yes | no | yes | no | next 5 |
| A writing style per app | cleanup style | yes | yes | no | next 5 |
| How much to clean: none to high | yes | no | four levels | two levels | next 5 |
| Mute other sound while speaking | yes | not checked | yes | yes | have |
| File and variable names in code editors | no | no | yes | no | later |
| Scratchpad | no | no | yes | no | later |
| Usage numbers | yes | no | yes | yes | have |

## Order of work

1. **Notetaker.** Paste a link, or let the calendar send it. It joins as a named guest, says it is recording, takes "pause" and "leave" from the chat, and records into the Record tab with each person's name from the call.
2. **Notes that build by themselves** during a meeting, and suggested questions.
3. **Mute follow.** Read the mute button of Zoom, Teams and Meet and leave the microphone out while it is on.
4. **Across meetings.** Ask all meetings, saved prompts, a brief before a call, a follow-up email that waits for the owner.
5. **Dictation.** Rewrite selected text, spoken corrections, a style per app, cleanup levels.

## Still to be tried in the real apps

- Athena: its notetaker in a call, then dictation.
- Granola and Wispr Flow: a passive recording of the scripted call, and dictation. Both listen to the Mac's sound, so they run when the owner is away from it.
