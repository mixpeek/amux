# Screens: see and use a computer from any device

Owner, 2026-12-26: "reverse engineer the remote desktop app on mac as well as the screens app on
ios and implement that as a new global tab called Screens ... work on linux or mac as the server
also chrome remote desktop ... reliability ease of use of each blended and native ios experience
with a full screen view and make sure u hill climb perf smoothness".

## What each app does best, and what was taken

| From | Taken |
|---|---|
| Apple Screen Sharing | The pointer is drawn by the viewer, so it moves with no delay. The clipboard is shared. Displays are picked by name. The picture sharpens when the screen goes still. |
| Screens (iOS) | Trackpad and touch modes, two fingers to scroll with a glide, pinch to zoom with the pointer kept in sight, a row of the keys a phone lacks, controls that step aside. |
| Chrome Remote Desktop | Nothing to install on the viewing side, it reconnects by itself, and a Linux server gets a private desktop with no monitor. |

`docs/research/remote-desktop-tab.md` (July 2026) recommended Guacamole or noVNC over the Mac's
own VNC server. Its first finding is why this does not use them: every one of those is held to the
pictures Apple's VNC server makes. The Mac app already holds the two permissions a capture agent
needs, so it is the agent.

## Parts

```
Mac app (ScreenCaptureKit, VideoToolbox, CGEvent)   Linux server (X11, ffmpeg, XTEST)
desktop/amux-screens-core.swift, amux-screens.swift  crates/amux-screens
             \  one socket per viewer                    /  in process
              amux-server, a relay: crates/amux-server/src/api/screens.rs
                                |  wss, same origin
              viewer: static/screens.js (page) + screens-engine.js (worker, WebCodecs)
                                |  amuxScreens bridge
              iPhone app: ios/AmuxApp/Sources/ScreensMode.swift (whole display, landscape)
```

- **Owner only.** Every route takes the owner's token and refuses workers, members and other
  origins. A Mac is shared only after its owner turns it on there. `AMUX_SCREENS=0` turns the
  feature off for a server. What is typed is counted and never logged.
- **Linux.** The signed-in X11 desktop, or a private one (`Xvfb` with the installed desktop
  session) that keeps running between visits. A Wayland desktop cannot be captured this way; the
  card says so and offers the private one. `AMUX_SCREENS_DESKTOP_SIZE` (1920x1200) and
  `AMUX_SCREENS_SESSION` (a command) change it.

## Protocol

Text messages are JSON with a `t`. A binary message is a picture: a 16-byte header (kind, flags
with bit 0 for a whole picture, encode time in 1/100 ms as u16, number as u32, capture time in ms
as f64, all big-endian) and then H.264 with length-prefixed units, or JPEG.

| Host says | |
|---|---|
| `config` | `codec`, `desc` (avcC, base64), `w`, `h`: before the first picture and after a change |
| `displays`, `cursor`, `pos`, `clip`, `state`, `note` | what can be picked, the pointer's picture, a move the viewer did not make, copied text, locked or watch-only |
| `pong`, `error` | |

| Viewer says | |
|---|---|
| `start`, `rate` | `w`, `h`, `fps`, `kbps`, `win` |
| `ack` | the number of the picture that arrived |
| `m`, `b`, `w`, `k`, `text`, `clip` | pointer, button, wheel with phases, key, typed text, clipboard |
| `key`, `pause`, `display`, `view_only`, `release`, `ping` | |

## Why it stays smooth

1. **Nothing late is ever encoded.** The host keeps `win` pictures unacknowledged at most and holds
   one waiting picture, replaced by each newer one. There is no queue to drain and no dropped
   picture that a later one depends on.
2. **One place decides the rate.** The Pilot in `screens-engine.js` reads delay and arrival from the
   host's own time stamps and sets rate, frame rate, size and window for every kind of host.
   `e2e/screens-pilot.test.mjs` runs it against made-up links.
3. **The dashboard cannot stutter it.** Socket, decoder and canvas are in a worker.
4. **The pointer and the zoom are local.** Neither waits for the network.

## Measuring

`scripts/screens-bench.mjs` opens the shipping viewer in Chrome or WebKit and prints delay and
evenness over a LAN, Wi-Fi, LTE and a thin link. Hosts for it: `desktop/test/screens-host.swift`
(the Mac session with made-up pictures) or a Linux server started with `AMUX_SCREENS_TEST=1`.

