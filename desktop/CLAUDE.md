<!-- rules: parent=../CLAUDE.md owner=amux-vision enforces=A7,A11 -->
# desktop (the Mac app)

A Swift app (`amux-*.swift`) that shows the dashboard in WebKit windows, tabs and panes, with
native panes, hotkeys, dictation, the recorder and workspaces. It talks to the page through
script message handlers (`amuxPane`, `amuxMenu`, `amuxWindowLabel`, `amuxNotify`, `amuxZoom`,
`amuxRecorder`, `amuxDictation`).

- Build: `AMUX_DESKTOP_NO_INSTALL=1 bash desktop/build-desktop.sh` builds `Amux.app` in the
  checkout without touching the installed app.
- Tests: `desktop/test/*-e2e.py [path/to/Amux.app]` start a second copy of the app with its own
  config (`AMUX_DESKTOP_CONFIG`) and drive it through `amux://test/...` hooks in test mode. A
  test that needs this checkout's dashboard starts a private server with
  `AMUX_DASHBOARD_DIR` (`palette-focus-e2e.py` shows how); otherwise the app talks to this Mac's
  running amux. `amux://test/key?k=f&mods=cmd` presses a key as AppKit routes it, and
  `amux://test/menu?title=Copy` chooses a menu item (`find-copy-e2e.py` uses both).
- Dictation runs on device (`amux-dictation-core.swift`, macOS 26 SpeechAnalyzer) and talks
  to the page through `amuxDictation`. `amux://test/globe?down=1|0` presses and lets go of 🌐
  (`?tap=N` taps it), and `AMUX_DESKTOP_DICTATION_FILE=<audio>` makes a file the microphone in a
  test copy, so `dictation-e2e.py` hears a known take without recording the room.
  A microphone plugged in or unplugged shows a toast saying whether dictation uses it
  (`MicWatch`, `window._dictMicsChanged`); `amux://test/mics?add=|remove=|default=` fakes one
  (`mic-change-e2e.py`).
- Dictation in any app (`amux-dictbar.swift`) has its own section on This Mac: the key you hold
  (fn, Right ⌥ or Right ⌘), a start/stop shortcut checked against macOS's and amux's keys, and
  muting other sound. A take writes what it changes (sound, the Globe key's action, an Electron
  app's AXManualAccessibility) to `<config>-dictation-restore-<bundle id>.json` first, and the next
  launch puts back what a crash left. A test copy changes none of these on the Mac: files stand in
  (`AMUX_DESKTOP_TEST_AUDIO_OUT`, `AMUX_DESKTOP_TEST_FN_USAGE`; `dictbar-keys-e2e.py`).
  At release the bar sends the words, with the target app's context (only the kinds Dictation
  settings allow), to `POST /api/dictation/clean` and pastes the answer within 800 ms
  (`AMUX_DICTATION_CLEAN_BUDGET_MS`), else the words as heard; the final pass and the language
  come from the same settings. A test copy reads `AMUX_DESKTOP_TEST_CONTEXT`, never the owner's
  apps (`dictbar-clean-e2e.py`, which needs a server with that route in `AMUX_E2E_SERVER_BIN`).
  The words are then fitted to the text at the caret (`dictJoin`: space, first capital, full stop;
  read on the Mac, never sent; terminals skipped). The clipboard hands them over on request, so the
  log says whether the app took them (`global_dictation_paste_taken` / `_not_taken`), and the bar
  offers to copy when it did not. "press enter" said last presses Return after that, off by default.
  Command mode: a take begun with ⌃ held over selected text is an instruction for that text; the
  bar sends it and the selection to `POST /api/dictation/command` and pastes the answer over the
  selection, or pastes nothing when the server cannot. A test copy stands in for ⌃ and the
  selection with `amux://test/dictbar?op=command&selection=` (`dictbar-command-e2e.py`).
- **The dictation bar runs on every macOS the app does.** From macOS 26 the Mac hears the take
  (`DictationTake`); below it, or with no on-device recognizer, `RelayTake`
  (`amux-dictation-relay.swift`) records it and the server's words are pasted, only into the app
  it was spoken to. A silent take is never sent, because a speech model invents words for silence.
  Look and states follow Athena: a small capsule at rest, bars while it listens, ✕ and ✓ when
  hands-free, a turning ring while words are on their way. If another app holds 🌐 (Wispr Flow,
  Athena), the bar says so once a day. Test: `desktop/test/dictbar-relay-e2e.py`.
- **One dictation, amux included.** With amux in front the bar still runs the take: the page only
  says which box, worker and context is meant (`amuxDictBar`, `window._dictBarAim`) and types the
  words at its caret (`window._dictBarInsert`; ⌘V when that says `paste`). The words go to the app
  and box in front when the take **ends**. The page's own pill is for browsers and older apps, and
  the Dictation tab's microphone. Test: `dictbar-amux-e2e.py`, page side `e2e/dictation-bar.spec.ts`.
- **The bar also starts recordings** (owner, 2026-12-24: Athena's Dictate and Start Notetaker, "but
  add another"). Under the pointer it opens into Notetaker, Dictate and Record Screen
  (`dictBarButtons`), Dictate in the middle so a quick click on the resting pill never records.
  What each says and does is `DictBarRecording`: one meeting is one recording, so Record Screen
  adds the picture to one that runs, and a recording that began with the screen
  (`screenLedRecording`) stops whole. Test: `dictbar-buttons-e2e.py`, tones and a drawn picture.
- An agent's build is **Amux Dev** (`com.amux.desktop.dev`, no `amux://` handler, never a
  login item), a separate app from the owner's Amux. A test copy (`AMUX_DESKTOP_TEST=1`) is
  quiet: no Dock icon or menu bar, it never comes to the front or posts a notification, and
  its windows are invisible and let clicks through (owner, 2026-11-09: test copies "disrupt my
  experience"). `AMUX_DESKTOP_TEST_VISIBLE=1` shows them, only for a screenshot.
  `test-copy-quiet-e2e.py` proves it. Tests that add a virtual display (`workspace-e2e`,
  `grid-workspace-e2e`, `perf-bench`, `tab-growth`, `memory-guard-e2e`) or record audio still
  reach the owner's screen or devices: ask first.
- An agent's build is **Amux Dev** (`com.amux.desktop.dev`, no `amux://` handler, never a
  login item), a separate app from the owner's Amux. A test copy (`AMUX_DESKTOP_TEST=1`) is
  quiet: no Dock icon or menu bar, it never comes to the front or posts a notification, and
  its windows are invisible and let clicks through (owner, 2026-11-09: test copies "disrupt my
  experience"). `AMUX_DESKTOP_TEST_VISIBLE=1` shows them, only for a screenshot.
  `test-copy-quiet-e2e.py` proves it. Tests that add a virtual display (`workspace-e2e`,
  `grid-workspace-e2e`, `perf-bench`, `tab-growth`, `memory-guard-e2e`) or record audio still
  reach the owner's screen or devices: ask first.
- The menu bar item is the app icon with the needs-you count and the next calendar event
  (`amux-statusmenu.swift`, from `GET /api/cal-events/upcoming`, amux and Google merged): who
  needs you, today's and tomorrow's events (a click joins or opens one), Open amux, New Window/Tab, recording, Computer Use (watch a running sandbox),
  Pins, Workspaces, the server, CPU and memory, Settings, Updates, Quit. A quiet test copy
  keeps it off the menu bar; `amux://test/status-menu?needs=N|calendar=N|title=` drives it and
  `status-menu-e2e.py` proves it.
- Computer use on this Mac (`amux-computer.swift`): the app bundles trycua's cua-driver
  (pinned and checksummed in `build-desktop.sh`) and runs it embedded, with Amux's own
  permissions, when Settings > Computer use is on; it writes `<AMUX_HOME>/cua/endpoint.json`
  for the server (`integrations/computer_mac.rs` holds the per-app gate). A copy removes that
  file only when it names its own driver (a test copy shares `~/.amux`; `computer-endpoint-e2e.py`),
  and a running driver writes it again if it goes missing. ⌘⇧Esc or the menu
  bar's Stop Computer Use ends it. `computer-mac-e2e.py` proves it with reads only.
- While a worker uses this Mac the app shows a live preview and an outline over the driven
  window, and a dot on the menu bar icon (`amux-agentview.swift`, from the server's activity
  feed); both overlays use `sharingType = .none`. ⌥Space opens Quick Ask (Settings can turn it
  off; a quiet test copy never registers it). Settings > Permissions is an on/off switch per
  macOS permission (`amux-permissions.swift`): off is `tccutil reset` for this app's bundle id alone,
  on asks macOS and follows the owner's click in System Settings (`permissions-e2e.py`, on stand-ins).
  Beside those rows, Workers on this Mac lists what macOS granted the bundle workers run from
  (`~/.amux/bin/Amux.app`, named Amux; server `mac_app.rs`, `GET /api/mac-permissions`), measured
  again when the window comes back to the front.
  The first launch of the installed app asks for each one nobody answered, once ever
  (`MacPermissions.setUp`; never in a dev or test copy). Location is macOS's yes together with
  amux's own switch, because `tccutil` cannot reset it.
  `agent-view-e2e.py` proves them; `amux://test/quickask` drives Quick Ask.
- The page's `navigator.geolocation` is `ios/AmuxApp/Sources/GeoBridge.swift`, shared with the
  iPhone app: WebKit in a Mac app refuses every request by itself. `location-e2e.py` proves it on a
  stand-in position.
- Settings is one place, in its own window: amux > Settings… (⌘,), the Dock menu and the menu
  bar item open the Settings window (`SettingsWindowController`, apart from every amux window),
  which loads the server's dashboard as Settings alone (`/?settings_window=1`, app.js
  `_settingsWindowMode`) on its This Mac tab, with the server's tabs beside it (app.js
  `_macSettings*`, bridge `amuxSettings`, `settingsAction` and `macSettingsState` in
  `amux-settings.swift`). It opens on a drawn outline (`SettingsOutline`) until that page is ready,
  never on a second Settings that is then replaced; after 8 s the app's own page shows and stays
  until the next opening. Closed for a minute, it lets its page go (`settings_window_released`).
  `amux://test/settings-shot?name=` photographs what it shows. A link out of it opens in an amux window. A new app setting goes on
  This Mac, never as a second switch in a menu. With no server, or one too old for the mode, the
  window shows the app's own page (`verdict=settings_window_shown source=app reason=`).
  `mac-settings-e2e.py` proves it; `amux://test/settings-action` sends one action and
  `amux://test/js-pane?in=settings` runs script in the window.
- File, the Dock menu and the menu bar item have New Worker > Home Work (one task)… and
  Permanent Worker…, the dashboard's two kinds. Each calls app.js `_handleDeeplink('#new=work|worker')`
  in the window in front: Home > Work with its box focused, or the New worker dialog
  (`verdict=new_worker_opened kind= source=file|dock|status_menu`). `new-worker-menu-e2e.py`
  proves it through `amux://test/new-worker-menus?from=&choose=`.
- Window > Workspaces and Window > Connection, and the same two in the Dock menu, switch the
  saved workspace (`openLayout`) or point the window in front at a saved server (`connect(to:in:)`,
  as the connect page does). Both rebuild as they open; opening Connection probes each server's
  `/health` and greys out one that does not answer, with the reason. Rows come from
  `amux-switchmenu.swift` (`test/switchmenu-test.swift`); each switch logs
  `verdict=workspace_switch|connection_switch source=window_menu|dock|shortcut target=`.
  `switch-menu-e2e.py` proves it through `amux://test/switch-menus?from=dock&choose=`.
- Right-click on a link to this amux server shows Open Link in New Tab, in New Window and in Split
  View at the top of the menu, in place of WebKit's own New Window item (`amux-linkmenu.swift`;
  the page posts the href over `amuxLinkMenu`). A link elsewhere keeps WebKit's menu, since the
  app opens it in the browser (`verdict=link_menu_shown|link_menu_external|link_menu_opened mode=`).
  `link-context-menu-e2e.py` proves it through `amux://test/link-menu?choose=`.
  This is the menu for links inside embedded pages; the dashboard's own links use the next one.
- Right-click in the dashboard shows amux's items as a macOS menu (`amux-pagemenu.swift`). The page
  picks them from what is under the pointer (app.js `_ctxMenuRoute`), posts them over `amuxMenu`
  and runs the one chosen; the app itself does Copy, Open in Default Browser and Paste. A text
  box, a picture, empty space and Shift + right-click keep WebKit's menu
  (`verdict=page_menu_shown|page_menu_chosen|page_menu_external`). `page-context-menu-e2e.py`
  proves it through `amux://test/page-menu?choose=`.
- Settings' zoom row (+, − and Reset) puts every tab of the amux window it belongs to (the one
  Arrange acts on) at the level; other windows follow View > Zoom All Windows, and Reset reaches
  them all (`zoomFromSettings`, `verdict=settings_zoom_window ... n_considered= reached=`).
  `settings-zoom-window-e2e.py` proves it.
- A tab that has not loaded (waiting behind others at launch, or unloaded to free memory) shows the
  name its page had last, from `TabNames` (`<config>-tab-names.json` beside the config, by the link
  the tab reopens), never plain "amux". `verdict=tab_name_from_cache` logs each use;
  `tab-name-cache-e2e.py` proves it.
- TLS: native calls and the app's windows accept a self-signed certificate only from a local
  or private-network host (`isLocalHost`, `answerServerTrust` in `scripts/amux-menubar.swift`);
  every other host needs a certificate the system trusts, never "it is the configured server".
  A refusal logs `verdict=tls_untrusted_refused surface=native|webkit host=`.
  `test/server-trust-test.swift` and `webkit-trust-e2e.py` prove it.
- A test screenshot captures its own window or rectangle, never the whole screen: the owner's
  screen can hold a live call.
- The Bluetooth tab uses this Mac's own radio through `amuxBluetooth`: the app compiles the
  iPhone's `ios/AmuxApp/Sources/BluetoothBridge.swift`, streams devices that are already
  connected without pairing them again, and posts to the server, which appends every reading to
  `~/.amux/bluetooth/live.jsonl`. macOS asks for Bluetooth the first time the tab is opened.
  `bluetooth-e2e.py` proves it with a simulated device, and `--real "<name>"` with a real one.
- The page side of a feature lives in `crates/amux-dashboard`; the app side is opt-in behind
  the bridge, so an older app keeps the old behaviour.
