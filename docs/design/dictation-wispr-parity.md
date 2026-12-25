# Dictation: Wispr Flow parity

Owner request (MSG-165754, 2026-12-24): "To our dictation, we should have formatting, and clean up
like if I make a mistake or say oh sorry or whatever it should be handled like wisprflow look at
all wisprflow capabilities put that all in our dictation".

Sources read on 2026-12-24: wisprflow.ai, wisprflow.ai/features, wisprflow.ai/whats-new,
docs.wisprflow.ai (help center and the Command Mode article,
docs.wisprflow.ai/articles/4816967992-how-to-use-command-mode).

## Where cleanup happens in amux

- `crates/amux-server/src/api/dictation_clean.rs`: `clean()` runs the rules (`before_model`), then
  one meta-task model call, then profanity masking and snippets (`after_model`).
  `POST /api/dictation/clean` is what the Mac bar calls between key release and paste.
- `crates/amux-server/src/api/dictation.rs`: engines, the Gemini prompt that lays a take out as
  it hears it (`dictation_prompt`), the model prompt and its word guard (`format_prompt_with`,
  `formatting_kept_words_with`), the dictionary and learning.
- `desktop/amux-dictbar.swift`: the Mac 🌐 bar. It already sends the frontmost app's name and
  bundle id as cleanup context (`DictClean`), plus window title, text around the cursor and the
  selection when those switches are on.
- `crates/amux-dashboard/static/app.js`: the Dictation tab (`_dictRenderSettings`,
  `_dictCleanupRows`).

**The finding that matters most.** On this Mac the meta-task model route is the `claude` CLI
(no `ANTHROPIC_API_KEY`, no ollama), and the model gate skips the CLI for any budget under 8 s.
The Mac bar's budget is 800 ms. So every Mac bar take got the rules only
(`verdict=dictation_format_cli_only`, measured live on `d82bdb8ef`). Even when the model did run,
its prompt said "return the SAME words" and its guard rejected any answer that dropped more than
5% of the spoken words, so a self-correction could never get through.

## Capabilities, mapped

| Wispr Flow capability | amux before this work | Where |
|---|---|---|
| Backtrack and self-correction ("5, actually 6pm", "no wait", "sorry, I mean") | Partial: only "scratch that" / "strike that" as a rule. The model was told not to drop words and its guard refused it. | `dictation_clean.rs` `scratch_that`; `dictation.rs` `format_prompt_with`, `formatting_kept_words_with` |
| Filler removal (um, uh, pauses) | Exists for um/uh/erm by rule; "like", "you know" only via the model, which rarely ran | `strip_fillers`, `formatting_instructions` |
| Stutter and repetition removal ("the the", restarts) | Missing | none |
| Automatic punctuation and capitalization | Partial: from the engine (Gemini, Whisper) or the model; Apple's on-device text gets none when the model is skipped | `dictation_prompt`, `format_prompt_with` |
| Paragraphs | Partial: Gemini and the model are told to; spoken "new paragraph" only with the spoken-punctuation switch | `LAYOUT_RULES`, `spoken_punctuation` |
| Auto Cleanup levels (None, Light, Medium, High) | Partial: four separate switches (filler, spoken punctuation, numerals, profanity) | `Formatting` |
| Spoken numbered lists | Exists: rule plus model | `format_spoken_list`, `LAYOUT_RULES` |
| Bullets, "new line", emoji, email and URL formatting | Partial: "new line" behind a switch; bullets, emoji, "at ... dot com" missing | `spoken_punctuation` |
| Code formatting (camelCase, snake_case, CLI commands) | Missing | none |
| Styles: tone per app (formal, casual, very casual) | Missing. The app name reached the prompt as context only | `TargetContext::prompt_block` |
| Personal dictionary | Exists: terms and corrections, fed to Gemini, OpenAI keywords and Whisper; applied by `correct_words`. Not given to the cleanup model | `dictation_vocab`, `openai_vocab`, `local_vocab_prompt`, `correct_words` |
| Dictionary learns from corrections after a paste | Exists: an edit in history proposes a term, a model judge decides, a never-learn list blocks | `add_dict`, `judge_learned_word`, Mac bar `DictLearn` |
| Terms from CRM, worker and repo names | Partial: worker and CRM names (switches); repo names missing | `session_env_stems`, `contact_names` |
| Snippets (spoken cue expands to saved text) | Exists | `apply_snippets`, `/api/dictation/snippets` (ae3b10cf1) |
| Command mode: select text, speak an edit | Partial: "AI edit" on a history row only; nothing over a selection in another app | `edit_history` |
| Transforms (highlight text, rewrite with AI) | Same as command mode | `edit_history` |
| Whisper mode, quiet speech | Missing as a mode; engines hear what the mic gives them | none |
| 100+ languages, auto-detect | Exists: `language` setting with `auto`; 27 named in the picker | `valid_language`, `_DICT_LANGS` |
| Language mixing | Partial: `auto` lets the engine detect per take | `engine_language` |
| File and variable names in code editors (Cursor, Windsurf file tagging) | Missing | none |
| Dictation history with audio playback | Exists: history, clip kept by id, undo of an AI edit | `history`, `save_audio` |
| Recover an interrupted take | Exists: a take is stored when its caller hangs up; Mac outbox | `a_take_is_stored_when_its_caller_hangs_up` |
| Hands-free and toggle shortcut | Exists: hold 🌐, double tap to keep it open, ⌘⌃V pastes the last again | `amux-dictbar.swift` `doubleTap` |
| Mobile keyboard | Exists as the iPhone dictation path through `/api/dictate` | `ios/` |
| Team dictionary and snippets | Not applicable: one owner per amux server | none |
| Notetaker for meetings | Out of scope here: Recordings and Converse cover meetings | `transcription.rs` |
| Privacy controls | Exists: per-kind context switches, lengths and a hash in logs, URL query stripped | `ContextKinds`, `TargetContext::summary` |

## What this work adds

1. **Cleanup quality.** One model call per take with a new prompt and output contract: the model
   returns JSON `{"text": ..., "dropped": [...]}` where `dropped` lists the spoken spans it took
   out (the abandoned half of a self-correction, fillers, stutters, spoken commands). The guard
   checks the contract instead of word equality: every word in `text` was spoken (or is a
   spoken email, URL, number or identifier written out), and every spoken word missing from
   `text` is inside a declared span. A summary or an answer still fails. The cleanup model is
   the fast helper route when there is one, else Gemini (Flash Lite, no thinking, about 0.5 s),
   so the Mac bar's takes get it. The model runs when a take holds something only it can fix.
2. **Styles.** The app category (personal chat, work chat, email, code, other) comes from the
   bundle id and app name by a table; each category has a style (formal, casual, very casual)
   in the Dictation tab. Code apps also get the identifier rules.
3. **Dictionary in cleanup.** The cleanup prompt gets the dictionary's terms and the worker,
   contact and repo names, so it spells them the way the user does.
4. **Command mode.** `POST /api/dictation/command` takes an instruction and the selected text and
   returns the replacement; the Mac bar uses it when a take starts with text selected and the
   command chord held.

Eval: `scripts/dictation-eval.py` against `crates/amux-server/tests/fixtures/dictation_cleanup_eval.json`.

## Outcome (2026-12-24)

Landed: 8a4ba9624 (cleanup contract, Gemini route, Styles, repository names, the command
endpoint, the Dictation tab's Styles), 5b03ec6ad (command mode in the Mac bar: hold control with
the dictation key over selected text), and the contract fix in the commit that adds this section.

Eval, 19 takes, at the Mac bar's 800 ms budget against the live server:

| Run | Exact | Mean similarity | Model used |
|---|---|---|---|
| Before (d82bdb8ef) | 3/19 | 0.80 | 0 of 19 (`dictation_format_cli_only`) |
| Before, old CLI model given 10 s | 4/19 | 0.78 | 10 of 19, 3 to 17 s a take |
| After (8a4ba9624) | 15/19 | 0.981 | 18 of 19, 0.5 to 0.7 s a take |

The one take the model did not clean after 8a4ba9624 ("the meeting is on friday sorry I mean
thursday") was a contract refusal: Flash Lite declared its dropped run with the words it kept
around the correction, and the cap counted declared words. The cap now counts the words really
missing from the answer. The other three misses are layout choices ("6 p.m." for "6pm", a full
stop after each list item, "Hi Sam." for "Hi Sam,").

## Still open

- Whisper mode: no separate mode. The engines hear what the microphone gives them; a gain
  boost for quiet speech would belong in the recorder, and nothing measured asks for it yet.
- File tagging in code editors (Cursor's `@file`): the code style turns spoken file names into
  `main.rs`, but nothing reads the open workspace's file list.
- Cleanup levels as one control (Wispr's None to High): amux keeps its separate switches.
- Snippets already landed before this work (ae3b10cf1, migration 0208).
