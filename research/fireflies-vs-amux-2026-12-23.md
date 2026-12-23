# Fireflies 2.1.2 and amux Record: what it does, what amux took

Asked for in MSG-164008. Date: 2026-12-23.

## How it was studied

- The Mac app, `Fireflies-2.1.2-arm64.pkg` from Fireflies' public download page. It was unpacked and read. It was never installed or run.
- Craft Anything 0.7.0 on the bundle: `app-folder-explain` (ev_10e913f1…) says Electron; `js-electron-fuses-show` (ev_116a2397…) says the fuses it read are hardened.
- The packed app's JavaScript, which keeps its source file names as comments. File names below are theirs.
- The public API reference (docs.fireflies.ai) and help center.

- One recording in the Fireflies web recorder, signed in as the owner: a scripted two-person meeting of 76 s, made with the Mac's `say` voices and played in place of the microphone. An older finished meeting was opened to see the shape of its notes.

**Not compared:** transcript accuracy and summary quality. Fireflies took the recording, then locked its transcript and summary because the account is over its free storage limit (800 minutes). Starting a trial or deleting old meetings is the owner's choice.

## How Fireflies works

| Stage | What it does | Where |
|---|---|---|
| Noticing a call | A Swift helper reports each process that starts or stops using the microphone. Known apps map to about 20 names. | `AudioMonitorMacOS`, `constants/meeting-detection.ts` |
| Capture | Two legs, microphone and system sound. System sound comes from a Core Audio tap, or ScreenCaptureKit where that is not in use. | `recorder_window` renderer |
| Format | 16-bit PCM at 24 kHz, cut into 50 ms frames (1,200 samples). | `pcm-streaming-processor` |
| A microphone that fails | Tries the default again, then each other input. It also measures level to find one that is open but silent. Missing inputs are retried after 15 s, 1 min, 5 min, 10 min. | `MicAcquisition` |
| Lost connection | A recovery copy on disk is replayed to the server later, after 1 h, 6 h and 24 h. | `record/recovery-audio/*` |
| Live stream | Socket.IO events: transcript, notes, chapters, action items, assist, instant summary, speaker insight, entities, meeting ended. A changed line keeps its `chunk_id`. | `realtime-ff-types.js`, realtime API docs |
| Who is speaking | Reads the call window (Google Meet and others) for the lit tile, with selectors updated from the server. | `speaker-source/adapters/*` |
| End of a call | Confirms an ended call for 2 s. Otherwise waits for 60 s without speech, 15 min at most. | `callEndedConfirmMs`, `silenceMs`, `maxGraceMs` |
| Consent | Can play a spoken notice, post in the call's chat, or badge a virtual camera. | `host/consent/*`, `consent-message.mp3` |
| After | Overview, gist, notes, chapters, action items, keywords, topics; per speaker: talk time, share, pace, longest monologue, questions, filler words. | API `Summary`, `MeetingAnalytics` |

### The web recorder, as measured

1. `createMeeting` gives the meeting an id before any sound is kept.
2. The browser records Opus in WebM at 96 kbit/s, in 10 s chunks. No chunk was sent while it recorded.
3. The screen shows a clock, a notes box, Pause and End. No words appeared while recording.
4. End calls `startUpload` for a signed S3 address, sends one file (905 KB for 85 s) and calls `completeUpload`. That took about 2 s.
5. The meeting page, with playable sound, was there when checked 63 s after End.

amux writes its 10 s pieces to disk as it goes. In this recorder, no sound had left the browser before End.

Finished notes are grouped by theme. Each block has a title, the time it starts and a few bullets. amux chapters now carry points for the same reason.

## Against amux

| Piece | amux after this change |
|---|---|
| Notice a call, ask, stop when it ends | Yes. A bar over other apps asks, then counts down 8 s you can cancel. |
| Both sides of a call, no bot | Yes, on by default now. |
| Screen in the same recording | Yes. The Fireflies code read here takes screenshots; no local screen video was found. |
| Words as they are said | Yes, from Apple's on-device recognizer (macOS 26); about every 15 s elsewhere. |
| Survives a crash or no network | Yes, in 10 s pieces on disk. |
| Catch up, summarize so far, ask | Yes, on a press. Each answer links to the lines it came from. |
| Summary, decisions, action items, chapters, topics | Yes. Chapters, with points under each, and topics are new. |
| Talk time and the rest per speaker | Yes, new. Per side (You and Them). |
| Hand the meeting to someone who acts on it | amux only: workers. |

## Not taken yet

1. **Names for people on the call.** amux says You and Them. Reading the lit tile gives names but breaks when Meet changes its page. Separating voices from the sound is the sturdier way.
2. **Notes that write themselves during the call.** Fireflies pushes them. amux answers on a press, because each push would be a model call.
3. **Trying another microphone when the chosen one is silent.** amux says so within 4 s and leaves the choice to the person.
4. **A bot that joins the call.** Not needed on a Mac. It is the only way to record a call nobody at the Mac is on.
5. **Consent notices** spoken or posted in the call. amux shows a reminder on the Record tab only.
