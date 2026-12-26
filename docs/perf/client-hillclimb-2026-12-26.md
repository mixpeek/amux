# Client hillclimb, 2026-12-26

Owner request (MSG-167742): "hill climb the perf resource utilization etc of mac os app and ios
app and browser especially multiple tabs".

The Mac app, the iPhone app and a browser tab show the same page, so nearly all of the cost was in
that page. The Mac app's own process uses about 50 MB and 0.1% of a core.

## How it was measured

`scripts/page-cost-bench.mjs [static dir]` serves any copy of `static/` over the running fleet's
real data (317 workers, 1,863 open cards, 4,112 schedules). Writes go nowhere. `--tabs` opens six
tabs and hides five. "Before" is `origin/main` at 783d69717. "After" also imitated the two server
changes in the bench's proxy, because the new server was not running yet. The host was at load 30
to 100 on 28 cores, so byte, request, heap and DOM figures are steadier than the times.

## Before and after

| Measure | Before | After |
|---|---|---|
| Home open for 18 s: data parsed | 13.6 MB | 0.9 MB |
| Home open for 18 s: main thread | 1,393 ms | 516 ms |
| Workers open for 18 s: fleet list reads | about 13 MB | 41 KB |
| Home: JS heap | 45 MB | 31 MB |
| Home: DOM nodes | 21,299 | 7,222 |
| Loading one Home tab | 61 MB | 25 MB, 8 of it the offline copy made at most every 10 minutes |
| Loading six tabs | 267 MB | 100 MB |
| Six tabs, JS heap together | 300 MB | 216 MB |
| Coming back to a hidden Board tab | 6.4 MB | 0.5 MB |
| Mac app, four tabs, page memory (two runs each) | 870 and 708 MB | 547 and 579 MB |
| Mac app, four tabs, CPU of one core | 42% and 21% | 7% and 8% |
| `app.js` kept by each tab | 6.4 M characters at two bytes | 5.2 M at one byte |
| `app.js` download | 1.90 MB gzip | 1.37 MB gzip, less with brotli |

## What it was

1. **The whole fleet, every 2.3 seconds.** Some worker is always changing, so each change made
   every shown tab read all 317 rows (1.4 MB) again. Zero to three rows had changed. The page now
   sends `X-Amux-Delta: 1` and gets only the changed rows (`sessions_delta` in
   `api/sessions_legacy.rs`, `_sessionsFromAnswer` in `app.js`).
2. **All preferences, twice per load.** 6.5 MB each time, for two theme keys and two view keys.
   `GET /api/prefs?keys=a,b` answers with only those.
3. **All schedules on every load.** 9.7 MB that no screen drew until Scheduler opened. The page
   then tried to save it to localStorage, which holds 5 MB, so the save failed every time.
4. **Worker cards behind other tabs.** Every fleet change rebuilt about 14,000 nodes nobody could
   see. They are drawn when Workers opens.
5. **The board again on every return.** The change feed already said what moved
   (`_boardCatchUp`). A full read still comes every 5 minutes.
6. **Comments and one wide character.** 1.2 MB of `app.js` is comments, and a single character
   outside Latin-1 makes the browser keep the whole file at two bytes a character. The server sends
   it without comments and in ASCII (`api/asset_slim.rs`). Every line keeps its number, so an error
   report still points at the right line. `AMUX_DASHBOARD_SLIM=0` turns this off.
7. **Held emails every 4 seconds on Home.** 200 KB each time; now when they change, or every 20 s.

## The Settings window (MSG-167752: "it loads weird")

From the menu bar, Settings opened on the app's own plain page and was replaced by the real one 1 to
41 s later. Opened again after a deploy, it reloaded in front of the owner (5.8 s and 7.7 s in the
log). It now opens on a drawn outline in the page's color, 47 ms after the click is handled, and
releases its page a minute after it closes, which also frees a whole hidden dashboard.

## Signals

- `window._sessReads` counts full, patched and unchanged list reads.
- `sessions_delta_base_missing` in client-debug: a patch arrived for a list the page did not hold.
- `dashboard_asset_slimmed`, `dashboard_asset_not_slimmed`, `dashboard_asset_kept_wide` in the log.
- `settings_window_swapped ms=` and `settings_window_released` in the Mac app's log.
- `e2e/page-cost.spec.ts` fails if a load reads schedules, all prefs or draws hidden cards again.

## On a real iPhone

The owner's phone (AmuxApp 11755), from the server's request log: 1,000 requests over 6 minutes in
front on 2026-12-26, 09:21 to 09:28, in one worker's terminal, already on the page above.

| per minute in front | |
|---|---|
| all requests | 167 |
| status reads of 4 sent messages still "queued", the oldest three days old | 49 |
| worker list reads, with the list covered by the terminal | 28 |
| diagnostics | 22 |

What changed because of it:

- A receipt is read less often as it ages (a twentieth of its age, ten minutes at most). None is dropped.
- Under an open terminal the worker cards are not rebuilt, and a stream of fleet changes is read
  every 2.5 s. Closing the terminal draws what was missed.
- Terminal diagnostics go through the same five-a-minute counter as the others.

Each page now reports its own cost as a `page-vitals` beacon (when hidden after 20 s in front, or
every 5 minutes): load times, requests, bytes, main-thread stalls, time spent applying list changes,
slow taps, DOM nodes. The iPhone app adds `ios-usage`, iOS's own daily CPU, peak memory and network.

    curl -sk "$(amux url)/api/client-debug?kind=page-vitals&limit=500"

It keeps the last 500 beacons of all kinds; `~/.amux/logs/server-rs.log*` holds older ones.

### The first report from the phone (15:12 to 15:16, AmuxApp 12005)

Requests per minute, first minute of each sample left out. The use differed, so only part of the
drop is the change: 182 to 99 in all, status reads 47 to 13, worker list reads 30 to 20.

The page's own report: 211 s in front, 8.8 MB received, 0.4 s of stalls, and the first worker list
from the server applied 26.6 s after launch (0.4 s in most Mac app launches). The server answered that read
in 28 ms, so the time went on the link. Sharing the link: a copy of every running worker's terminal for
offline use, and the whole `prefs` store (0.95 MB on the wire).

| one offline pass, measured on 100 live terminals, gzip | |
|---|---|
| before: every running worker, whole log | 4,049 KB |
| after, first pass: the 80 the device keeps, last 40,000 characters | 834 KB |
| after, later passes: those not idle (66) | 722 KB |

- `GET /api/sessions/<n>/peek?tail=N` sends the end of the log only.
- An idle worker with nothing done since its copy is not read again for an hour.
- A pass used to read all 103 running workers and then drop the 23 it had read first, the busiest.
- Reading ahead waits for the server's worker list. The warm-up no longer reads all of `prefs`.
- `page-vitals` now splits the first list into asked, waited and body time (`boot_list_*`), with what
  else had arrived by then (`boot_kb`). Some of the 26.6 s came before most copies started, so this
  says what is left.

## Not done

- The board list is 2.9 MB at load. A third is `last_result` and `acceptance_criteria`, which most
  cards on screen do not show.
- `prefs` holds about 1,950 rows, many `commit_nudge_detail:<worker>` at 180 KB. Pages no longer
  read them, but nothing removes them.
- The Scheduler tab still reads all 4,112 schedules, most of them finished.
- About 7,000 nodes of `index.html` are built for views that are not open.
- The server leaves an interaction `queued` after a deferred send, so the page cannot learn it was delivered.
