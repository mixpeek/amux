# The recorder: durable, passive, native where it can be

Owner directive MSG-98487 (2026-10-27): make recording reliable, unobtrusive and
low-overhead enough to forget it is running, benchmarked against Granola. Priority:
reliability, durability, low overhead, background operation, UX, then advanced
features. This file records what existed, how it failed, and what replaces it.

## What existed (audit, 2026-10-27)

Every capture path was the web page's `MediaRecorder` on the microphone. No native
capture, no system audio.

| Path | Capture | Where the bytes went |
|---|---|---|
| Record tab | 1 s chunks, AAC or Opus at 32 kbps | IndexedDB per chunk as it arrives; after stop, ONE `POST /api/recordings/upload` of the whole file |
| Dictation | one blob at stop (no timeslice) | RAM until stop, then an IndexedDB outbox, then `POST /api/dictate` |
| Converse | 1 s chunks in a JS array | RAM; uploaded only after the transcript saved |
| Teleprompter | 1 s video chunks in a JS array | RAM |

Server: the recordings folder is the store (`api/recordings.rs`): `<base>.<ext>`,
`<base>.json` sidecar, transcript files. Transcription is a background job
(whisper.cpp locally, or Gemini), decoupled from capture.

### Failure modes

1. A long recording could never finish uploading: one POST, a 300 s client abort
   that did not count as a failed try, so it retried forever. The server buffered up
   to 1 GB in RAM.
2. No gap detection: a failed chunk write set a flag; upload concatenated whatever
   chunks existed.
3. Two windows interfered: a second window's recovery finalized the first window's
   live recording as a partial, and the real upload then hit a 409.
4. Closing a Mac app window tore the page down mid-recording; quitting ignored a live
   recording. A recording orphaned that way stayed `recording` until a reload.
5. Dictation and Converse audio lived only in RAM until stop.
6. The dictation outbox kept the newest 25 entries whatever their state, and
   swallowed storage errors.
7. Gemini transcription failed every recording over about an hour (18 MB inline cap)
   and a crash mid-transcription used up one of three attempts.
8. iOS had no background audio mode, so hiding the app ended the recording.
9. No sleep/wake or audio device change handling, no menu bar indicator, no system
   audio, no meeting detection.

## The design

One rule carries it: **audio is on disk, in finished pieces, before anything else
happens to it.** Upload, assembly and transcription are later stages that read those
pieces and can fail, retry or wait for a network without touching capture.

### Pieces and the session manifest

A recording is a SESSION: an id, a start time, one or more TRACKS (`mic`, `system`),
and per track a sequence of numbered CHUNKS. Two chunk kinds:

- `segment`: an independently decodable file (native capture: 10 s AAC `.m4a`).
  Assembly concatenates them with ffmpeg.
- `bytes`: a fragment of one continuous stream (the browser's `MediaRecorder`).
  Assembly joins the bytes in order.

The manifest lists every chunk with its sequence number, start offset, duration,
size and sha256, plus every GAP the recorder detected (sleep, device change, a
dropped buffer, a write failure) with its start and length. A missing sequence number
is a gap by construction, so nothing can be silently skipped.

### Server: resumable sessions (`api/recordings.rs`)

- `POST /api/recordings/sessions` opens or resumes a session.
- `PUT /api/recordings/sessions/{id}/chunks/{track}/{seq}` writes one chunk to
  `<folder>/.sessions/<id>/` atomically (temp file, then rename). Idempotent by sha;
  different bytes under the same seq are refused.
- `GET /api/recordings/sessions/{id}` returns what the server holds, so a client
  resumes by sending only what is missing.
- `POST /api/recordings/sessions/{id}/finish` checks the sequence is contiguous
  (answering 409 with the missing list otherwise, unless the client declares them
  lost), assembles the tracks, writes `<base>.<ext>` and the sidecar through the same
  code the one-shot upload uses, records gaps in the sidecar, and queues
  transcription.
- A session idle past `AMUX_RECORDING_ABANDON_H` (default 6 h) with no finish is
  assembled as `partial` with what arrived. Never discarded.

The old `POST /api/recordings/upload` stays for older clients.

### Browser recorder (Record tab)

Keeps IndexedDB as the device copy, and now streams each chunk to the server as it
is written. A chunk leaves IndexedDB only after the server acknowledged its sha.
Each window holds a lease (a heartbeat in IndexedDB); recovery adopts only a
recording whose lease went stale.

### Two buttons, one Stop (2026-12-23, MSG-164011)

- **Record screen** takes the picture, the microphone and the computer's sound as
  one recording, with live words, notes and questions like any other. In the Mac
  app it is the native recorder started with a `video` target; a portion of the
  screen is chosen before anything starts, so Esc records nothing. A Mac app from
  before the `video` track uses its older screen recorder. A browser mixes the
  shared screen's sound and the microphone.
- **Record mic** takes the microphone and, in the Mac app, the Mac's sound, with no
  picture, and goes on with the window closed. The Mac's sound is on until it is
  turned off in Settings; the hotkey, the menu bar and the call bar follow the same
  setting. "Add screen" puts a picture in while it runs.
- While anything records, the start buttons give way to the clock, the levels,
  Pause and one Stop.

### Who talked, chapters and topics (`api/recording_insights.rs`)

`insights` on `GET /api/recordings/{id}` counts each side's talk time, share, pace,
longest turn, questions and filler words from the transcript's lines when it is
opened. No model, nothing stored. The notes call also returns `chapters` (each at a
transcript line, with up to four short `points`; one whose line does not exist is dropped) and `topics`. `Them` is shown as a name
when the other side is one person: the calendar event's only other guest (`meeting.with`), or the
name typed over it (`them`). `format` picks the shape of the notes (`FORMATS`); empty lets the helper
choose and `notes.format` says which it took. The study
behind these is `research/fireflies-vs-amux-2026-12-23.md`.

### The notetaker (`api/notetaker.rs`, MSG-164643)

"Join a meeting" on the Record tab takes a Google Meet link. amux opens it in a
minimized window of the owner's Chrome, asks to join, posts one notice in the chat,
and records until it is told to leave, the call ends, or everyone else has been gone a
minute. `/amux pause`, `/amux resume` and `/amux leave` work from the chat for anyone in the call.

- The recording is an ordinary session with one `system` track, so live words, notes,
  questions and filing need nothing new.
- Meet decodes the call in its own code. Its WebRTC tracks carry no sound a recorder
  can read (0 samples decoded in 7,097 packets, 2026-12-23), so the script records what
  the page plays through Web Audio.
- Names: the voice mark on a tile moves while that person talks. The script turns the
  movement into turns (`[from_ms, to_ms, name]`), kept on the live track.
  `recording_live::by_turn` cuts the sound halfway through the silence between two people
  and stores the name as `who` on each line.
- Account: a signed-in Google account is needed. A signed-out browser is refused by
  Meet, and amux does not work around that. The setting is `recordings_notetaker_account`.
- Only the owner can send one. Zoom and Teams links are refused with what to use instead.

### Native Mac recorder (`desktop/amux-recorder.swift`)

Owned by the app delegate, not a window, so closing, hiding or reloading windows
does not touch it.

- Mic: `AVAudioEngine` input tap. System audio: ScreenCaptureKit audio-only stream
  (macOS 13+, weak-linked; the app still runs on 12 with mic only).
- Writer: one serial queue per track, 10 s AAC segments written to
  `~/Library/Application Support/Amux/Recordings/<id>/`, `.part` renamed on close,
  manifest rewritten atomically after each segment. A crash loses at most the open
  segment.
- Bounded queue: if the writer falls more than 5 s behind, buffers are dropped AND
  recorded as a gap. Never silent.
- Continuity: each buffer's host time is checked against the frames written; a jump
  over 250 ms is a gap.
- Sleep/wake and device changes close the segment, record the gap, and restart the
  engine.
- Shipper: uploads finished segments to the session API with backoff, offline-safe;
  deletes the local spool only after `finish` confirms every sha.
- Recovery: on launch, any spool without a finish is shipped and finished as
  `recovered`.
- Menu bar: a red dot with elapsed time while recording; Pause, Resume, Stop, Open.
- Quit while recording asks first.
- The Record tab uses it through the `amuxRecorder` script message handler when the
  page runs in the app, and its own `MediaRecorder` everywhere else.

### The picture of a meeting (MSG-160399, `desktop/amux-recorder-video.swift`)

A third track, `video`, that can be there from the start, added, moved to
another window or dropped while a recording runs. The sound never waits for it.

- One H.264 MP4, 15 frames a second, at most 1920x1080, on a canvas fixed by
  the first target (another window is letterboxed into it). It is cut every
  10 s: piece 0 is the header, each later piece starts on a key frame, and the
  pieces joined in order are the file. A crash loses at most the open piece.
- A frame is placed by when it was captured, in wall time, as the sound is.
  The file starts at 0 on its first frame; the first piece's `start_ms` says
  where that is in the recording.
- ScreenCaptureKit sends nothing while the screen is still, so the last frame
  is repeated once a second. Pause, sleep, no picture, a minimized or closed
  window and low disk hold the last frame and leave a gap that says why.
- Under 5 GB free the picture stops and the sound goes on.
- Its own upload lane. A server from before video is known by its answer when
  the session is opened again with `video`: the sound is filed there, and the
  picture stays on the Mac for 7 days as `kept-<id>.mp4` in the spool folder.
- `screenPlan` (`amux-screenrec-core.swift`) decides filter and size for this
  and for the screen recorder. Starting a screen recording during a recording
  adds the picture to it.

`desktop/test/recorder-video-e2e.py` runs all of it with a drawn clock and
beeps on the same clock, so the filed file says how far they are apart.

### Calls (`desktop/amux-meeting-core.swift`, `desktop/amux-meeting-pill.swift`)

The rules are one struct without windows or audio, tested with made-up calls
(`desktop/test/meeting-core-test.swift`). The pill is a small bar above other
apps that never takes the keyboard and is left out of screen shares.

- Asks 3 s into a call in a calling app, 10 s in a browser or Slack. The
  question stays 30 s; "Not now" holds for 10 minutes; "Never for this app" is
  kept, with a way back in Record settings.
- With video: the sound starts at once, then the call's window is filmed if
  one is plainly the call, else the pill asks which. A call that "Record it"
  starts by itself is filmed the same way, unless that is turned off in Settings.
- Stops by itself only where macOS names the apps on the microphone (14.2) and
  an app that was on it in the recording's first 10 s has left for 15 s. Then
  8 s are counted down, and Keep recording holds until the app is back.
  Silence is a guess: after 15 minutes it asks, and never stops.

### Transcription

Long audio is split into 10-minute pieces for Gemini, with timestamps offset back.
A crash during transcription no longer spends an attempt.

### Live transcription (2026-10-28, `api/recording_live.rs`)

On by default (Settings in the Record tab). While a session is open, the
`recordings-live` job (every 5 s) takes each track's newly arrived audio in
windows of about 15 s and transcribes it with the same engine as the finished
transcript (local whisper.cpp here, Gemini where that is the engine). Each
window lands in `<session>/live.json` and the readable `live.md` before the next
one starts, so a crash of the app, the device or the server keeps every word up
to that point. The Record tab shows the words as they arrive. When the session
is filed, the live pieces travel in its sidecar (`live`) and the finished
transcript is those pieces plus only the untranscribed tail: progressive, never
all at the end. Two tracks are labelled You (microphone) and Them (the
computer's sound). Verdicts: `recording_live_transcribed`, `recording_live_failed`,
`recording_live_unavailable`, `recording_transcript_from_live`.

#### Words as they are said (2026-12-21, macOS 26)

In the Mac app each sound track is also heard by Apple's on-device recognizer
(`desktop/amux-livescribe-core.swift`), fed the same audio the recorder has just
written. Measured by `desktop/test/livescribe-latency.py` on an 8-minute
two-voice call: a word shows 0.73 s after it is said (p50; 1.09 s p95) and
settles after about 2.5 s, for 1.1% of a core.

- A line has an id (`<track>-<epoch>-<n>`) and a `rev`; the highest `rev` wins
  and an unsettled line is replaced in place. The page gets it from the app at
  once, and everybody else through `POST /api/recordings/sessions/{id}/live`
  and the `recording_live` event on `/api/events`. `GET .../live` carries the
  same lines, unsettled ones included, for a page that is polling.
- Settled lines are in `live.json`; unsettled ones are in memory only.
- `covered` says which stretches the app has heard. The windows above skip them
  and wait 30 s for the rest while the app is still sending. What nobody heard
  is transcribed when the recording is filed; the silence in a pause is not.
- The recorder never waits for the scribe. One that falls 30 s behind stops,
  and the server takes over. `desktop/test/livescribe-e2e.py` proves the audio
  is the same length with it, without it, and when it is stopped.
- A microphone line that repeats the call's own sound (speakers, no headphones)
  is marked `echo`: at least 4 words, 70% of them in order in what the call said
  from 0.5 s before to 2.5 s after. It is kept, hidden on the page behind "Show
  repeats", and left out of `transcript.md` and the notes.
- Verdicts: `recording_live_stream_started`, `recording_live_stream_stalled`;
  in the app's log `livescribe_started`, `_stopped`, `_shipped`, `_behind`,
  `_stalled`, `_failed`, `_unavailable`.

#### Words are checked against the sound (2026-12-25, `api/recording_sound.rs`)

A stretch used to count as transcribed once an engine had been given it. Two
recordings showed what that hides: a 27-minute call whose other side had no words
after 3:21 (the app's recognizer called all of it covered), and a cloud engine that
answered two 10 s windows of a 2:30 recording with nothing. Now:

- When a recording is filed, each track's level is measured every 100 ms. A
  stretch with 2 s or more of sound and no line is transcribed, in clips of at
  most 30 s cut in pauses. If the engine hears nothing, the next one with a key
  is asked. Silence is sent to nobody.
- `transcript.checked` says how it came out: `sound_ms`, `found_ms`, and
  `unheard_ms` with each stretch. The Record tab shows 10 s or more of it.
- `checked.tracks` says for each side how much sound it held, when it ended
  (under 2 s of later sound, such as a chime, does not move that) and the loudest level. When the Mac's sound stops two minutes or more
  before the microphone's, the page says so: the other side is then in the
  microphone, labelled You.
- An engine that answers with the vocabulary it was given is asked again without
  it, and that answer is never a line. One name alone counts too: it is a line only
  if it is heard without being suggested. An answer that only names a sound
  (`<noise>`, `[BLANK_AUDIO]`) is no words.
- A single word in a stretch where the app's recognizer heard none is a line only
  when a second engine hears the same word (`recording_lone_word_dropped`). With no
  second engine, or one that fails, the first answer stands.
- Where the app has no recognizer it sends 4 s pieces and the server looks every
  2 s. The finished words of such a track are made again from whole clips, six at
  a time on a cloud engine, and the live words stay on the page until then.
- A live window ends in a pause, so no word is cut in two.
- Transcribe again, now on every recording, starts from the audio. It used to put
  the same live pieces together again. `{"keep": true}` only fills what is missing.
- An engine that is down on the third try no longer costs the words there are.
- In the app, sound with no words is not called covered, so the server fills it
  while the recording runs.
- The Mac's sound is opened again when macOS ends the stream (six tries), and when
  it goes dead without a word: 10 s of digital silence while an output device runs
  and the microphone hears a voice (`DeadSound`). Verdicts `recorder_sound_dead`
  and `recorder_sound_back` say whether opening it again helped. The cause is not
  known. The 27-minute call's track had no words after 3:20 but did hold one short
  sound at 18:10, so its stream was still able to deliver; the call may have moved to
  an output or a device this Mac does not capture. A real call has to settle it.

#### Seeing that it works (2026-12-25)

Above the live words one line says what is happening: hearing you, words on the
way, up to date, quiet, or what is wrong, with when each track was last heard and
when the last word came. Three dots stand in the stream while sound waits for its
words. Where the app has no recognizer, each 10 s piece is transcribed as it lands.
When a recording stops, its page turns into the finished transcript by itself.

#### A chat about a recording (2026-12-25)

The side pane's Chat tab is the shared chat and the shared composer on a chat
session of the recording's own (`recording` on the chat, `GET /api/chats?recording=`).
Each turn is told to read `GET /api/recordings/{id}/words`: the transcript as text,
running or filed, with the stretches that have sound and no words. A time in an
answer opens the transcript there. It replaced the Ask box; the route stays.

### Questions about a meeting (`api/recording_ask.rs`)

`POST /api/recordings/{id}/ask {"mode":"missed|ask|actions|explain","question","since_ms"}`,
while it runs and after. One helper call per press; under 30 words said, none.
Each answer names the transcript lines it comes from, and one whose lines do not
exist is dropped. Answers are kept as `asks` on the recording.

### Notes that know who wrote them (`api/recording_blocks.rs`)

Notes are `blocks`. A typed line is in them once, word for word, `by: "you"`;
the helper's own lines are `by: "model"` with the transcript lines they come
from. Editing a block (`PATCH /api/recordings/{id}/edit {"block":{"id","text"}}`)
makes it yours, and writing the notes again keeps it.

### Notes, filing, sending to workers, the calendar

- **Your notes.** A notes box in the Record tab while recording (also kept in
  the browser, so a crash cannot take it), and "Add a note" stamps a line with
  the time in the recording. They ride on the recording as `user_notes`.
- **Meeting notes** (opt-in). After the transcript, the helper model
  (`AMUX_HELPER_MODEL`) writes `<base>.notes.md`: title, summary, key points,
  decisions, action items with owners (ticked in the Record tab), then your
  notes verbatim. It also suggests the workers the meeting concerns, choosing
  only from the fleet's names (a made-up name is dropped).
- **Filing** (opt-in, off by default). The meeting is filed with the workers
  and groups it concerns and a summary is posted in each group's channel as the
  Recorder, with no @mention, so it wakes nobody.
- **Sending to a worker.** Tag a worker (the Workers panel, or `@worker` in your
  notes) and once the transcript (and notes, if on) is ready the worker gets a
  message from the owner in its Messages thread (an isolated worker, a direct
  send): date, length, participants, the calendar event, absolute paths to the
  audio, transcript and notes, your instructions for it, and "handle it as fits
  your role" (a presales worker catalogues the meeting, for example). It
  answers in the thread. `POST /api/recordings/<id>/send`.
- **The calendar.** A recording is matched to the event it overlaps most (at
  least half the recording or ten minutes) in the amux calendar and every
  connected Google account; the event names the meeting and lists its people.
- **Hotkey.** "Start or stop recording" in the Hotkeys tab, Alt+Shift+R by
  default; the Mac app's Control-Option-R works from any app.
- **Microphone choice** (Mac). The Record tab lists the inputs; the recorder
  checks microphone permission before starting and says "the microphone gives
  no audio" within 4 s instead of recording nothing.
- **Signing.** The Mac app is signed ad hoc with its bundle id as the
  designated requirement. With the default (the binary's hash) every rebuild
  silently lost the microphone grant.

### Dictation

Records in 1 s chunks persisted as they arrive, so a reload keeps the take, and the
outbox never drops a clip that has not been sent.

### iOS

Background audio mode and a native recorder through the same session API.

## Evidence (2026-10-27)

`desktop/test/recorder-e2e.py` on the built app and a private server, 21 checks
pass: two tracks recording, segments on disk and on the server while recording,
a sleep recorded as a gap on both tracks, the window closed with recording
going on, the filed file's length within 0.7 s of wall time with gaps filled,
nothing lost, the spool cleared; a SIGKILL mid-segment with the open segment
rescued and the recording filed as recovered; offline recording filed once the
server returned; SIGTERM stopping and saving first.

Measured on that run (M-series Mac under heavy fleet load):

| | CPU | Memory |
|---|---|---|
| App idle | 0.5% | 111 MB |
| Recording two tracks | 2.8% | 115 MB |
| Start (test hook round trip included) | 376 ms | |

The audio in these tests comes from synthetic tone sources that use the same
writers, segments, manifest, gaps and upload as the microphone, because macOS
asks a person to grant microphone and Screen Recording access and an agent
cannot click that prompt. The real microphone and system-audio paths compile
and are wired; their first run needs the owner to grant the two permissions.

The long-recording run (`desktop/test/recorder-long.py`, 2 h 5 min, real
time, two tracks), three times on 2026-10-27:

| Run | Build | Gaps | Lost | File for recording | CPU mean / max | RSS max |
|---|---|---|---|---|---|---|
| 1 | first cut | 8 (false: delivery jitter read as gaps) | 0 | 11133 s for 7514 s | 0.79% / 4.8% | 110 MB |
| 2 | source-clock gaps | 0 | 0 | 13903 s for 7506 s (old assembly) | 1.12% / 3.2% | 113 MB |
| 3 | both fixes | 0 | 0 | 7503.9 s for 7504.0 s | 1.46% / 6.2% | 113 MB |

Run 1 found both bugs. Gap detection read delivery time, so a late buffer
looked like lost audio; it reads the source clock now (sample time, sample
buffer PTS). Assembly let ffmpeg's concat demuxer time each raw ADTS piece,
and with no duration in the stream it guessed one from the bitrate (18.5 s
for a 10 s piece, 140 s for one that opens quietly); every piece now carries
the manifest's duration. The Mac writer also summed whole-ms buffer
durations, running start_ms 50 ms a segment behind the audio; it keeps the
timeline in exact milliseconds. At most two segments ever waited for upload.

### Evidence, 2026-10-28

- `desktop/test/recorder-live-e2e.py`, real speech (macOS `say`, 53 s): the
  browser leg (Chromium's microphone is the speech) passed every check: the
  hotkey started and stopped it, live words 28 s in, the finished transcript
  built from the live pieces, typed notes and an `@worker` in them delivered to
  the worker's thread with the file paths, notes and filing by a stand-in helper
  (said in the script). The Mac leg records the "Background Music" loopback
  through the real microphone path; it needs the one microphone grant for the
  newly signed app.
- Live windows on a private server: three 5 s pieces of real speech were in
  the live transcript 18.7 s after upload, word for word.
- `ios/AmuxAppTests/RecorderCoreTests`: the recorder core on the iOS runtime
  (Simulator): segments and manifest, a call interruption filed as a gap with
  its reason, a killed recording recovered on relaunch. It found that an
  expected gap's reason was wiped by audio still in flight.
- `e2e/recorder-panes.spec.ts`: the three panes, desktop and phone.

## Limits

- System audio needs macOS 13 and the Screen Recording permission; on macOS 12
  the app records the microphone only and says so.
- The uploader borrows the owner token from an open dashboard window, like the
  rest of the app's native calls. A recording made with no window open since
  launch waits on disk until a window opens.
- iOS: the app compiles with the shared core and the `audio` background mode;
  a run on a device is still owed.
