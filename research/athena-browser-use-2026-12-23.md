# Athena's browser and browser use: how it works, and what amux should copy

Date: 2026-12-23. Athena 0.1.1804, read statically from the unpacked bundle. amux read at origin/main `dc944a401`.

**How to read the citations.** A bare number such as `78119` is a line in Athena's `out/main/index.js`. Renderer files are minified to one line, so they are cited by file name. amux paths are written in full or shortened as below. "Inferred" marks anything I concluded without a line that says it outright.

- `api/browser.rs` is `crates/amux-server/src/api/browser.rs`
- `integrations/browser.rs` is `crates/amux-server/src/integrations/browser.rs`
- `driver.mjs` is `scripts/browser-route-driver.mjs`
- `app.js` and `index.html` are in `crates/amux-dashboard/static/`. A peer has uncommitted edits in both, so their numbers here come from origin/main.

**One check went beyond reading.** I ran amux's own `STATE_JS` and a scripted alert against a throwaway headless Chrome with an empty temporary profile and fake values. Athena, the amux server and every real profile were left alone. The scripts are `/private/tmp/claude-501/s/222109626687/scratchpad/myscripts/probe.mjs` and `/private/tmp/claude-501/s/222109626687/scratchpad/myscripts/probe2.mjs`.

## Summary

1. Athena's browser is a set of Electron `WebContentsView` pages laid over a chat window. The agent drives the same live pages the person sees, over CDP, through 13 verbs, most of them named as in Claude in Chrome, plus `page_subscription`.
2. The parts worth copying are the shared live tab with a visible "in use, Stop" badge, dialog handling, point-at-an-element comments, a settled wait, ranked `find`, scoped reads, secret redaction and errors that name the next step.
3. amux is already ahead on grounded clicks, stated postconditions, frames and shadow DOM, uploads, downloads, headless parallel work, and approval of outbound messages. Section 7 lists these so nobody replaces them with Athena's weaker versions.
4. Two amux defects turned up and should be fixed before any new feature:
   - `GET /api/browser/state` returns the contents of an unlabelled password field in `label`.
   - A page that opens a JavaScript alert stops answering amux's verbs, and amux has no verb to close the alert.

## 1. The browser tab

### Hosting and layout

Each tab is one `WebContentsView` with sandbox and context isolation on and Node off (82795-82809). It is added to its window hidden (82810-82811) and shown only once the window's page reports where it goes.

There are two hosts: the main window and a separate "Athena Browser" window (`BrowserTabHost`, 65662; the window is 1280x860, minimum 640x480, 68762-68830). A tab moves between them by detaching its view from one window and attaching it to the other, so the page is never reloaded (83411-83427).

The renderer draws an empty box where the page should be. A `ResizeObserver` and window resize handler measure it, batch through `requestAnimationFrame`, and send the rectangle to the main process (`styles-DZD9z0A3.js`, the hook that calls `browserPlace`). Main rounds it and calls `setBounds` (83302-83341).

**Occlusion.** A native view always paints above the page's HTML, so a menu or dialog would be hidden behind it. Athena keeps a `covered` flag. While the command palette or a dialog is open, the hook sends `bounds: null`, and main hides the view (83306-83311). Keyboard focus is lent to the window and given back afterwards (83342-83367).

### Lifecycle

- A registry holds url, title, loading, back/forward, focused, active, `openedBy` (person or agent) and `agentActive` (83268-83283).
- Every close records one of seven causes, such as "the person closed it" or "its page closed itself" (65786-65816). The last 50 are remembered (65848-65863). An agent that uses a closed tab is told why and what to call next (74316-74322, 74479-74483).
- If the page's process dies, the view is hidden and the tab shows "This page stopped" with Reload (82452-82455, 82875-82888; `BrowserToolbarButton-8xvh4gJK.js`).
- Closing or reloading the window closes its tabs (206950, 206995). I found no code that restores tabs at the next launch.

### Address bar and history

- Text that looks like a host becomes `https://`, localhost becomes `http://`, and anything else becomes a Google search (65716-65726).
- Only `http`, `https` and `about:blank` load. `mailto:` goes to the default app. Everything else is blocked (65694-65715), including on page-started navigations and redirects (83463-83474).
- The toolbar has Back, Forward, Reload or Stop, the address field, the agent badge, Comment, and Open in your browser (`BrowserPane-BbMx7zKO.js`, `browser-D7zTmYu6.js`).
- History is back and forward only. I found no history list and no bookmarks.

### Session, permissions, downloads, popups, dialogs, find, zoom

| Topic | What Athena does |
|---|---|
| Partition | `persist:browser-<hash of environment and user id>`, so each signed-in person has their own cookies (65742-65749). Signing out or switching user closes every tab (199103-199122). |
| User agent | The Electron and Athena tokens are stripped (65739-65741, 82570). |
| Permissions | Fullscreen, sanitized clipboard write and pointer lock only. Camera, microphone, location and notifications are refused without a prompt (65763-65767, 82571-82576). |
| Downloads | The only `will-download` handler is on the default session, for another feature (208888). Browser tabs therefore get Electron's default behaviour (inferred: a save dialog). The agent has no download or upload verb (70788-70800). |
| Popups | `new-window` opens a 520x680 window. Other targets become a tab beside the opener, keeping the referrer and any POST body (83486-83520). The popup window is not added to the tab registry, so the agent cannot see it (inferred). |
| Dialogs | Shown to the person by Chromium. The agent answers with `handle_dialog` (section 2). |
| Find in page, zoom | No `findInPage`, zoom call or zoom menu role exists in the main process. |
| Clear data | One action, after a confirmation, wipes storage and cache and reloads the tabs (201785-201807). |
| Default browser | A small helper app registers `http` and `https` and starts Athena with `--athena-browser` (its `Info.plist` and strings; 65666-65682). At most 10 URLs are accepted per launch. |

### Chat beside the page, and one tab shared by two

In the main window a browser tab is a layout tab next to the chat. In the Athena Browser window, a 400 px "Ask Athena" panel sits at the right and can be hidden (`browser-D7zTmYu6.js`).

Each run is told which tabs it may use and which is in front: `allowed_tab_ids`, `session_tab_id` and `session_id` go in the run configuration (`styles-DZD9z0A3.js`).

The person and the agent use the same live page. Three mechanisms make that workable:

1. **The tab is brought into view first.** Before every verb the host selects the tab and waits up to 3 s for it to be laid out (78333-78339). If the window is hidden or minimized, the verb fails and says so (74545-74550).
2. **A badge shows who is acting.** `agentActive` turns on at the first verb and stays for 6 s after the last (78229, 78340-78364). The toolbar shows "Athena is using this page" with Stop.
3. **Calls run one at a time per tab** (74394-74402, and again inside the tab at 78219-78223).

There is no lock against the person. I found no check in the browser agent for the person typing or clicking at the same moment, although Athena's Mac-app tools do have one (`person_active`, 71886).

The cost of this design is that the agent cannot work in a background tab. Every verb pulls its tab to the front.

## 2. The agent loop

### Transport

Each tab is driven through Electron's `webContents.debugger` (78231-78251). Attachments are counted leases, so the agent, comments and subscriptions share one debugger and the last to finish detaches it (91339-91384).

One long-lived `BrowserPage` per tab enables Page, Runtime, Network, DOM and Accessibility (76213, 76474-76496). It keeps the ref map, console log, network log and dialog state between calls. This persistent connection is the main structural difference from amux, which opens a new CDP connection for each API call (`integrations/browser.rs:3040-3047`).

The default command limit is 15 s (74727). A whole tool call is cut off at 110 s (28665).

### Verbs

| Verb | Implementation | Lines |
|---|---|---|
| `tabs_context_mcp`, `tabs_create_mcp` | Answered from the tab list. Each reply notes that this browser is separate from the person's Chrome. | 74683-74721 |
| `navigate` | `Page.navigate` or `navigateToHistoryEntry`, then waits for progress on the top frame. Gives up after 5 s with no progress, or 30 s in total. | 77680-77727, 76455-76467 |
| `read_page` | `Accessibility.getFullAXTree`, written as indented text. | 77728-77750 |
| `find` | Scores the same tree against a query and returns up to 8 candidates. | 77780-77787, 75293-75335 |
| `computer` | 13 actions: four kinds of click, hover, drag, type, key, scroll, scroll_to, screenshot, zoom, wait. | 70811-70825, 76580-77111 |
| `form_input` | Sets a value on the node, then fires `input` and `change`. Takes a ref or a CSS selector. | 77460-77516, 77844-77892 |
| `get_page_text` | Visible text of `article`, else `main`, else `body`, read in an isolated world. | 77408-77436, 77893-77914 |
| `javascript_tool` | `Runtime.evaluate` in REPL mode. A script past its limit is terminated. | 77915-77936, 74923-74944 |
| `read_console_messages`, `read_network_requests` | Last 1,000 entries each, collected from CDP events and reset on a new document. | 75865-76030 |
| `wait_for` | Six modes, below. | 77970-78079 |
| `handle_dialog` | `Page.handleJavaScriptDialog`. | 78080-78097 |
| `page_subscription` | Section 4. | 74603-74680 |

### The element tree and its refs

A ref is `f0_n<backendNodeId>` (75460-75462). Backend node ids last as long as the DOM node, so a ref survives a re-render that keeps the node.

- An element counts as interactive if it has one of 17 roles or is focusable (75435-75475).
- A ref from an earlier document is refused. Athena records which document each ref came from, because a new renderer process can reuse the same numbers (76234-76240, 76339-76353).
- If a ref misses, the tree is read once more before failing (76333-76337, 76391-76409).
- A read can be limited to one element by CSS selector or ref (77751-77760, 75521-75529).

**Limits to avoid copying.** The schema accepts `depth` and `max_chars` (70862-70864), but nothing in the read path uses either, so a large page returns in full. Only the top frame's tree is read (76307-76327). Iframe contents are therefore missing, and the reply does not say so.

### Clicks and typing

1. Wait up to 3 s if the page is loading (76533, 76817).
2. Resolve the ref, scroll it into view and take the centre of its box (76819-76824). A coordinate is scaled from screenshot space instead.
3. If a new document loaded while the ref was being located, refuse (76826-76833).
4. Snapshot the page, send move, press and release, settle, then snapshot again (76846-76883).
5. Return what changed: `navigated`, `dom_changed`, `target_state_changed`, `focus_changed`, `scrolled`, `selection_changed` or `no_change` (75081-75092). For no change the reply says to re-read and use a ref (76545).

The reply also names the control under the point by role and accessible name, and never uses a field's typed contents as its name (75123-75177).

If a press was sent and something then fails, the owed release is still sent so the button does not stay down (76779-76796). Typing sends one `char` key event per character (76990-77016). Keys accept combinations such as `cmd+shift+k` (75802-75864, 77017-77111). Scrolling sends 100 px wheel steps at a point, so an inner scrolling pane works (76919-76942).

Athena has no check that another element covers the target. amux does.

### Screenshots

Every screenshot is captured as PNG, resized to exactly 1280x720 and sent as JPEG at quality 0.85, lowered until it fits about 1.4 MB of base64 (76063-76070, 76156-76169, 76614-76673). Incoming coordinates are scaled from 1280x720 to the page's CSS size (76107-76116).

`zoom` captures a region at higher resolution (76674-76730).

The fixed size gives the model one coordinate space. It also squashes any tab that is not 16:9, because width and height are set independently (78319). Copy the idea of a stated coordinate space and keep the aspect ratio.

### Waiting for a page to settle

After an action Athena waits at least 500 ms, then up to 3 s for a load the action started (76218-76219, 76469-76473).

`wait_for` has these modes (70906-70913): `selector`, `text`, `condition`, `navigation`, `load_state`, `settled`. The last is the valuable one. It fingerprints the element count, the text and the field values, and returns when nothing has changed for `stable_ms` (default 600). A password contributes only its length (70714-70774). On timeout it reports how many changes it saw (70775-70787).

`navigation` and `load_state` share one code path that waits for loading to stop (78070-78078). `navigation` therefore returns at once if nothing is loading.

### Error codes

Codes are at 70493-70514. The message always says what to do next.

| Code | What the model is told |
|---|---|
| `site_permission_required` | The person refused, or nobody answered in N seconds. Tell them which site you need. |
| `decision_check_refused` | A person must confirm this page. Agents never read or act on it. |
| `browser_disabled` | The browser is switched off for the agent. |
| `browser_unavailable` | The window is hidden, or the tab is gone. Ask the person to open it. |
| `element_not_found` | The page has probably changed. Read it again and use a fresh ref. |
| `dialog_blocking` | An alert, confirm or prompt is open, with its text. Call `handle_dialog`. |
| `timeout` | It ran out of time and may have partly applied. |
| `invalid_input`, `action_failed`, `unknown_tool` | The schema problem, the page's error, or an unsupported verb. |

### Dialogs, iframes, background tabs

**Dialogs.** Every command races against `Page.javascriptDialogOpening` (74865-74911). A click that opens an alert returns straight away with the dialog's type and message in place of a hang (76859-76871). Further page commands are refused with `dialog_blocking`. Typing reports how many characters went in before the dialog opened (77002-77010). `beforeunload` has its own wording (74758-74764).

**Iframes.** Not read, as above. A click by coordinate should still reach one, since input goes to the tab (inferred).

**Background tabs.** Not supported, as above.

## 3. Safety

### Site consent

Consent is per hostname, for the conversation or always (74334-74377). It is checked on the current page before every verb, and on the destination of `navigate` (74538-74544). After bringing the tab forward Athena checks again, in case the page moved to another site (74552). A page that keeps changing site fails after three tries (74297, 74490-74507).

The prompt is a native dialog with Allow, Cancel and Always Allow. An unanswered prompt expires after 100 s (28666). If the conversation contains outside content, such as someone else's email, each action asks once more, with Cancel as the default (74344-74353, 74467-74478).

### Secret redaction

`read_page` and `find` replace the value of secret fields with `[redacted]`. A field is secret if any of these holds (75336-75387):

- its type is password
- its `autocomplete` names a password, one-time code or card number
- it is visually masked by CSS
- its label, placeholder, name or id reads like a secret

If that check fails to run, every text field is redacted (76313-76315, 75506). That default is worth copying.

This is a guard against accidental exposure. `javascript_tool` can still read any field, and `form_input` returns the value it set.

### Stop

Stop on the badge, or Command-Shift-Escape anywhere (98108-98111), turns the browser agent off (204586-204590). It cancels open prompts, ends subscriptions and detaches from the tabs (98095-98100). The setting is saved, so the agent stays off until the person turns it on again in Settings (98394-98414).

Local tabs have no "take over, then hand back". That exists only for cloud tabs (204685-204694).

### Refusals and guards

- **Passkey guard.** It covers Athena's own approval pages, recognised by a path ending in `decision-check` (74227-74242). It is checked before, during and after each verb (74430-74437, 74585). It is not a general WebAuthn guard.
- **Remote calls.** Requests from the person's other Athena apps cannot use this browser (97949-97954).
- **Prompt-injection labels.** `read_page` and `get_page_text` scan the first 80,000 characters against eight patterns. They attach a risk level and snippets, and block nothing (77517-77636).
- **Landing URLs.** Single-use sign-in values are cut from log lines, including `_mt`, `_mah` and `_pe` (65727-65738).
- **Cookies at rest.** Cookies saved before encryption was on are rewritten once so none stays in plain text (78865-78939).

## 4. Comments and page subscriptions

### Comments on the page

The person presses Comment, moves over the page, and the element under the pointer is outlined. A click picks it without the page receiving the click. Then:

1. The picker runs in an isolated world and swallows pointer events in the capture phase (78384-78552). Only trusted events count (78422). It also installs in each new document (78801-78805).
2. The pick records up to 300 characters of text, the tag, role and label (78476-78497).
3. A numbered blue box is drawn, a screenshot is taken with the other markers hidden, and all markers return (78505-78528, 78651-78694). The image has a longest side of 1,568 px (193574-193585).
4. A strip above the page lists each comment with a box asking "What should Athena do here?" (`BrowserPane-BbMx7zKO.js`).
5. Send uploads the pictures and adds one message naming each element, its number and the note (`styles-DZD9z0A3.js`).

The limit is 20 comments (23309). Frames cannot be picked into; the frame itself is selected (78439-78454). The recorded fields are text, tag, role, label and page URL, with no selector or ref, so the agent has to find the element again.

### Page subscriptions

The agent asks to be told when the person clicks, edits a field or changes page. It then ends its turn (74676).

- Up to 5 per conversation, optionally limited to a CSS selector (9847, 80900-80905).
- Clicks and edits come from trusted DOM events in an isolated world (80664-80682). Page changes come from the tab list (80997-81034).
- Field values are never sent, only the control's name. Events on secret fields are dropped (9893-9923). URLs lose their query, and token-like path parts become `:token` (9868-9882).
- An event is dropped if the site is no longer allowed (74594-74602).
- Pending events, up to 20, are delivered as one message. It says it is automatic and that quoted names are page content (9937-9978).
- The person can pause or end it above the message box (74676, 204557-204585).

## 5. Its own browser or the person's Chrome

Settings offers "Athena's Browser" or "Your Chrome", with this explanation: "Athena uses this browser for web tasks unless you ask for the other one." If Chrome is not connected, Athena uses its own (`SettingsPane-C23GNXxQ.js`).

Choosing Chrome only adds `preferred_browser: "chrome"` to the run configuration (97650, 200415-200422; `styles-DZD9z0A3.js`). The choice is made on Athena's server, so I could not see the rule. Switching to Chrome counts as granting access and needs confirmation (168007-168009).

The Chrome path is separate from everything in section 2:

| | Athena's browser | Your Chrome |
|---|---|---|
| Driven by | This app, over CDP | The "Athena in Chrome" extension, through Athena's servers (inferred: this app has no code that drives Chrome) |
| Sign-ins | Made there, or imported | The person's own |
| Consent | Per site, native dialog | Approved in the chat, then until Stop |
| Setup | None | Install the extension, allow the browser, turn on sharing |

The native messaging bridge, `athena-chrome-bridge`, carries sign-in sync only. Its three message types are `hello`, `identity` and `changed` (80069-80086). It carries no page commands.

## 6. Corrections to the earlier write-ups

1. **Version.** The profiles write-up says v0.1.0. That is the launcher helper's version. The app is 0.1.1804.
2. **Hosting.** It says the browser runs in a dedicated window. Tabs live in either of two windows.
3. **Cookie import.** It says cookies are set with `Network.setCookie` over CDP. They are set with Electron's `session.cookies.set`, then flushed (80006, 80013).
4. **amux gaps already closed.** Import from local browsers per site is in `api/browser_import.rs`. Sign-in sync is in `runtime_jobs/browser_login_sync.rs`. Watching a person do a task is in `api/browser_watch.rs`. Teardown rows 11 and 17 should no longer read as gaps.
5. **Verb list.** The list moved from line 62184 to 70788, and `page_subscription` makes 14 tools.
6. **New: Continue in the Cloud.** The code can move a live tab to a cloud browser and back, by reloading it with its session or by pausing it in a modified Chromium engine (81094-81124, 23002). It is off in the shipped app (`continuesTabsInCloud: false`, 27534) and on only in "Athena Custom Build" (27545). The engine's folder is absent from this install.
7. **Passkey guard.** It applies to Athena's own approval pages, as described in section 3.

## 7. Where amux is already ahead

Keep these. Athena has no equivalent, or a weaker one.

| amux today | Where |
|---|---|
| A click waits for the element to stop moving and refuses if something covers it, naming the cover | `integrations/browser.rs:5529-5589`, `5734-5756` |
| `expect`: the caller states the outcome and gets a failure if it did not happen | `integrations/browser.rs:5505-5522`, `5683-5730` |
| Observation ids, so a stale ref is refused | `integrations/browser.rs:5038-5046` |
| Same-origin frames and open shadow roots are read, and unreadable frames are counted | `integrations/browser.rs:5048-5071`, `5134`, `5154-5157` |
| Element lists say when they are cut | `integrations/browser.rs:5138-5153` |
| File upload and download | `api/browser.rs:4508-4574` |
| Headless, many workers in parallel, one profile shared by tab | `docs/design/browser-methods.md`, "The fix is join" |
| Typing on a messaging site needs approval of the exact message | `api/outbound.rs:412` |
| Recording a person's steps, with redaction inside the page | `api/browser_watch.rs:1-37` |
| Durable, redacted audit of every verb, including raw CDP | `api/browser.rs:4239-4249`, `api/cdp_proxy.rs:1-22` |

## 8. What to build

### A. Stop `state` returning secrets (first, small)

`STATE_JS` builds `label` as `aria-label || innerText || value || placeholder` with no password check (`integrations/browser.rs:5115`). `nameOf`, just above it, does skip passwords (`5110`), and `value` skips only `type=password` (`5128-5129`).

Measured with fake values:

| Field | `label` | `value` |
|---|---|---|
| `<input type=password>` | the password | omitted |
| `<input name=otp>` | the code | the code |
| text field labelled "API key" | the key | the key |

The same fallback to `value` appears in `ground_js` (`5568`) and `index_click_js` (`5226`). `type` returns the field's contents for anything except a password field (`api/browser.rs:4344-4352`).

Build: one shared JS predicate using the four tests in section 3. Never use a field's value as its label. Return `[redacted]` for a filled secret field, and redact every text field if the predicate throws. `browser_watch.rs` already has a similar pattern in `RECORDER`, so both should use one definition. The CDP rung's `state` does not return values (`driver.mjs:130`).

### B. Handle JavaScript dialogs (second, medium)

There is no `Page.enable`, dialog event or `handleJavaScriptDialog` anywhere in the server or the route driver.

Measured on headless Chrome, using one connection per call as amux does:

| Step | Result |
|---|---|
| Click a button that calls `alert()` | The mouse release never returned (8 s limit) |
| Evaluate or screenshot from a new connection | Both timed out |
| `Page.enable`, then close the dialog, from a new connection | `Page.enable` timed out; closing failed with "No dialog is showing" |
| Same, with `Page.enable` sent before the click | The event arrived, closing worked, the page recovered |
| Closing from a second connection while the first held Page | Failed. Only the connection that had Page enabled could close it |

So a `dialog` verb alone would fail. The server must hold one connection per driven tab with Page enabled before the dialog opens. Headed Chrome was not tested.

Build a "tab keeper" beside `NATIVE_TARGETS` (`integrations/browser.rs:3439`): one task per bound tab that owns a `CdpClient`, enables Page, Runtime and Network, and stores dialog state. Then:

- acting verbs race against the dialog event and return `{"dialog": {type, message}}`
- other page verbs answer 409 with code `dialog_blocking`
- `{"action":"dialog","accept":true,"text":"..."}` goes through the keeper

The keeper also supplies console and network events, new-tab detection and the live view, so items C, G and L build on it.

### C. A real shared tab (third, large)

Today the Browser view shows a PNG that is fetched again 900 ms after the last one finished (`app.js:83933-83939`). Clicks go by coordinate (`app.js:83942`), each printable key is its own request (`app.js:83982`), and there is no hover, drag or selection.

The Mac app cannot copy Athena directly. Its windows are `WKWebView` (`desktop/amux-desktop.swift:533`), which has no CDP, and off-server links open in the default browser (`1032-1038`). A native WebKit tab would be a second browser that the workers cannot drive.

Build it from the keeper instead: `Page.startScreencast` frames over a websocket, drawn to a canvas, with pointer, wheel and key events sent back as `Input.dispatch*`. The person then uses the same tab as the worker, on the Mac, the web or a phone. Add:

- a badge, "`<worker>` is using this page", on while a verb runs and for 6 s after
- **Take over** and **Hand back**. While taken over, the worker's acting verbs return `owner_took_over`, and reads still work. The same control already exists for the Mac in `integrations/computer_mac.rs:467-534` and `api/computer_mac.rs:43-68`
- the worker's chat beside the page, a tab strip, Forward and Reload

Take over is better than Athena's Stop, which turns the feature off until the person finds the setting. It is small and useful before the rest of C, so ship it first.

### D. Comment on the page and send to the worker (medium)

amux has notes for Apps, placed as a share of the app's width and height (`app.js:80755` onward). Nothing picks an element in a browsed page.

Build the section 4 picker as an isolated-world script and improve on it: include the amux `ref`, `observation_id` and a CSS selector, so the worker can act without searching. Deliver through the existing owner-message path, with one picture per comment.

### E. Missing pointer and key actions (small)

`BROWSER_ACTIONS` (`api/browser.rs:3955-3968`) has no hover, double-click, right-click, drag or element scroll.

- `scroll` runs `window.scrollBy(0, dy)` (`4443`), so an inner scrolling pane does not move, and the documented `dx` is ignored.
- `CDP_KEYS` has 10 keys and no modifiers (`integrations/browser.rs:5235-5246`). The dashboard sends Delete, Home and End (`app.js:83981`), which the server refuses with 400, and `_bwAction` never shows the error (`app.js:83961`).

### F. Site consent: a policy, no prompt

Athena asks per site because one person sits in front of it. amux workers run unattended, and the owner's standing rule is that workers decide without asking. Extend the existing scope instead: an optional site allow and deny list per profile, resolved as `AMUX_BROWSER_PROFILES_ALLOW` is (`api/browser_scope.rs`), checked before `navigate` and again before each acting verb, because a page can redirect. The default stays open.

### Skip

- The fixed 1280x720 screenshot, because it distorts.
- Bringing the tab forward for every verb, because amux works headless and in parallel.
- Top-frame-only reads.
- Continue in the Cloud, which needs a modified Chromium.

## 9. Ranked table

Effort: S is one or two files, M is several files or a new module, L is a new subsystem. Changes to `BROWSER_ACTIONS` should also reach the `amux` CLI help (`amux:7754`) and `driver.mjs`, so that the CDP rung either supports the action or refuses it clearly.

| # | Feature | How Athena does it | amux today | Gap | Effort | Files to change |
|---|---|---|---|---|---|---|
| 1 | Secret redaction in page reads | Four tests, redacts all if unsure (75336-75434) | `label` and `value` return secrets (`integrations/browser.rs:5115`, `5128`, `5568`; `api/browser.rs:4344`) | Leak, measured | S | `integrations/browser.rs`, `api/browser.rs`, `api/browser_watch.rs` (share the predicate) |
| 2 | JavaScript dialogs | Persistent Page session, commands race the event, `handle_dialog` (74865-74911, 78080) | None | Page stops answering, measured | M | New `integrations/browser_keeper.rs`; `integrations/browser.rs`, `api/browser.rs`, `driver.mjs` |
| 3 | Take over, hand back, "in use" badge | Badge for 6 s, Stop turns the agent off (78340, 98394) | Mac only (`computer_mac.rs:467`). Browser Stop aborts only the page's own request (`app.js:84364`) | Owner cannot pause a worker's browser | S | `api/browser.rs`, `app.js`, `index.html` |
| 4 | Live shared tab beside chat | Native view over the chat window (82795, 83302) | PNG poll (`app.js:83933`) | No live view, hover, drag or tab strip | L, after 2 | New `api/browser_live.rs`; keeper, `api/mod.rs`, `app.js`, `index.html` |
| 5 | Comment on an element | Isolated picker, numbered picture, message (78384-78694) | App notes only (`app.js:80755`) | None for browsed pages | M | New `api/browser_annotate.rs`; `api/mod.rs`, `app.js`, `index.html` |
| 6 | Hover, double, right, drag, wheel, key combinations | CDP input (76808-77111) | Left click, 10 keys, vertical window scroll (`api/browser.rs:3955`, `4443`; `integrations/browser.rs:5235`) | Actions missing | S | `integrations/browser.rs`, `api/browser.rs`, `driver.mjs`, `app.js` |
| 7 | Wait until settled, for a condition, for load | Fingerprint stable for 600 ms (70714-70774) | `selector` or `text` only (`api/browser.rs:4194`, `4583`) | Workers guess with sleeps (inferred) | S | `api/browser.rs`, `driver.mjs` |
| 8 | `find`, and a read limited to one element | Ranked top 8; selector or ref scope (75293, 77751) | First 120 elements, then `eval` (`integrations/browser.rs:5162`) | No search or scope | S | `integrations/browser.rs`, `api/browser.rs`, `driver.mjs` |
| 9 | New tabs and popups | Registered beside the opener; close causes kept (83503, 65848) | A worker is bound to one tab; no opener tracking or tabs verb (`integrations/browser.rs:4356`) | A `target=_blank` click can look like nothing happened (inferred) | M, after 2 | Keeper, `integrations/browser.rs`, `api/browser.rs` |
| 10 | Screenshot coordinate space, zoom | Stated size, region zoom (76614-76730) | Native reply omits viewport and scale (`api/browser.rs:3601`) | Coordinates can be off on a Retina headed window (inferred) | S | `api/browser.rs`, `integrations/browser.rs` |
| 11 | One error vocabulary | 10 codes, each with a next step (70493) | Grounded clicks have codes (`integrations/browser.rs:5576`); most other verbs return text | Uneven | S | `api/browser.rs`, `driver.mjs` |
| 12 | Tell the worker when the person acts | Pushed as a message, turn ends (74676, 9972) | Recorder is read by polling `GET /api/browser/watch` (`api/browser_watch.rs:166`) | No push | M | `api/browser_watch.rs`, `api/event_subs.rs` |
| 13 | Console and network from CDP | 1,000 entries from events (75865-76030) | Page shim, misses early console output (`integrations/browser.rs:4940`; `api/browser.rs:4730`) | Incomplete, and visible to the page | S, after 2 | Keeper, `api/browser.rs` |
| 14 | Prompt-injection label on page text | Eight patterns, advisory (77526) | None in `state` or `extract` | No warning | S | `integrations/browser.rs`, `api/browser.rs` |
| 15 | Name the control that was clicked | Role and name at the point (75123) | Grounded clicks only; `x,y` clicks return coordinates (`api/browser.rs:4276`) | Partial | S | `integrations/browser.rs`, `api/browser.rs` |
| 16 | Site policy | Per-site prompt (74354) | Profile scope and outbound gate (`browser_scope.rs`, `outbound.rs:412`) | No site list | M | `api/browser_scope.rs`, `api/browser.rs` |
| 17 | Claude in Chrome verb names | Mostly the same names (70788) | Own names; no match in the repo | Models must learn ours | S, after 2, 6-8 | `api/browser.rs` (aliases in `normalize_action_body`, 3974), `amux` |
| 18 | Default browser helper | Launcher app (65666) | Only the `amux://` scheme (`desktop/build-desktop.sh:125`) | None | S, after 4 | `desktop/build-desktop.sh`, `desktop/amux-desktop.swift` |

**A related amux defect.** The Browser tab's "Run agent" button posts to `/api/browser/agent` (`app.js:84330`), which always answers 501 (`api/browser.rs:5080-5097`). Either connect it to `amux browser route goal`, or replace it with "ask this worker", which fits item 4.

**Suggested order.** 1, 3 and 6 are independent and small. 2 comes next because 4, 9 and 13 depend on it. 5, 7 and 8 can run in parallel at any point.

## 10. What I could not determine

- How Athena's server chooses between the two browsers, and the tool descriptions the model sees. Both are on the server.
- How the "Athena in Chrome" extension drives pages. It is not in this app.
- What a download does in an Athena browser tab. No handler exists, so the default is inferred.
- Whether an alert freezes headed Chrome under amux in the same way. Only headless was tested.
- How often amux workers hit an alert in practice. I did not search production logs.
