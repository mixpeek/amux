# The browser: one layout, two homes

Owner ask, 2026-12-24 (MSG-164494): rebuild the Browser tab, the global one and a
worker's, around Athena's browser, and make it as responsive. Read from Athena
0.1.1813 as installed.

## What it is

One shell (`#bw-shell`): tabs, one address row, the page, and a side panel. It lives
in the Browser tab and moves into a worker's Browser tab while that is open
(`_bwHostTo`), the way Athena moves a tab between its windows. There is one set of
markup and one set of functions.

| Athena | Here |
|---|---|
| Tab strip; a green dot on a tab the agent is using | Your pages, then each worker's (`GET /api/browser/control`, `open`) |
| Back, Forward, Reload, "Search or enter an address" | Same. A host becomes https, localhost http, anything else a search |
| One browser profile per Mac | A profile picker inside the address field, and profile cards when nothing is open |
| "Stay signed in to your sites", Import, Not now, Don't show again | Same offer, over the existing import |
| "Athena is using this page", Stop | "seller is using this page", Take over |
| Comment on the page | Numbered comments, each naming its element, sent with the message |
| Ask Athena panel | Ask a worker; a second tab lists the worker's steps |
| More menu for what does not fit | Same; setup, elements and the inspector live there |

A new tab of your own is a browser session named `owner-tab-N`. It joins the Chrome
already running its profile, so two tabs on one profile share sign-ins. Only your own
tabs have a close button: closing a worker's page would stop its work.

"Run agent" is gone. It called `/api/browser/agent`, which always answered 501.

On a phone the picker stands in for the tabs, who has the page sits under it, and the
side panel takes the page's place. One row above the page.

## Why Athena feels fast, and what changed here

On the Mac its page is a Chromium view inside the window: nothing is streamed. Its
cloud browser is a Hyperbrowser session shown through that service's live page. Ours
is always a picture of a Chrome on the server, so the work is in the path to it.

- The live view opens as soon as the server says a page is open. It used to wait for a
  screenshot, up to 1.5 s after a start.
- Up to three pictures travel at once. One at a time made the picture rate one per
  round trip.
- Pictures are made at the size they are shown, and the pointer takes the page's shape.
- A click returns when the page has reacted and been still for 120 ms. It used to
  sleep 600 ms every time. 600 ms is still the limit when nothing happens.
- The trace picture of a step is taken after the worker has its answer. The session's
  next step waits for it, so a picture always shows its own step.
- `amux browser route batch` runs up to 25 known steps in one call and returns the page
  afterwards. A worker's time goes to the turns between steps, so this saves more than
  any of the above. Each step passes the same checks as a call of its own, and the batch
  stops at the first that fails.

## What Athena's agent is given (asked in its app, 2026-12-24)

It has no ladder. Tools for reading pages, for its own browser and for Mac apps sit side
by side, each with a rule for when to use it. `browse` reads up to 20 public pages with no
browser. `chrome_batch` takes 25 steps. `chrome_wait_for` has a `sign_in` mode that waits
for the person to sign in or pass a human check, so the turn does not end there. It said
it had no tool for the owner's Chrome, because its Chrome extension is not connected, and
no Mac app control in that chat.

Watched once: a public practice form (name, size, topping, instructions) took three calls
(open, read, batch), about 20 s after the site was allowed. It had waited about 50 s for a
person to answer "Allow Athena to use httpbin.org?", which it asks for every new site.

Copied too: the sign-in wait (`amux browser route wait-sign-in`). Not copied: reading many
public pages in one call, because workers already have their own web fetch for that.

## Windows a page opens (2026-12-25)

A "Sign in with" button opens a window, and the answer comes back to the page that opened
it. Two things stopped a worker there:

- Chrome blocks a window opened by a script that no person set off. A click by selector
  or by index runs as a script, so the window never came and the step still answered ok.
  Those two clicks now carry `userGesture`. Scripts a worker runs with `eval` do not.
- A window that did open was not mentioned, and there was no way onto it.

Now a step that opens a tab or window lists it in `opened_tabs`, and `state` lists one that
came late. `{"action":"tab","tab":"new"}` moves to it (`first`, or the start of an id, also
work), and `{"action":"tab"}` lists them. When the window closes, the worker is back on the
page that opened it. A window belongs to the session whose page opened it, so another
worker is never put in it.

Checked in real Chrome with a made-up sign-in window: the pop-up opened, closed, and the
first page had its answer. The switch took 90 ms once and 650 ms on a busier Mac.
Playwright's own Chromium has no pop-up blocker, so a test there cannot catch the first
point.

## Opening and closing (2026-12-25)

On a busy Mac a worker spent 65 s of a 121 s task opening and closing Chrome. Three causes:

- **Every close took 8 s.** The server waited for Chrome's process to disappear, and an
  exited child stays until its parent waits for it, so the wait always ran to its limit.
- **A second `start` closed the browser and launched another.** Now a start by the session
  that owns the open browser goes to the page in it and answers `reused: true`. It still
  launches a new one when the open one does not answer, when one of the two is headless and
  the other is not, or when asked with `fresh: true`.
- **A start cleared every session's place in its tabs**, left from when one browser served
  the whole machine. It clears only its own now.

`navigate` was missing from the list of actions, so the worker changed `location` with a
script. It is listed, and works on `/api/browser/action` too.
