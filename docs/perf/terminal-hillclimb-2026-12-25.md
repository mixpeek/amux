# Terminal hillclimb, 2026-12-25

Owner request (MSG-166299, MSG-166302): "Test and fix amux terminal make sure its sota
hillclimb perf, functionality, different shit etc." then "ui".

Scope: the dashboard's top-level Terminal view (`#view=terminal`, xterm.js over
`/api/terminal`), on desktop and phone. The Workspace's terminal panes share the same
plumbing and got the input, renderer and width fixes. The worker Terminal tab (peek) is a
different renderer and is listed under remaining gaps.

## How it was measured

`scripts/terminal-bench.mjs` drives a real shell through the real page with Playwright
against a throwaway amux server (an e2e-style `AMUX_HOME`), and records:

- **first frame**: Connect to the first non-empty line of the shell's prompt in xterm's buffer;
- **echo**: one key into xterm's input path until the cursor moves (25 or 50 keys, p50/p95);
- **burst**: 300 keys fired as fast as xterm emits them, then a hash of what the shell read;
- **scrollback 10k**: `seq 1 10000`, and JS heap (after `gc()`) before and after;
- **heavy 5 MB**: `yes ... | head -c 5000000`, wall time, frame rate, frames over 50 ms;
- **scroll**: 40 wheel steps up through the scrollback, frame rate and long frames;
- **resize**: three window sizes, xterm's grid against `stty size`, and whether the last row is inside the box;
- **features**: renderer, Unicode width version, find, reload, ssh, the phone layout.

Flags: `--gpu` runs Chromium's new headless mode on the Mac's GPU (Metal through ANGLE);
without it Chromium renders WebGL in software (SwiftShader). `--quick` runs only the timing
steps. `--transport poll` forces the long-poll.

**The host was at load 80 to 280 on 28 cores for the whole session** (the bench writes
`load_start`/`load_end` into each result). Timings swing several times over between
identical runs, so timing rows below are medians of alternating runs (ABBA order: old,
new, new, old) and anything inside that noise is called inconclusive. The burst and the
feature rows do not depend on load.

Before = `origin/main` dashboard at the start of the session. After = this change, with
the server's WebSocket (6433c4d3f) deployed.

## Before and after

| Measure | Before | After | Notes |
|---|---|---|---|
| 300 fast keys reach the shell in order | **no** (every run) | **yes** (every run) | one request per key, overtaking each other |
| Time for those 300 keys | 14.5 s to 167 s | 0.22 s to 1.8 s | keys coalesce while a request is in flight; over the socket, no request at all |
| Key echo p50, desktop (3 pairs, software GL) | 24.6 ms | 6.9 ms | median of three alternating runs each |
| Key echo p95, desktop | 213 ms | 127 ms | same runs |
| Key echo p50, GPU pair | 27.3 ms | 1.0 ms | one pair, load 80 to 103 |
| 5 MB burst, GPU pair (WebGL vs DOM) | 7.5 s, 0.67 MB/s, 47 frames over 50 ms | 1.1 s, 4.5 MB/s, 6 frames over 50 ms | same pair |
| Scroll through scrollback, GPU pair | 21 fps, 47 long frames | 25 fps, 30 long frames | same pair |
| JS heap after 10k lines | 31.8 MB | 31.7 MB | unchanged |
| Last row (the prompt) inside the box at 1280x800 | **no**, cut off | yes | container padding was counted as a row |
| Emoji and CJK take two cells | no (Unicode 6) | yes (Unicode 11) | `🚀|中|` now lines up |
| Find in scrollback | none | Cmd+F / Ctrl+Shift+F, Find button, "n of m" | |
| Reload keeps the shell | no, shell and state dropped | yes, same shell, screen repainted | 256 KiB replay over the socket |
| Server restart | "[Process exited]" | "The amux server restarted, so this shell ended. Press Enter to start a new shell." | Enter reconnects |
| `user@host` + Connect | local shell, status claimed the host | runs `exec ssh -- user@host`, status says `ssh user@host` | the server never read the host |
| Phone: rows of controls above the terminal | 2 (and "Disconnect" overflowed its button) | 1, scrolls sideways | |
| Phone: keys a phone keyboard lacks | none | esc, ctrl, tab, ^C, arrows, pipe, tilde, slash, dash | 44 px targets, one row below |
| Phone: font size | dropdown | dropdown and pinch | |
| Truecolor advertised to programs | no | `COLORTERM=truecolor` | |
| Undelivered output kept per shell | unbounded | 4 MiB, then the program is paused until the page reads (`terminal_output_backpressure`) | flow control; nothing is dropped |

### Final round (software GL, three alternating pairs, load 92 to 133)

After the two follow-up fixes below (the shell no longer waits for the addons; socket
frames are gathered into one xterm write per 16 ms), medians with the three runs in
brackets:

| Measure | Before | After |
|---|---|---|
| Key echo p50 | 145 ms [158, 145, 11] | 16 ms [16, 19, 2] |
| Key echo p95 | 370 ms [474, 370, 45] | 109 ms [111, 109, 53] |
| 5 MB burst | 11.2 s [16.9, 11.2, 1.3] | 1.5 s [0.8, 5.5, 1.5] |
| 5 MB frames over 50 ms | 67 | 12 |
| `seq 1 10000` | 881 ms | 322 ms |
| Scroll | 23 fps, 51 long frames | 26 fps, 33 long frames |
| First frame | 567 ms [567, 632, 377] | 978 ms [978, 1562, 492] |
| JS heap after 10k lines | 31.5 MB | 31.9 MB |

Inconclusive or worse, said plainly:

- **First frame is still slower in the median** (0.98 s against 0.57 s), and its range
  overlaps the old one (0.49 to 1.56 s against 0.38 to 0.63 s). An earlier round had it at
  1.28 s because the shell waited for the addon download; it no longer waits. The rest is
  likely the socket handshake plus the WebGL and Unicode addons attaching on a loaded
  host. It needs a run on a quiet host to settle, and it is the first item below.
- **The 5 MB burst on the DOM renderer was slower in round 7** (7.1 s against 1.3 s
  median) before the frame batching: the socket sent one frame per PTY read and xterm
  paid per write. A micro-benchmark of xterm alone put the same 5 MB at 2 to 3.7 s in 8 KB
  writes and 0.4 s in 256 KB writes, which is what the batching acts on.

## What changed

Server (`crates/amux-server/src/api/terminal.rs`, 6433c4d3f and a follow-up):

- `GET /api/terminal/{id}/ws`: output down and keys up one WebSocket, resize as a text
  frame, `{"t":"exit"}` and `{"t":"exit","reason":"gone"}`, `replay=1` for a reattach,
  cross-origin sockets refused. The long-poll stays as the fallback.
- Undelivered output held to 4 MiB per shell by flow control: the PTY reader waits, the
  kernel's PTY buffer fills, and the program's writes block, as in a native terminal.
  6433c4d3f first dropped the oldest bytes instead; the follow-up commit replaced that,
  because a page that fell behind lost output. A 256 KiB replay ring; a watched shell is
  never idle-reaped; `COLORTERM=truecolor`.
- The socket is listed in ROUTE_TABLE, so `/api/debug/routes` shows it
  (`tests/terminal_ws.rs` pins the row, the upgrade through the real router, and the 403
  for a foreign origin). Browsers open it over HTTP/1.1; a GET with upgrade headers over
  HTTP/2 answers 405 here and on `/api/rt` alike.

Dashboard (`app.js`, `index.html`):

- `_termIn`: a key's echo goes straight to xterm; a stream is gathered and written every
  16 ms.
- `_termInputSender`: one request in flight, everything typed meanwhile rides the next one;
  over the socket, no request. Shared with the Workspace panes.
- `_termStream`: socket first, long-poll if it never opens (`localStorage
  amux_term_transport=poll` forces the poll); a dropped socket falls back to the poll,
  which reports the restart.
- `_xtermAddons` / `_xtermWebgl`: Unicode 11 widths, find, and the WebGL renderer, shared
  with the Workspace panes. WebGL is skipped on a touch screen (the canvas drew nothing in
  phone emulation) and on a software rasterizer (scrolling fell to 1 fps), each with a
  `webgl-skipped` beacon naming why; a lost GPU context falls back to the DOM renderer.
- Find box over the terminal (Enter / Shift+Enter / Esc), with match count.
- Shortcuts while the terminal has focus: Cmd+F, Cmd+K, Cmd+= / Cmd+- / Cmd+0, and
  Ctrl+Shift+C / Ctrl+Shift+V off a Mac.
- Reattach on reload (`sessionStorage`, so a second tab never steals the shell), and the
  restart message with Enter to start again.
- ssh runs in the shell; the host must look like `user@host` or `host`.
- CSS: padding moved onto `.xterm` so FitAddon's row count fits; the box takes the
  terminal's background in the light theme; one toolbar row on a phone; the key bar.

Tests: `e2e/terminal-view-sota.spec.ts` (keys in order and coalesced, prompt row inside the
box, find with a match count, ssh honesty, reload reattach, the phone layout and key bar,
font-size shortcut), run on desktop, mobile and ios-safari; the server's module tests
include a real shell driven over the socket.

## Remaining gaps

- First frame: see above. Measure on a quiet host; if the socket handshake is the cost,
  start the socket alongside the create call.

- **The worker Terminal tab (peek)** is an HTML renderer over polling (250 to 500 ms
  cadence, 100 ms just after input), not xterm. It has its own find and links, and its
  first-frame beacon, but no live keystroke echo and none of the measurements above.
  It is the biggest remaining gap against a native terminal.
- The shell lives in the server process, so a server restart ends it. A shell backed by
  tmux (or rmux) would survive; the page now says what happened and restarts on Enter.
- Workspace panes still use the long-poll and have no find box.
- No font ligatures (the ligatures addon needs local font access browsers do not give),
  no images in the terminal (sixel or kitty), no shell integration marks (OSC 133), no
  tabs or splits inside the Terminal view, no copy-on-select option.
- IME composition and the phone key bar are tested in emulation and WebKit, not on a
  physical phone.
- The timing rows above come from a host at load 80 to 280. Rerun
  `node scripts/terminal-bench.mjs --url <throwaway server> [--gpu] [--quick]` on a quiet
  host before reading small differences.
