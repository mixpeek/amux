# Navigation audit: breadcrumbs and Back

Owner request, 2026-12-24 (MSG-165247): "Implement proper breadcrumbs/back handling across
amux ui do a careful audit and test it all on different layers/pages etc."

This file has the audit (what each layer did before this change), the model every layer now
follows, and what is still open. The proof is `e2e/navigation-back.spec.ts` on `desktop`,
`mobile` and `ios-safari`, with the older `e2e/nav-back.spec.ts`.

## What was there

One history already existed: `_nav` in `crates/amux-dashboard/static/app.js` (owner,
2026-10-28). It recorded a *place* (a tab, a worker, a board card or a file) 350 ms after any
of seven wrapped functions ran, pushed one browser history entry per place, and drove:

- the `‹` button (`.nav-back-btn`) in the header, the worker header and the file header, shown
  only when there was an earlier place;
- a long press or right click on it: the last 15 places;
- the browser's Back and Forward, ⌘[ and ⌘], and the iOS and Mac apps' swipe
  (`allowsBackForwardNavigationGestures = true` in `ios/AmuxApp/Sources/WebView.swift` and
  `desktop/amux-desktop.swift`; both walk the same web history).

A place compared only its kind and id. Everything below a tab was invisible to it.

## The audit

Columns: **‹** is the header back chevron, **Back** the browser's Back and the iOS swipe
(the same history), **Crumbs** whether a breadcrumb exists, **Reload** whether the address
brings the layer back.

| # | Layer | ‹ before | Back before | Crumbs before | Reload before | Defect | Target, now |
|---|---|---|---|---|---|---|---|
| 1 | A top-level tab (all 44: Home, Workers, Board, Files, Messages, Craft, Social, Calendar, Apps, Connectors, Skills, Draw, Map, Boxes, ...) | shown when any earlier place existed, went to it | previous place | page title only (wide screens) | yes, `#view=` | ‹ came and went on the same tab depending on history | no ‹ on a tab (the tab bar leaves it); Back, swipe and ⌘[ still walk the history |
| 2 | A worker (`#peek=`) | shown only with history | previous place | none | yes | a worker opened from a link or a reload had no ‹, only its X | ‹ always; with no history it goes up to Workers (`nav_back_fallback`); trail `Workers › name` beside the name |
| 3 | A worker's tab (Commits, Cards, Memory, ...) | same entry as the worker | skipped every tab, left the worker | none | yes, `&tab=` | switching tabs was not a step back | each tab is an entry; trail `Workers › name › Commits` |
| 4 | A folder in a worker's Files tab (bbb5732b7) | same entry | left the worker | the Files view's own path crumbs | no: `&tab=files` only, the folder was lost | folder steps invisible to Back; reload lost the folder | each folder is an entry; `&at=<folder>`; trail `Workers › name › Files › src` |
| 5 | Files tab, a folder | same entry | left Files | Files' own `/ › a › b` | yes, `#path=` | going into five folders and pressing Back left Files | each folder is an entry; header trail `Files › … › a › b` (last three, "…" opens the folder above) |
| 6 | The file viewer | shown | closed it | file subpath line | yes, `#path=` | none | unchanged; it is the last crumb |
| 7 | A board card | shown | closed it | none | only when opened from a `#issue=` link; a card opened from the board had no address, and closing a linked card left `#issue=` so a reload reopened it | no address, stale address; the card's own Back button closed it as a new step, unlike the browser Back | `#issue=<id>` while open, removed when it closes; the card's Back is `navBack()`; trail `Board › ID · title` |
| 8 | Settings (full page over everything) | not a place: hidden behind it | went to the place under Settings and left Settings open on top | none | no | Back did not close Settings; no address | Settings is a layer; `#settings=<pane>`; Back closes it |
| 9 | A Settings pane (Account, Workers, Notifications, ...) | none | as above | none | from localStorage only | panes were not steps; Settings' own "Back" button closed Settings, unlike every other Back | each pane is an entry; Settings' Back button is `navBack()`; trail `Settings › Workers` in its sidebar |
| 10 | Craft: a kind (Slides, Images, ...) | same entry | left Craft | Craft's own ← (up) only | no | invisible to Back, no address | entry; `#view=craft&at=` ; trail `Craft › Slides` |
| 11 | Craft: a folder in a kind | same entry | left Craft | none | no | same | entry; trail `Craft › Slides › q4` |
| 12 | Craft: a document | file viewer (row 6) | closed it | none | yes | none | unchanged |
| 13 | Craft: a new document's editor | same entry | left Craft with the editor still mounted | none | no | Back left an editor open behind | entry; Back leaves the editor through its own unsaved-changes check |
| 14 | Craft: Apps | same entry | left Craft | none | no | same | entry `&at=apps` |
| 15 | Social: a section (Needs review, History, Analytics) | same entry | left Social | none | no | same | entry; `#view=social&at=history`; trail `Social › History` |
| 16 | Social: a post | no post view on main at this audit (wt-sqedit is adding one) | n/a | n/a | n/a | n/a | a post view built as a dialog closes on Back (row 22); one built as a layer adds a `_navSubs.social` crumb |
| 17 | Home: a conversation | same entry | left Home | none | chat id from localStorage only | invisible to Back | entry; `#view=home&at=o:<id>` or `chat:<id>`; trail `Home › Conversation` |
| 18 | Home: the Work side | same entry | left Home | none | localStorage only | same | entry `&at=work`; trail `Home › Work` |
| 19 | Home: a worker embedded in Work (`?peekEmbed=` iframe) | same entry; inside the iframe there is no history (`_navEnabled` false) | left Home | none | no | same | entry `&at=work:<name>`; trail `Home › Work › title`; on a narrow screen it opens the worker itself (row 2) |
| 20 | Messages: a conversation | same entry | left Messages | none | only from a `#messages=` link | invisible to Back | open: Messages restores its own last conversation; a `_navSubs` entry is the next step |
| 21 | Apps: managing an app, and each of its tabs | same entry | left the tab | none | `&app=`, `&tab=` | invisible to Back | fixed: `_navSubs.pages`; the address keeps its readable form |
| 21b | Apps: an open app, CRM: a record's drawer, Tasks: a task | same entry | left the tab | none | only from their links (`&open=`, `&seq=`, `#task=`) | invisible to Back | open: each is one `_navSubs` entry (get, set, crumbs) |
| 22 | A dialog (`showConfirm`, `.modal-overlay`, `.board-edit-overlay`, any full backdrop on `<body>`) | under it | navigated the page under the open dialog, which stayed open | n/a | n/a | Back did not close the dialog | Back closes the dialog and goes nowhere else; closing it by its own button takes the entry off |
| 23 | Presentation mode | own entry already (`amuxPresent`) | closed it | n/a | n/a | none | unchanged |
| 24 | ⌘K, the notification panel, ⋯ menus | n/a | not dialogs (no full backdrop) | n/a | n/a | none | unchanged: Escape and an outside click close them |
| 25 | A worker inside a Split pane or a Workspace tile, the Mac Settings window | nav disabled (`_navEnabled`) | the host page's | none | the host's | none | unchanged: the host page owns Back |

Found while auditing, fixed here:

- **Escape never closed `showConfirm`.** The topmost-dialog finder required a backdrop as tall
  as the window, and `#modal-backdrop` starts below the in-page tab bar (762 of 800 px, measured).
  It also counted the always-present, click-through `.board-edit-overlay` as an open dialog. The
  finder (`_topModal`) now accepts a backdrop that starts under the tab bar and skips
  `pointer-events: none` overlays, and Back uses the same finder.

Counted: 25 layer rows; 28 defects. Fixed here, 24: rows 1, 2, 3 and 5 one each, rows 4, 8 and
9 two each, row 7 three, rows 10, 11, 13, 14, 15, 17, 18, 19 and 22 one each, and two in the
Escape finder. Still open, 4: the layers in rows 20 and 21.

## The model

One history, extended rather than duplicated:

1. **A place is a layer at every depth.** `_navCurrent()` returns the tab, worker, card, file or
   Settings pane, plus `tab` for a worker and `sub` for the layer below a tab. Two places are the
   same only when every depth matches (`_navSame`).
2. **A layer below a tab registers once in `_navSubs`**: `get()` (the layer on screen, `''` at the
   tab's top), `set(sub)` (show it) and `crumbs(sub)` (labels from the top down). That one entry
   drives the history entry, the address, the trail and the reload. Today: `files`, `peek:files`,
   `craft`, `social`, `home`.
3. **Every layer deeper than a tab has an address.** `#view=<tab>&at=<sub>`, `#peek=<w>&tab=<t>&at=<sub>`,
   `#path=` for Files, `#issue=` for a card, `#settings=<pane>` for Settings. A reload or a pasted
   link opens it (`_handleDeeplink`).
4. **A new entry needs a person.** A change of tab, worker, card, file or Settings is always an
   entry. A deeper change of the same place is an entry only after a click, tap or key; otherwise
   (Files settling on the home folder, a worker reopening on its saved tab, a reload) it updates
   the entry in place.
5. **The header ‹ and the browser's Back are one action**, `navBack()` → `history.back()`. With
   nothing behind (a link or a reload), the ‹ goes up one layer, replacing the entry, and beacons
   `verdict=nav_back_fallback` (`nav_back_nowhere` if there is no layer above). It never leaves
   amux.
6. **A tab shows no ‹.** Its tab bar is how you leave it. Back, the swipe and ⌘[ still walk the
   history from a tab.
7. **A dialog closes on Back** and goes nowhere else. Opening one adds an entry at the same
   address; closing it any other way takes the entry off.
8. **One trail, one helper.** `_navTrail()` builds the crumbs from what is on screen and
   `_navCrumbsHtml` draws them: in the header's page title, before and after a worker's name, and
   in Settings' sidebar. Every crumb but the last opens its layer; a crumb that is where Back would
   go is Back.
9. **On a phone the trail folds into the ‹**: no trail row, and the ‹ carries the name of where it
   goes (`‹ Files`), in the same row it already had.

## Still open

- Rows 20 and 21: Messages conversation, an open app, a CRM drawer and a task each need one
  `_navSubs` entry.
- Row 16: when the Social post view lands, give it a crumb or let it be a dialog.
- The file viewer shows its folder as a subpath line, not the trail.
- A worker's Files tab keeps its own "← <tab>" button (bbb5732b7), which returns to the tab
  it came from; it usually matches Back and could become `navBack()`.
