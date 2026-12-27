import Cocoa
import WebKit
import Carbon.HIToolbox
import UserNotifications
import AVFoundation
import PDFKit

// The native macOS app: dashboard windows and tabs on the system WebKit (no
// bundled browser), pinned notes as floating panels, the menu bar readout, a
// Dock badge and notifications for "needs you", a global hotkey and amux://
// links, all in ONE process. The pinned overlay (scripts/pinned-overlay.swift)
// and the menu bar item (scripts/amux-menubar.swift) are compiled into this
// binary with -D AMUX_APP; their standalone builds are unchanged.

// ── Persistent config ──
let configURL: URL = {
    // A second copy (tests, a second server) can keep its own state.
    if let p = ProcessInfo.processInfo.environment["AMUX_DESKTOP_CONFIG"], !p.isEmpty {
        return URL(fileURLWithPath: p)
    }
    let dir = FileManager.default.homeDirectoryForCurrentUser
        .appendingPathComponent(".amux")
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    return dir.appendingPathComponent("desktop-config.json")
}()

struct Connection: Codable {
    var name: String
    var url: String
}

/// Which server a page is on, as a color for its tab (owner, 2026-10-25: "put
/// a color code based on the location/connection (so if its localhost/desktop
/// vs sandbox, etc.) in the tabs"). This Mac is green, and every other server has
/// a color of its own (amux-tabcolors.swift), saved so it never changes between
/// launches. 2026-10-31: every *.amux.io server was blue, so sandbox and
/// mixpeek-dev tabs looked the same.
struct ConnectionBadge {
    let color: NSColor
    let name: String
    let host: String

    private static var cache: [String: ConnectionBadge] = [:]
    private static let tabColorsKey = "amux.tabColors"
    /// tabColorNames' colors, in the same order.
    private static let tabNSColors: [NSColor] = [.systemBlue, .systemOrange, .systemPurple, .systemPink, .systemTeal,
                                                 .systemYellow, .systemIndigo, .systemRed, .systemBrown, .systemMint, .systemCyan]

    static func of(_ url: URL?) -> ConnectionBadge? {
        guard let url = url, let host = url.host, url.scheme == "https" || url.scheme == "http" else { return nil }
        let key = host + ":" + String(url.port ?? 0)
        if let hit = cache[key] { return hit }
        let named = loadConfig().connections.first { c in
            URL(string: c.url).map { $0.host == host && ($0.port ?? 0) == (url.port ?? 0) } ?? false
        }?.name
        let local = ["localhost", "127.0.0.1", "::1"].contains(host) || host.hasSuffix(".local")
            || host == ProcessInfo.processInfo.hostName
        let color: NSColor
        if local {
            color = .systemGreen
        } else {
            let saved = (UserDefaults.standard.dictionary(forKey: tabColorsKey) as? [String: Int]) ?? [:]
            let pick = tabColorIndex(for: key, assigned: saved)
            if pick.assigned != saved { UserDefaults.standard.set(pick.assigned, forKey: tabColorsKey) }
            color = tabNSColors[pick.index]
            dlog("verdict=tab_color server=\(key) color=\(tabColorNames[pick.index]) servers_colored=\(pick.assigned.count)")
        }
        let badge = ConnectionBadge(color: color, name: named ?? (local ? "This Mac" : host), host: host)
        cache[key] = badge
        return badge
    }

    /// The dot a tab shows beside its title.
    func dot() -> NSView {
        let v = NSView(frame: NSRect(x: 0, y: 0, width: 8, height: 8))
        v.wantsLayer = true
        v.layer?.cornerRadius = 4
        v.layer?.backgroundColor = color.cgColor
        v.toolTip = "Connected to \(name) (\(host))"
        v.identifier = NSUserInterfaceItemIdentifier("amux-connection-" + host)
        v.translatesAutoresizingMaskIntoConstraints = false
        NSLayoutConstraint.activate([v.widthAnchor.constraint(equalToConstant: 8), v.heightAnchor.constraint(equalToConstant: 8)])
        return v
    }
}

struct SavedWindow: Codable {
    var url: String
    var frame: String
    var tabGroup: Int?
    // Added 2026-10-21 (amux-workspace.swift); optional so older files decode.
    var selected: Bool?        // the visible tab of its group
    var display: String?       // the monitor's UUID
    var displayName: String?
    var rel: String?           // frame as fractions of that display's usable area
    var space: String?         // the macOS Desktop's Space UUID
    var spaceIndex: Int?       // its number on that display (Desktop 1, 2, ...)
    var allDesktops: Bool?
    var minimized: Bool?
    var fullscreen: Bool?
    // The tab's name when it was saved ("mixpeek-general", "Board"), shown in
    // Workspaces and on the tab until its page loads.
    var title: String?
    // Added 2026-10-23 (amux-panes.swift): the window split into panes.
    var grid: SavedGrid?
    // Added 2026-10-25: a name the owner gave the tab (right-click > Rename Tab).
    var name: String?
}

struct Config: Codable {
    var connections: [Connection]
    var lastUrl: String
    // Added 2026-10-19; optional so older desktop-config.json files still decode.
    var windows: [SavedWindow]?
    var menuBar: Bool?
    // Computer use on this Mac (amux-computer.swift), off until the owner turns it on.
    var computerUse: Bool?
    // This Mac can be opened from the owner's other devices (amux-screens.swift), off until turned on.
    var screens: Bool?
    // ⌥Space opens Quick Ask (amux-agentview.swift); on unless turned off.
    var quickAsk: Bool?
    var notifications: Bool?
    // Pages may use this Mac's location; on unless turned off (amux-permissions.swift).
    var location: Bool?
    // Permissions the first launch already asked for (MacPermissions.setUp).
    var permissionsAsked: [String]?
    var dockBadge: Bool?
    var layouts: [Layout]?
    // "last" (default), "new", or "layout:<name>"
    var launch: String?
    var snapToGrid: Bool?
    // Added 2026-10-29: where Split puts the new pane: "right" (unset), "below",
    // or "longer" (along the pane's longer side).
    var splitDirection: String?
    var openAtLogin: Bool?
    // The workspace open now; switching away saves where you left it.
    var activeWorkspace: String?
    // Added 2026-10-28: workspace changes made here that the server has not
    // confirmed yet, in order. Each sync replays them on the server's list.
    var workspacesPending: [WorkspaceOp]?
    // Set once a sync has reached the server; until then this Mac's own
    // workspaces are merged into the server's list rather than replaced by it.
    var workspacesSyncedOnce: Bool?
    // false while the app runs; still false at launch means it did not quit cleanly.
    var cleanExit: Bool?
    // View > Zoom All Windows (2026-10-28). Unset means on.
    var zoomAllWindows: Bool?
    /// Settings > This Mac > Memory and storage, by AMUX_DESKTOP_* name (appLimit).
    var limits: [String: Double]?
    // Workspaces > Freeze Workspace (2026-11-03): the workspaces whose tabs,
    // names and workers are locked, by name; "" is the unsaved one open when no
    // workspace is (amux-workspace.swift).
    var frozenWorkspaces: [String]?
}

/// One line in the app's log: NSLog, which reaches the file below too.
func dlog(_ s: String) { NSLog("amux-desktop: %@", s) }

/// The last name each page had, by the link its tab reopens (owner,
/// 2026-11-28: a tab behind others read "amux" until it was opened). A tab
/// waiting to load, or unloaded to free memory, has no page to name it, and
/// one saved while still unnamed came back unnamed on every launch. Kept
/// beside the config, so a test copy has its own.
enum TabNames {
    static let file = configURL.deletingLastPathComponent()
        .appendingPathComponent(configURL.deletingPathExtension().lastPathComponent + "-tab-names.json")
    private struct Entry: Codable { var name: String; var at: Double }
    private static var entries: [String: Entry] =
        (try? JSONDecoder().decode([String: Entry].self, from: Data(contentsOf: file))) ?? [:]
    private static var saveQueued = false

    static func name(for link: String?) -> String? {
        guard let k = link, !k.isEmpty else { return nil }
        return entries[k]?.name
    }

    static func remember(_ name: String, for link: String?) {
        let n = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let k = link, !k.isEmpty, !n.isEmpty, n != "amux", entries[k]?.name != n else { return }
        entries[k] = Entry(name: n, at: Date().timeIntervalSince1970)
        // The newest 500 pages; a tab not seen since then names itself when it loads.
        if entries.count > 500 {
            for (key, _) in entries.sorted(by: { $0.value.at < $1.value.at }).prefix(entries.count - 500) { entries[key] = nil }
        }
        guard !saveQueued else { return }
        saveQueued = true
        DispatchQueue.main.asyncAfter(deadline: .now() + 2) {
            saveQueued = false
            do {
                try JSONEncoder().encode(entries).write(to: file, options: .atomic)
            } catch {
                dlog("verdict=tab_names_save_failed error=\(error.localizedDescription)")
            }
        }
    }
}

/// Launched from Finder the app's stderr is /dev/null, and its NSLog lines did
/// not reach the unified log either: a whole session (2026-10-22) left no
/// amux-desktop line anywhere, so a drag that failed could not say where. Under
/// Finder they now go to ~/.amux/logs/desktop-app.log (kept under 5 MB, one
/// previous file). A terminal or a test harness keeps its own stderr.
func routeStderrToLogFile() {
    var st = stat(), nul = stat()
    guard fstat(2, &st) == 0, stat("/dev/null", &nul) == 0,
          (st.st_mode & S_IFMT) == S_IFCHR, st.st_rdev == nul.st_rdev else { return }
    let dir = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".amux/logs")
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    let path = dir.appendingPathComponent("desktop-app.log").path
    if let size = (try? FileManager.default.attributesOfItem(atPath: path))?[.size] as? Int, size > 5 << 20 {
        try? FileManager.default.removeItem(atPath: path + ".1")
        try? FileManager.default.moveItem(atPath: path, toPath: path + ".1")
    }
    if freopen(path, "a", stderr) != nil { setvbuf(stderr, nil, _IOLBF, 0) }
    dlog("verdict=log_routed path=\(path)")
}

func loadConfig() -> Config {
    guard let data = try? Data(contentsOf: configURL),
          let config = try? JSONDecoder().decode(Config.self, from: data) else {
        return Config(connections: [
            Connection(name: "localhost", url: "https://localhost:8824")
        ], lastUrl: "https://localhost:8824")
    }
    return config
}

func saveConfig(_ config: Config) {
    let enc = JSONEncoder()
    enc.outputFormatting = [.prettyPrinted, .sortedKeys]
    if let data = try? enc.encode(config) {
        try? data.write(to: configURL, options: .atomic)
    }
}

/// `url` with its scheme and host lowercased; the path keeps its case.
func lowercasedHost(_ url: String) -> String {
    guard var c = URLComponents(string: url) else { return url }
    c.scheme = c.scheme?.lowercased()
    c.host = c.host?.lowercased()
    return c.string ?? url
}

func normalized(_ url: String) -> String {
    url.replacingOccurrences(of: "/+$", with: "", options: .regularExpression)
}

// isLocalHost(_:) and the native calls' ServerTrustDelegate live in
// scripts/amux-menubar.swift, which both this app and the menu bar compile.


// ── Connect page HTML ──
/// The one-line installer the site shows (site/install.sh).
let installCommand = "curl -fsSL https://amux.io/install.sh | bash"

/// `waitingFor`: the server a window could not open. The page then says so and how to get
/// one; the window opens it by itself once it answers (`waitForServer`).
func connectPageHTML(_ config: Config, waitingFor: URL? = nil) -> String {
    let local = waitingFor?.host.map(isLocalHost) ?? true
    let status = waitingFor == nil ? "" : """
      <div class="status" id="status"><span class="dot"></span>
        <span>\(local ? "No amux server is running on this Mac yet." : "\(waitingFor?.host ?? "The server") is not answering.")
        This window opens it as soon as it answers.</span></div>
    """
    let connsJson = (try? JSONEncoder().encode(config.connections))
        .flatMap { String(data: $0, encoding: .utf8) } ?? "[]"
    return """
    <!DOCTYPE html>
    <html>
    <head>
    <meta charset="utf-8">
    <style>
      * { box-sizing: border-box; margin: 0; padding: 0; }
      body {
        font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", sans-serif;
        background: #2a2d32; color: #dfe3ec;
        display: flex; align-items: center; justify-content: center;
        min-height: 100vh;
      }
      .container { width: 420px; max-width: calc(100vw - 32px); }
      h1 { font-size: 1.6rem; font-weight: 700; margin-bottom: 6px; letter-spacing: -0.02em; }
      .subtitle { color: #a9acb2; font-size: 0.85rem; margin-bottom: 28px; }
      .input-row { display: flex; gap: 8px; margin-bottom: 20px; }
      input[type="url"] {
        flex: 1; padding: 10px 14px; border-radius: 8px;
        border: 1px solid #43464c; background: #2f3237; color: #dfe3ec;
        font-size: 0.9rem; outline: none;
      }
      input[type="url"]:focus { border-color: #436ee5; }
      .status { display: flex; gap: 10px; align-items: baseline; font-size: 0.85rem; line-height: 1.45;
        background: #2f3237; border: 1px solid #43464c; border-radius: 8px; padding: 10px 12px; margin-bottom: 16px; }
      .dot { flex: none; width: 8px; height: 8px; border-radius: 50%; background: #f5a524; }
      .get { font-size: 0.85rem; line-height: 1.5; color: #a9acb2; margin-bottom: 20px; }
      .get b { color: #dfe3ec; font-weight: 600; }
      .get a { color: #8fb0ff; }
      .cmd { display: flex; gap: 8px; align-items: center; margin: 8px 0; padding: 6px 6px 6px 12px;
        background: #1f2226; border: 1px solid #43464c; border-radius: 8px; }
      .cmd code { flex: 1; min-width: 0; overflow-x: auto; white-space: nowrap; color: #dfe3ec;
        font: 0.75rem ui-monospace, Menlo, monospace; user-select: all; -webkit-user-select: all; }
      .cmd .btn { padding: 6px 12px; font-size: 0.8rem; }
      .btn {
        padding: 10px 20px; border-radius: 8px; border: none;
        background: #436ee5; color: #ffffff; font-size: 0.9rem; font-weight: 600; cursor: pointer;
      }
      .btn:hover { background: #547ce8; }
      .divider { height: 1px; background: #43464c; margin: 4px 0 16px; }
      .label { font-size: 0.75rem; color: #a9acb2; text-transform: uppercase; letter-spacing: 0.04em; margin-bottom: 10px; }
      .conn-item {
        display: flex; align-items: center; gap: 10px; padding: 10px 12px;
        border-radius: 8px; cursor: pointer; border: 1px solid transparent;
      }
      .conn-item:hover { background: #2f3237; border-color: #43464c; }
      .conn-info { flex: 1; min-width: 0; }
      .conn-name { font-size: 0.9rem; font-weight: 600; }
      .conn-url { font-size: 0.78rem; color: #a9acb2; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
      .conn-last { font-size: 0.7rem; color: #21c45d; }
      .conn-remove { background: none; border: none; color: #a9acb2; cursor: pointer; font-size: 0.85rem; padding: 4px; }
      .conn-remove:hover { color: #ef4343; }
      .empty { color: #a9acb2; font-size: 0.85rem; }
    </style>
    </head>
    <body>
    <div class="container">
      <h1>amux</h1>
      <div class="subtitle">Connect to an amux server</div>
      \(status)
      <div class="input-row">
        <input type="url" id="url" placeholder="https://localhost:8824"
          autocapitalize="off" autocorrect="off" autocomplete="off" spellcheck="false"
          value="\(config.lastUrl)" autofocus
          onkeydown="if(event.key==='Enter')doConnect()">
        <button class="btn" onclick="doConnect()">Connect</button>
      </div>
      <div class="get">
        <b>No server yet?</b> Paste this in Terminal to run amux on this Mac:
        <div class="cmd"><code>\(installCommand)</code><button class="btn" onclick="copyInstall(this)">Copy</button></div>
        Or let <a href="https://amux.io/start/">amux Cloud</a> run it for you, then enter its address above.
      </div>
      <div class="divider"></div>
      <div class="label">Recent connections</div>
      <div id="list"></div>
    </div>
    <script>
      const conns = \(connsJson);
      const lastUrl = "\(config.lastUrl)";
      function render() {
        const el = document.getElementById('list');
        if (!conns.length) { el.innerHTML = '<div class="empty">No saved connections</div>'; return; }
        el.innerHTML = conns.map((c, i) => {
          const isLast = c.url.replace(/\\/+$/, '') === lastUrl.replace(/\\/+$/, '');
          return '<div class="conn-item" onclick="go(\\'' + c.url + '\\')">' +
            '<div class="conn-info"><div class="conn-name">' + esc(c.name) + '</div>' +
            '<div class="conn-url">' + esc(c.url) + '</div></div>' +
            (isLast ? '<span class="conn-last">last used</span>' : '') +
            '<button class="conn-remove" onclick="event.stopPropagation();rm(' + i + ')" title="Remove">&#x2715;</button></div>';
        }).join('');
      }
      function esc(s) { return s.replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;').replace(/'/g,'&#39;'); }
      function doConnect() {
        let url = document.getElementById('url').value.trim();
        if (!url) url = 'https://localhost:8824';
        if (!/^https?:\\/\\//.test(url)) url = 'https://' + url;
        go(url);
      }
      function go(url) { window.location = 'amux-connect://' + btoa(url); }
      // This page has no web origin, so the app does the copying.
      function copyInstall(b) {
        window.location = 'amux-copy-install://1';
        b.textContent = 'Copied'; setTimeout(() => { b.textContent = 'Copy'; }, 1500);
      }
      function rm(i) {
        conns.splice(i, 1);
        window.location = 'amux-remove://' + i;
        render();
      }
      render();
    </script>
    </body>
    </html>
    """
}

// What the dashboard is showing, as a deep link another window (or the next
// launch) can open: the open worker and its tab (#peek=x&tab=chat), an open
// card (#issue=), an open file or folder (#path=), a worker's browser
// (#browser=), or the current tab (#view=). Every form is one the dashboard's
// own deep-link router (_handleDeeplink) already opens.
let viewHashBody = """
  try {
    const peek = document.getElementById('peek-overlay');
    if (peek && peek.classList.contains('active') && typeof peekSession !== 'undefined' && peekSession) {
      let t = '';
      try { if (typeof _peekTab !== 'undefined' && _peekTab) t = '&tab=' + encodeURIComponent(_peekTab); } catch (e) {}
      return '#peek=' + encodeURIComponent(peekSession) + t;
    }
    const bd = document.getElementById('board-detail-overlay');
    if (bd && bd.classList.contains('active') && typeof boardDetailId !== 'undefined' && boardDetailId)
      return '#issue=' + encodeURIComponent(boardDetailId);
    // An open file is saved by its real path: the title can read as a
    // markdown heading, "name (new)" or "name • cached 3m".
    const fo = document.getElementById('file-overlay');
    if (fo && fo.classList.contains('active')) {
      let p = '';
      try { if (typeof _fileData !== 'undefined' && _fileData && !_fileData._isNew && _fileData.path) p = _fileData.path; } catch (e) {}
      p = p || fo.dataset.path || '';
      if (p.startsWith('/')) return '#path=' + encodeURIComponent(p);
    }
    if (typeof activeView !== 'undefined' && activeView) {
      try { if (activeView === 'files' && _filesPath && _filesPath !== '/') return '#path=' + encodeURIComponent(_filesPath); } catch (e) {}
      try { if (activeView === 'browser' && _bwSession) return '#browser=' + encodeURIComponent(_bwSession); } catch (e) {}
      // A hidden tab's drawing waits in pendingOpen until the editor mounts.
      try { if (activeView === 'draw') { const d = _drawS(), dp = (d && (d.path || d.pendingOpen)) || ''; if (dp.startsWith('/')) return '#path=' + encodeURIComponent(dp); } } catch (e) {}
      return '#view=' + encodeURIComponent(activeView);
    }
  } catch (e) {}
  return '';
"""
let currentViewJS = "(() => {\n" + viewHashBody + "\n})()"

// Names the window after what it is showing, so the Window menu and the
// Dock's right-click list read "mixpeek-general" or "Board" rather than a
// column of identical "amux" entries. Posts only when the label changes.
let windowLabelJS = """
(() => {
  let last = null;
  // A file shown is named by its file (owner, 2026-10-29: "files should have
  // a name based on the file thats open"), a folder in Files by its folder.
  const base = p => String(p || '').replace(/[/]+$/, '').split('/').pop() || '';
  const label = () => {
    try {
      const fo = document.getElementById('file-overlay');
      if (fo && fo.classList.contains('active')) {
        let p = '';
        try { if (typeof _fileData !== 'undefined' && _fileData && _fileData.path) p = _fileData.path; } catch (e) {}
        const n = base(p || fo.dataset.path);
        if (n) return n;
      }
      const peek = document.getElementById('peek-overlay');
      if (peek && peek.classList.contains('active') && typeof peekSession !== 'undefined' && peekSession) return peekSession;
      if (typeof activeView !== 'undefined' && activeView) {
        try { if (activeView === 'files' && _filesPath && _filesPath !== '/') return base(_filesPath); } catch (e) {}
        try { if (activeView === 'draw') { const d = _drawS(), dp = (d && (d.path || d.pendingOpen)) || ''; if (dp.startsWith('/')) return base(dp); } } catch (e) {}
        const tab = document.getElementById('tab-' + activeView);
        const t = tab ? tab.textContent.replace(/[^\\p{L}\\p{N} &'-]/gu, ' ').replace(/\\s+/g, ' ').trim() : '';
        return t || activeView;
      }
    } catch (e) {}
    return '';
  };
  const view = () => {
""" + viewHashBody + """
  };
  let lastView = null;
  const tick = () => {
    const l = label(), v = view();
    if (l !== last || v !== lastView) {
      last = l; lastView = v;
      window.webkit.messageHandlers.amuxWindowLabel.postMessage({label: l, view: v});
    }
  };
  setInterval(tick, 1000);
  document.addEventListener('click', () => setTimeout(tick, 50), true);
  window.addEventListener('hashchange', tick);
})();
"""

/// A script message handler holds its target strongly; this breaks the cycle
/// between the web view's content controller and its window controller.
class WeakScriptHandler: NSObject, WKScriptMessageHandler {
    weak var target: WKScriptMessageHandler?
    init(_ target: WKScriptMessageHandler) { self.target = target }
    func userContentController(_ c: WKUserContentController, didReceive message: WKScriptMessage) {
        target?.userContentController(c, didReceive: message)
    }
}

// ── A dashboard window ──
class DashboardWindowController: NSWindowController, NSWindowDelegate, WKNavigationDelegate, WKUIDelegate, WKDownloadDelegate, WKScriptMessageHandler {
    var pageLabel = ""
    // What the page shows, posted by windowLabelJS; saved with the window.
    var viewHash = ""
    /// When this page was last on screen (the memory guard reloads only pages
    /// that have been out of sight a while).
    var lastShown = Date()
    var lastMemoryReload = Date.distantPast
    /// The footprint the guard reloaded this page at; 0 once the result is logged.
    var memoryReloadFromMB = 0
    /// The limit the last memory reload was measured against (hidden or shown).
    var memoryReloadLimitMB = 0
    /// When the guard last logged that it left an over-limit shown page alone for typing.
    var memoryInUseLogged = Date.distantPast
    // The last amux page this window showed, kept while it shows the connect page.
    var lastServerURL: URL?

    /// The amux server this tab is on (scheme, host and port): the page it shows,
    /// or the last one it showed while it sits on the connect page.
    var serverOrigin: URL? {
        let page = webView.url.flatMap { ($0.scheme == "https" || $0.scheme == "http") ? $0 : nil } ?? lastServerURL
        guard let u = page, let scheme = u.scheme, let host = u.host else { return nil }
        let h = host.contains(":") ? "[\(host)]" : host
        return URL(string: "\(scheme)://\(h)" + (u.port.map { ":\($0)" } ?? ""))
    }
    /// A restored tab that is not showing waits to load (launch speed, 2026-10-25):
    /// the shown tabs load first, then these one at a time, or at once when picked.
    var deferredURL: URL?
    /// The page was unloaded to free memory after a long time out of sight
    /// (AppDelegate.discardHiddenTabs); it comes back when it is shown, never
    /// from the background queue.
    var discarded = false
    var discardedAt = Date.distantPast

    func loadDeferred(_ why: String) {
        guard let u = deferredURL else { return }
        deferredURL = nil
        if discarded {
            discarded = false
            dlog("verdict=discarded_tab_restored why=\(why) away_s=\(Int(-discardedAt.timeIntervalSinceNow)) url=\(u.fragment ?? "")")
        } else {
            dlog("verdict=deferred_tab_loaded why=\(why) url=\(u.fragment ?? "")")
        }
        load(u)
    }

    func windowDidBecomeKey(_ notification: Notification) { loadDeferred("selected") }
    // Where you last put it (amux-workspace.swift).
    var home: SavedWindow?
    var lastSpace: Spaces.Info?
    var normalFrame: NSRect?
    // amux-panes.swift: the panes this window shows, or the window whose grid
    // this controller's page is a pane of (its own window is hidden then).
    var grid: PaneGrid?
    weak var paneHost: DashboardWindowController?
    let webView: WKWebView
    var titleObservation: NSKeyValueObservation?
    var themeObservation: NSKeyValueObservation?
    weak var app: AppDelegate?

    init(app: AppDelegate, frame: NSRect?, configuration: WKWebViewConfiguration? = nil) {
        self.app = app
        let cfg: WKWebViewConfiguration
        if let configuration = configuration {
            cfg = configuration
        } else {
            cfg = WKWebViewConfiguration()
            // Every window shares the default data store (and, since macOS 12,
            // one web content process pool), so you sign in once.
            cfg.websiteDataStore = .default()
            cfg.preferences.setValue(true, forKey: "developerExtrasEnabled")
            cfg.mediaTypesRequiringUserActionForPlayback = []
            // The word suggestions macOS shows as you type (owner, 2026-11-07:
            // "add spellcheck/autocorrect/ suggestions into the inputs").
            if #available(macOS 14.0, *) { cfg.allowsInlinePredictions = true }
        }
        // A configuration handed over by window.open already carries the
        // script from the window that opened it.
        if !cfg.userContentController.userScripts.contains(where: { $0.source == windowLabelJS }) {
            cfg.userContentController.addUserScript(WKUserScript(source: windowLabelJS, injectionTime: .atDocumentEnd, forMainFrameOnly: true))
        }
        // WebKit's own user agent with the app's name after it. A custom agent of
        // only "Amux-Desktop/2.0" hid that this is WebKit, so the dashboard took
        // its CSS-zoom path, and at 110% the spreadsheet editor selected the
        // wrong cell (2026-10-26; the page's zoom-mode beacon read apple_webkit:false).
        cfg.applicationNameForUserAgent = "Amux-Desktop/2.0"
        // Right-click on an amux link opens it in a tab, window or split (amux-linkmenu.swift).
        LinkMenuHandler.install(cfg)
        // The page's location requests (GeoBridge.swift, shared with the iPhone app).
        GeoBridge.shared.install(cfg)
        let linkWeb = LinkMenuWebView(frame: .zero, configuration: cfg)
        webView = linkWeb
        QuietTestCopy.keepRendering(webView)
        webView.allowsMagnification = true
        webView.allowsBackForwardNavigationGestures = true

        let window = AmuxWindow(
            contentRect: frame ?? DashboardWindowController.defaultFrame(),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        // A saved frame is the whole window. As a content rect it gained a
        // title bar's height (32 pt) on every launch.
        if let frame = frame { window.setFrame(frame, display: false) }
        window.title = "amux"
        window.backgroundColor = NSColor(red: 33/255, green: 33/255, blue: 33/255, alpha: 1)   // amux graphite #212121
        window.minSize = NSSize(width: 480, height: 400)
        window.tabbingIdentifier = "amux"
        // The title bar takes the dashboard's own colour: the page sets
        // <meta name="theme-color"> to match its light or dark mode.
        window.titlebarAppearsTransparent = true
        window.isReleasedWhenClosed = false
        // amux saves and restores its own windows (with their Desktops);
        // AppKit's restoration would open a second, blank set.
        window.isRestorable = false
        window.collectionBehavior.insert(.fullScreenPrimary)
        window.contentView = webView
        super.init(window: window)
        window.delegate = self
        linkWeb.owner = self
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxWindowLabel")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxWindowLabel")
        // The page's Split button (app.js _nativeSplit): this page again in a
        // new pane on the right half.
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxPane")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxPane")
        // The Record tab drives the native recorder (amux-recorder.swift).
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxRecorder")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxRecorder")
        // Messages notifications (app.js _cvMaybeNotify): native, so they show
        // when the window is hidden and click through to the conversation.
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxNotify")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxNotify")
        // The page's device switch (app.js _notifToggleNative): reads and sets
        // the app's own, so the dashboard, the menu and Settings agree.
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxFind")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxFind")
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxNotifyPrefs")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxNotifyPrefs")
        // A zoom from the page (app.js _zoomShare): every other page follows it.
        // amuxZoomAll is a reset, which reaches every page even with Zoom All Windows off.
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxZoom")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxZoom")
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxZoomAll")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxZoomAll")
        // Print from the file viewer (app.js _filePrint): WebKit here ignores
        // window.print(), so the page sends the file's bytes or its HTML.
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxPrint")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxPrint")
        // Dictation on device (amux-dictation.swift, app.js _dictNativeStart).
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxDictation")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxDictation")
        // Dictation runs on the bar in amux too (amux-dictbar.swift pageMessage).
        // Offered only where the bar runs, so the page keeps its own otherwise.
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxDictBar")
        if GlobalDictation.shared.available { cfg.userContentController.add(WeakScriptHandler(self), name: "amuxDictBar") }
        // The Bluetooth tab (BluetoothBridge.swift, shared with the iPhone app).
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxBluetooth")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxBluetooth")
        // Settings > This Mac (app.js _macSettings*, amux-settings.swift settingsAction).
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxSettings")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxSettings")
        // Open a file in a native Mac app (file opener routing, api/file_openers.rs).
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxFileOpen")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxFileOpen")
        // The page's right-click menu, as a macOS menu (amux-pagemenu.swift, app.js _ctxMenuShow).
        cfg.userContentController.removeScriptMessageHandler(forName: "amuxMenu")
        cfg.userContentController.add(WeakScriptHandler(self), name: "amuxMenu")
        webView.navigationDelegate = self
        webView.uiDelegate = self
        themeObservation = webView.observe(\.themeColor, options: [.initial, .new]) { [weak self] wv, _ in
            self?.applyTheme(wv.themeColor)
        }
        titleObservation = webView.observe(\.title, options: [.new]) { [weak self] wv, _ in
            self?.updateTitle()
        }
    }

    required init?(coder: NSCoder) { fatalError("not used") }

    func userContentController(_ c: WKUserContentController, didReceive message: WKScriptMessage) {
        // A window opened by window.open is handed its opener's configuration,
        // so both share ONE content controller, and each init re-points its
        // handlers at the newest window. A message from the older page then
        // arrived here as `self`, and its answers (dictation's started, levels,
        // done) went to the wrong page while its pill recorded forever (AF-1783).
        // Answer as the page that actually sent it.
        if let wv = message.webView, wv !== webView {
            if let owner = app?.controllers.first(where: { $0.webView === wv }) {
                dlog("verdict=script_message_rerouted name=\(message.name) to=\(owner.viewHash) via=\(viewHash)")
                owner.userContentController(c, didReceive: message)
                return
            }
            dlog("verdict=script_message_sender_unknown name=\(message.name) via=\(viewHash)")
        }
        if message.name == "amuxPrint" {
            if webView.url.map({ app?.isServerURL($0) ?? false }) ?? false, let d = message.body as? [String: Any], let w = window {
                FilePrint.run(d, in: w)
            }
            return
        }
        if message.name == "amuxMenu" {
            guard let d = message.body as? [String: Any], let token = d["token"] as? String else { return }
            // The dashboard, or the dashboard inside itself (Home shows a worker in a frame).
            let o = message.frameInfo.securityOrigin, u = webView.url
            let sameOrigin = o.protocol == u?.scheme && o.host == u?.host && (o.port == 0 ? nil : o.port) == u?.port
            let own = (message.frameInfo.isMainFrame || sameOrigin) && (u.map({ app?.isSavedServer($0) ?? false }) ?? false)
            if !own { dlog("verdict=page_menu_refused host=\(o.host) main=\(message.frameInfo.isMainFrame ? 1 : 0)") }
            PageMenu.shared.show(own ? d["items"] as? [[String: Any]] ?? [] : [], token: token, in: webView, frame: message.frameInfo)
            return
        }
        if message.name == "amuxDictation" {
            guard let d = message.body as? [String: Any] else { return }
            if webView.url.map({ app?.isSavedServer($0) ?? false }) ?? false {
                NativeDictation.shared.message(d, from: self)
            } else {
                // Said, never dropped: a page that hears nothing shows a recording with nothing behind it.
                dlog("verdict=dictation_page_not_saved_server host=\(webView.url?.host ?? "-")")
                let take = (d["take"] as? String ?? "").filter { $0.isLetter || $0.isNumber || $0 == "-" || $0 == "_" }
                webView.evaluateJavaScript("typeof window._dictNativeEvent === 'function' && window._dictNativeEvent({type:'unavailable', take:'\(take)', why:'this address is not one of the servers saved in the Mac app'})", completionHandler: nil)
            }
            return
        }
        if message.name == "amuxDictBar" {
            if webView.url.map({ app?.isServerURL($0) ?? false }) ?? false, let d = message.body as? [String: Any] {
                GlobalDictation.shared.pageMessage(d, from: self)
            }
            return
        }
        if message.name == "amuxBluetooth" {
            if webView.url.map({ app?.isServerURL($0) ?? false }) ?? false, let d = message.body as? [String: Any] {
                BluetoothBridge.shared.handle(d, from: webView)
            }
            return
        }
        if message.name == "amuxFileOpen" {
            if webView.url.map({ app?.isServerURL($0) ?? false }) ?? false, let d = message.body as? [String: Any],
               let path = d["path"] as? String, !path.isEmpty {
                let fileURL = URL(fileURLWithPath: path)
                if let bundleId = d["bundleId"] as? String, !bundleId.isEmpty,
                   let appURL = NSWorkspace.shared.urlForApplication(withBundleIdentifier: bundleId) {
                    NSWorkspace.shared.open([fileURL], withApplicationAt: appURL, configuration: NSWorkspace.OpenConfiguration())
                } else {
                    NSWorkspace.shared.open(fileURL)
                }
            }
            return
        }
        if message.name == "amuxSettings" {
            // Only a page on this tab's own server reads or changes this Mac's settings.
            guard webView.url.map({ app?.isServerURL($0) ?? false }) ?? false, let app = app,
                  let d = message.body as? [String: Any] else { return }
            if (d["action"] as? String) == "state" { app.tellMacSettings(webView) } else { app.settingsAction(d) }
            return
        }
        if message.name == "amuxZoom" || message.name == "amuxZoomAll" {
            if let n = message.body as? NSNumber { app?.zoomOthers(from: self, level: n.intValue, all: message.name == "amuxZoomAll") }
            return
        }
        // ⌃F outside a text box (app.js _hkFindKey): this page's find bar.
        if message.name == "amuxFind" {
            if webView.url.map({ app?.isServerURL($0) ?? false }) ?? false { showFind() }
            return
        }
        if message.name == "amuxNotifyPrefs" {
            guard webView.url.map({ app?.isServerURL($0) ?? false }) ?? false, let app = app,
                  let d = message.body as? [String: Any] else { return }
            if (d["op"] as? String) == "set", let on = d["on"] as? Bool {
                app.setNotifications(on, source: "page")
            } else {
                app.tellNotifications(webView)
            }
            return
        }
        if message.name == "amuxNotify" {
            if webView.url.map({ app?.isServerURL($0) ?? false }) ?? false, let d = message.body as? [String: Any] {
                app?.notifyMessage(d)
            }
            return
        }
        if message.name == "amuxRecorder" {
            // Only a page on this tab's own server drives the recorder.
            if webView.url.map({ app?.isServerURL($0) ?? false }) ?? false {
                app?.recorderMessage(message.body as? [String: Any] ?? [:], from: self)
            }
            return
        }
        if message.name == "amuxPane" {
            let d = message.body as? [String: Any]
            // ⌘K on a place already open in another tab or pane: that one
            // comes forward instead of this page opening it again (owner,
            // 2026-10-29, MSG-100765). The page waits for the answer.
            if (d?["op"] as? String) == "focus", let hash = d?["hash"] as? String, let token = d?["token"] as? String {
                let found = app?.focusOpenPage(hash: hash, asker: self) ?? false
                let t = token.filter { $0.isLetter || $0.isNumber }
                webView.evaluateJavaScript("typeof _cmdkFocusAck === 'function' && _cmdkFocusAck('\(t)', \(found))", completionHandler: nil)
                return
            }
            if (d?["op"] as? String) == "bringToFront" {
                // A page in a split pane keeps its own window, ordered out and
                // empty; ordering that one front showed a blank new window
                // after every ⌘K pick made from a pane (owner, 2026-12-27).
                // The window on screen is the root host's.
                let root = rootHost
                if root !== self, let g = paneHost?.grid, let id = g.id(of: self) { g.select(self, in: id); g.focus(id) }
                if let w = root.window, w.isVisible || w.isMiniaturized {
                    if w.isMiniaturized { w.deminiaturize(nil) }
                    w.makeKeyAndOrderFront(nil)
                }
                return
            }
            // ⌘K asks which places the other tabs and panes show, to mark
            // those rows Open (owner, 2026-11-07).
            if (d?["op"] as? String) == "places", let token = d?["token"] as? String {
                let places = app?.openPlaces(except: self) ?? []
                let t = token.filter { $0.isLetter || $0.isNumber }
                let json = (try? JSONSerialization.data(withJSONObject: places)).flatMap { String(data: $0, encoding: .utf8) } ?? "[]"
                webView.evaluateJavaScript("typeof _cmdkPlacesAck === 'function' && _cmdkPlacesAck('\(t)', \(json))", completionHandler: nil)
                return
            }
            // Cmd-click on a worker, a view, a file or a link opens it in a new
            // tab beside this one, on this tab's server (owner, 2026-12-16:
            // "Cmd click should open a new tab"). Only an amux page address
            // (a '#' hash) is accepted.
            if (d?["op"] as? String) == "tab", let hash = d?["hash"] as? String, hash.hasPrefix("#"), hash.count < 2048 {
                dlog("verdict=cmd_click_new_tab to=\(hash.prefix(while: { $0 != "=" }))")
                app?.newTab(nextTo: self, hash: hash)
                return
            }
            guard (d?["op"] as? String) == "split" else { return }
            // Only a page on this tab's own server; anything else splits the
            // page this tab is showing.
            let asked = (d?["url"] as? String).flatMap(URL.init(string:))
            let same = asked.map { u in
                u.scheme == webView.url?.scheme && u.host == webView.url?.host && u.port == webView.url?.port
            } ?? false
            app?.splitPane(self, url: same ? asked : webView.url)
            return
        }
        guard message.name == "amuxWindowLabel" else { return }
        if let d = message.body as? [String: Any] {
            pageLabel = (d["label"] as? String) ?? ""
            viewHash = (d["view"] as? String) ?? ""
        } else {
            pageLabel = (message.body as? String) ?? ""
        }
        updateTitle()
    }

    /// The page's own name ("mixpeek-general", "Board").
    /// A name the owner gave this tab (owner, 2026-10-25: "right click a tab
    /// and name it"). It wins over the page's own name until cleared, and is
    /// saved with the window and its workspace.
    var customName: String?
    /// A name for the whole tab of a window split into panes (owner,
    /// 2026-10-29: "when i rename a tab it should rename the entire tab").
    /// Shown instead of the panes' names joined; each page keeps its own.
    var windowName: String?

    var pageTitle: String {
        if let n = customName, !n.isEmpty { return n }
        if !pageLabel.isEmpty { return pageLabel }
        let page = (webView.title ?? "").trimmingCharacters(in: .whitespaces)
        if !page.isEmpty, page != "amux" { return page }
        // Not loaded yet, or not named yet: the name this page had last.
        if let n = TabNames.name(for: savedURL()) {
            if !cachedNameLogged {
                cachedNameLogged = true
                dlog("verdict=tab_name_from_cache waiting=\(deferredURL != nil ? 1 : 0) discarded=\(discarded ? 1 : 0)")
            }
            return n
        }
        return page.isEmpty ? "amux" : page
    }
    private var cachedNameLogged = false

    /// The name the page gave itself, kept for when it is not loaded.
    func rememberName() {
        let page = (webView.title ?? "").trimmingCharacters(in: .whitespaces)
        TabNames.remember(pageLabel.isEmpty ? page : pageLabel, for: savedURL())
    }

    func rename(_ name: String?) {
        if app?.frozen("rename") == true { return }
        let n = name?.trimmingCharacters(in: .whitespacesAndNewlines)
        customName = (n?.isEmpty ?? true) ? nil : n
        dlog("verdict=tab_renamed named=\(customName == nil ? 0 : 1) view=\(viewHash)")
        updateTitle()
        app?.saveWindowsSoon()
    }

    /// Renames the tab in the window's tab bar: the whole tab when the
    /// window is split into panes, else its page.
    func renameTab(_ name: String?) {
        if app?.frozen("rename") == true { return }
        guard grid != nil else { rename(name); return }
        let n = name?.trimmingCharacters(in: .whitespacesAndNewlines)
        windowName = (n?.isEmpty ?? true) ? nil : n
        dlog("verdict=tab_renamed whole=1 named=\(windowName == nil ? 0 : 1) view=\(viewHash)")
        updateTitle()
        app?.saveWindowsSoon()
    }
    var tabName: String? { grid != nil ? windowName : customName }

    // ── Nested splits (owner, 2026-10-29: "i have top level 2nd level i want
    // 3rd and 4th so i can create panes within panes") ──
    // A pane's tab can itself be split: that page hosts a grid of its own,
    // shown in its pane. Its own paneHost is the grid it is a tab of, so the
    // hosts form a tree up to the window.
    /// The page whose window everything here is drawn in.
    var rootHost: DashboardWindowController { var h = self; while let p = h.paneHost { h = p }; return h }
    /// Hosts above this page: 0 for a window, 1 for a pane tab of a window's
    /// split, 2 for a tab of a split inside that, ...
    var depth: Int { var n = 0, h = self; while let p = h.paneHost { n += 1; h = p }; return n }
    /// A tab that is a split of its own is named by its panes (or its name).
    var tabLabel: String {
        guard let g = grid, paneHost != nil else { return pageTitle }
        if let n = windowName, !n.isEmpty { return n }
        return g.tree.leaves.compactMap { g.members[$0].map { $0 === self ? $0.pageTitle : $0.tabLabel } }.joined(separator: " | ")
    }

    func updateTitle() {
        rememberName()
        window?.title = pageTitle
        // A frozen workspace says so under every window's title (amux-workspace.swift).
        if paneHost == nil { window?.subtitle = (app?.isFrozen ?? false) ? "Frozen" : "" }
        // The tab's dot says which server this page is on.
        if let w = window, let badge = ConnectionBadge.of(webView.url ?? lastServerURL),
           w.tab.accessoryView?.identifier?.rawValue != "amux-connection-" + badge.host {
            w.tab.accessoryView = badge.dot()
            w.tab.toolTip = pageTitle + " · " + badge.name
        }
        // A grid's window is named by its panes, each pane by its page (a
        // split tab inside one by its panes), up through every host.
        if let g = grid {
            g.refreshStrips()
            if paneHost == nil {
                let panes = g.tree.leaves.compactMap { g.members[$0].map { $0 === self ? $0.pageTitle : $0.tabLabel } }.joined(separator: " | ")
                window?.title = windowName ?? panes
                // Hovering a split tab lists its panes, named or not, so clearing
                // the name leaves no stale tooltip behind.
                window?.tab.toolTip = panes
            }
        }
        paneHost?.updateTitle()
    }

    func applyTheme(_ color: NSColor?) {
        guard let window = window, let c = color?.usingColorSpace(.sRGB) else { return }
        window.backgroundColor = c
        let luminance = 0.2126 * c.redComponent + 0.7152 * c.greenComponent + 0.0722 * c.blueComponent
        // Dark page, dark title bar text and traffic-light chrome; and back.
        window.appearance = NSAppearance(named: luminance < 0.5 ? .darkAqua : .aqua)
    }

    static func defaultFrame() -> NSRect {
        let screen = NSScreen.main?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)
        let width: CGFloat = min(1440, screen.width * 0.85)
        let height: CGFloat = min(900, screen.height * 0.85)
        return NSRect(x: screen.minX + (screen.width - width) / 2,
                      y: screen.minY + (screen.height - height) / 2,
                      width: width, height: height)
    }

    /// What this window was asked to show, kept while its server is not answering yet.
    private(set) var wantedURL: URL?
    /// The connect page is up only because that server does not answer.
    private(set) var waitingForServer = false
    /// A page from a server has been up here, so a failed load has something to leave in place.
    private(set) var shownPage = false

    func load(_ url: URL) {
        wantedURL = url
        waitingForServer = false
        webView.load(URLRequest(url: url, cachePolicy: .useProtocolCachePolicy, timeoutInterval: 15))
    }

    func showConnectPage() {
        waitingForServer = false
        webView.loadHTMLString(connectPageHTML(loadConfig()), baseURL: nil)
    }

    /// Nothing has loaded in this window and its server is not there: say so now, and open
    /// the page the moment the server answers. A new person has no server at all, and used to
    /// look at an empty window for the full minute of `loadFailed`'s retries.
    func waitForServer(_ target: URL) {
        let wanted = wantedURL ?? target
        webView.loadHTMLString(connectPageHTML(loadConfig(), waitingFor: target), baseURL: nil)
        waitingForServer = true
        dlog("verdict=server_awaited host=\(target.host ?? "-")")
        probe(target, wanted)
    }

    private func probe(_ target: URL, _ wanted: URL) {
        guard waitingForServer, let url = URL(string: normalized(target.absoluteString) + "/health") else { return }
        var req = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 5)
        req.httpMethod = "GET"
        Self.probeSession.dataTask(with: req) { [weak self] _, response, _ in
            let up = (response as? HTTPURLResponse).map { $0.statusCode < 500 } ?? false
            DispatchQueue.main.asyncAfter(deadline: .now() + (up ? 0 : 2)) {
                guard let self = self, self.waitingForServer else { return }
                if up {
                    dlog("verdict=server_arrived host=\(target.host ?? "-")")
                    self.load(wanted)
                } else {
                    self.probe(target, wanted)
                }
            }
        }.resume()
    }
    private static let probeSession = URLSession(configuration: .ephemeral, delegate: ServerTrustDelegate(), delegateQueue: nil)

    // ── NSWindowDelegate ──
    /// ⌘W in a window split into panes closes the focused pane's tab
    /// (amux-panes.swift); the window's close button still closes the window.
    func windowShouldClose(_ sender: NSWindow) -> Bool {
        if app?.frozen("close_tab") == true { return false }
        if let top = grid, let app = app, top.all.count > 1, NSApp.currentEvent?.type == .keyDown {
            // The innermost focused pane's tab, inside a split tab included.
            let g = app.deepestFocused(top)
            if let id = g.focused ?? g.tree.leaves.first, let c = g.members[id] {
                app.undockPane(c, to: .close, from: g)
                return false
            }
        }
        return true
    }

    func windowWillClose(_ notification: Notification) {
        titleObservation = nil
        themeObservation = nil
        if grid != nil { app?.gridHostClosed(self) }
        app?.windowClosed(self)
    }

    func windowWillMove(_ notification: Notification) { app?.dragBegan(self) }
    // macOS also live-resizes a window it moves off an unplugged display;
    // only a resize that began with the mouse down is yours.
    var userResize = false
    func windowWillStartLiveResize(_ notification: Notification) { userResize = NSEvent.pressedMouseButtons & 1 != 0 }
    func windowDidEndLiveResize(_ notification: Notification) {
        if userResize { app?.resizeEnded(self) } else { app?.windowPlaced(self) }
        userResize = false
    }
    func windowDidMove(_ notification: Notification) {
        if NSEvent.pressedMouseButtons & 1 == 0 { app?.windowPlaced(self) }
    }
    func windowDidResize(_ notification: Notification) {
        if !(window?.inLiveResize ?? false) { app?.windowPlaced(self) }
    }
    func windowDidChangeScreen(_ notification: Notification) { app?.windowPlaced(self) }
    func windowDidMiniaturize(_ notification: Notification) { app?.saveWindowsSoon() }
    func windowDidDeminiaturize(_ notification: Notification) { app?.saveWindowsSoon() }
    func windowWillEnterFullScreen(_ notification: Notification) { normalFrame = window?.frame }
    func windowDidEnterFullScreen(_ notification: Notification) { app?.saveWindowsSoon() }
    func windowDidExitFullScreen(_ notification: Notification) { normalFrame = nil; app?.windowPlaced(self) }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        memoryKillPending = false
        // Any amux server this tab shows, not only the default connection: a tab on
        // sandbox.amux.io must remember sandbox, or its new tabs and its saved place
        // fall back to the default server (owner, 2026-10-26).
        // A sign-in proxy's login, or the provider it hands to, is not an amux
        // server: remembering it made the window save and reopen the login page.
        if let u = webView.url, u.scheme == "https" || u.scheme == "http" {
            shownPage = true
            if !inSignin { lastServerURL = u }
        }
        app?.loadNextDeferred(after: self)
        applyFreeze()
        // The first dashboard page carries the token the server's copy of the
        // workspaces needs; until one sync reaches it, each page load tries again.
        if let a = app, a.workspacesSync == .never, a.workspacesKey != nil, webView.url.map(a.isServerURL) ?? false {
            a.workspacesSync = .running
            a.syncWorkspaces { [weak a] reached in
                a?.workspacesSync = reached ? .reached : .never
                if reached { a?.adoptServerWindows() }
            }
        }
    }

    /// The memory guard ended this page's process and loads the page again
    /// itself, so that one termination must not reload too. One-shot: the
    /// callback for it, or the new page finishing its load, clears it, so a
    /// later crash of the replacement process still recovers.
    var memoryKillPending = false

    /// True from the moment this page goes to a sign-in proxy's login until it
    /// is back on the server. Every link in between stays in this window: the
    /// login offers other ways in (Cloudflare Access's "Cloudflare" button goes
    /// to dash.cloudflare.com), and one that opened in the default browser
    /// signed the browser in and left the app signed out (owner, 2026-12-16).
    var inSignin = false
    /// The main frame's current hop: where its load started, then each server
    /// redirect. A redirect from the server off it names the sign-in host.
    var hopURL: URL?

    // A page's web process ended: macOS did (memory pressure) or it crashed.
    // A blank tab is left behind, so load the page again in a new process, on
    // its saved view, and report it.
    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        if memoryKillPending { memoryKillPending = false; return }
        // A discarded page's blank stand-in: it loads again when shown.
        if discarded { return }
        dlog("verdict=webcontent_terminated view=\(viewHash) url=\(webView.url?.absoluteString ?? "-")")
        app?.beaconFrom(self, ["kind": "desktop-web-process-ended", "verdict": "webcontent_terminated", "measured": true,
                               "n_considered": 1, "view": viewHash])
        if let t = savedURL().flatMap({ URL(string: $0) }) { webView.load(URLRequest(url: t)) } else { webView.reload() }
    }

    // The tab bar's "+" button and File > New Tab.
    @objc override func newWindowForTab(_ sender: Any?) {
        app?.newTab(nextTo: self)
    }

    // ── WKNavigationDelegate ──
    func webView(_ webView: WKWebView,
                 didReceive challenge: URLAuthenticationChallenge,
                 completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        // Any certificate only from a local host; the configured server's
        // name is not enough, since a spoofed name is exactly the attack and
        // these windows carry the owner's session cookies.
        answerServerTrust(challenge, surface: "webkit") { d, c in
            DispatchQueue.main.async { completionHandler(d, c) }
        }
    }

    func webView(_ webView: WKWebView,
                 decidePolicyFor navigationAction: WKNavigationAction,
                 decisionHandler: @escaping (WKNavigationActionPolicy) -> Void) {
        guard let url = navigationAction.request.url else {
            decisionHandler(.allow)
            return
        }
        if url.scheme == "amux-connect" {
            if let b64 = url.host, let data = Data(base64Encoded: b64),
               let serverUrl = String(data: data, encoding: .utf8) {
                app?.connect(to: serverUrl, in: self)
            }
            decisionHandler(.cancel)
            return
        }
        if url.scheme == "amux-copy-install" {
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(installCommand, forType: .string)
            dlog("verdict=install_command_copied")
            decisionHandler(.cancel)
            return
        }
        if url.scheme == "amux-remove" {
            if let idxStr = url.host, let idx = Int(idxStr) {
                var config = loadConfig()
                if idx < config.connections.count {
                    config.connections.remove(at: idx)
                    saveConfig(config)
                }
                showConnectPage()
            }
            decisionHandler(.cancel)
            return
        }
        if url.scheme == "amux" {
            app?.handleAmuxURL(url)
            decisionHandler(.cancel)
            return
        }
        // A download first: a page saving a file (an <a download> on a blob: or
        // data: URL, as the file viewer's Download does) is not a link to
        // another site. Checked after the link rule, a blob: URL is not a server
        // URL, so it went to macOS, which offered to find an app for
        // "blob:https://..." (owner, 2026-10-26 screenshot).
        if navigationAction.shouldPerformDownload {
            dlog("verdict=download_started url_scheme=\(url.scheme ?? "-")")
            decisionHandler(.download)
            return
        }
        // Links off the amux server open in the default browser. blob: and
        // data: belong to this page, never to another app.
        // A sign-in proxy's login, and every hop it takes until the server
        // again, stays here too (SigninSite, inSignin).
        // The page's server switcher: the tab that has that server is shown, whole and at once, and this page stays alive
        // behind it. Loading the other server here instead threw this one away on every switch.
        if navigationAction.targetFrame?.isMainFrame ?? false, app?.switchServer(to: url, method: navigationAction.request.httpMethod ?? "GET", from: self) ?? false {
            webView.evaluateJavaScript("window._serverStayed && _serverStayed()", completionHandler: nil)
            decisionHandler(.cancel)
            return
        }
        if navigationAction.targetFrame?.isMainFrame ?? true, url.scheme == "https" || url.scheme == "http" {
            hopURL = url
            if app?.isServerURL(url) ?? false {
                if inSignin { dlog("verdict=signin_returned host=\(url.host ?? "-")") }
                inSignin = false
            } else if app?.isSigninURL(url) ?? false, !inSignin {
                // Sign in through the person's browser first (amux-handoff.swift):
                // its password manager and sign-ins are there. The login runs in
                // this window only when that was cancelled or failed.
                if let app = app, app.browserSigninWanted() {
                    decisionHandler(.cancel)
                    app.signinWithBrowser(from: self)
                    return
                }
                inSignin = true
                dlog("verdict=signin_started host=\(url.host ?? "-")")
            }
        }
        if navigationAction.navigationType == .linkActivated, !(app?.isServerURL(url) ?? true),
           !inSignin, !(app?.isSigninURL(url) ?? false),
           url.scheme != "blob", url.scheme != "data" {
            dlog("verdict=link_opened_in_browser host=\(url.host ?? "-")")
            NSWorkspace.shared.open(url)
            decisionHandler(.cancel)
            return
        }
        decisionHandler(.allow)
    }

    func webView(_ webView: WKWebView,
                 decidePolicyFor navigationResponse: WKNavigationResponse,
                 decisionHandler: @escaping (WKNavigationResponsePolicy) -> Void) {
        // A server redirect to a sign-in proxy's login never reaches
        // decidePolicyFor navigationAction (WebKit follows it inside the load),
        // so the login page's response is where it is caught (owner, 2026-12-16
        // 08:37: the app opened Access's login in its window, and the log held
        // no signin_started).
        if navigationResponse.isForMainFrame, let url = navigationResponse.response.url,
           let app = app, app.isSigninURL(url), !inSignin {
            if app.browserSigninWanted() {
                dlog("verdict=signin_caught_at=response host=\(url.host ?? "-")")
                decisionHandler(.cancel)
                app.signinWithBrowser(from: self)
                return
            }
            inSignin = true
            dlog("verdict=signin_started host=\(url.host ?? "-") caught_at=response")
        }
        let disposition = (navigationResponse.response as? HTTPURLResponse)?
            .value(forHTTPHeaderField: "Content-Disposition") ?? ""
        if !navigationResponse.canShowMIMEType || disposition.lowercased().hasPrefix("attachment") {
            decisionHandler(.download)
        } else {
            decisionHandler(.allow)
        }
    }

    func webView(_ webView: WKWebView, navigationAction: WKNavigationAction, didBecome download: WKDownload) {
        download.delegate = self
    }

    func webView(_ webView: WKWebView, navigationResponse: WKNavigationResponse, didBecome download: WKDownload) {
        download.delegate = self
    }

    /// The server redirecting this window's load to another https host is a
    /// sign-in proxy sending it to its login: that host, and only a host learned
    /// this way or from a native call's redirect, counts as a sign-in site
    /// (SigninSite).
    func webView(_ webView: WKWebView, didReceiveServerRedirectForProvisionalNavigation navigation: WKNavigation!) {
        guard let to = webView.url, let app = app else { return }
        if let from = hopURL, app.isServerURL(from), !app.isServerURL(to), to.scheme?.lowercased() == "https",
           let h = to.host?.lowercased(), !app.signinHosts.contains(h) {
            app.signinHosts.insert(h)
            dlog("verdict=signin_host_learned host=\(h) via=window_redirect")
        }
        hopURL = to
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        app?.loadFailed(in: self, error: error)
    }

    // ── WKDownloadDelegate: into ~/Downloads, never overwriting ──
    func download(_ download: WKDownload, decideDestinationUsing response: URLResponse,
                  suggestedFilename: String, completionHandler: @escaping (URL?) -> Void) {
        // AMUX_DESKTOP_DOWNLOADS_DIR: where a test copy saves (download-e2e.py).
        let dir = ProcessInfo.processInfo.environment["AMUX_DESKTOP_DOWNLOADS_DIR"].map { URL(fileURLWithPath: $0) }
            ?? FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask).first!
        var dest = dir.appendingPathComponent(suggestedFilename)
        let base = dest.deletingPathExtension().lastPathComponent
        let ext = dest.pathExtension
        var n = 1
        while FileManager.default.fileExists(atPath: dest.path) {
            dest = dir.appendingPathComponent(ext.isEmpty ? "\(base) \(n)" : "\(base) \(n).\(ext)")
            n += 1
        }
        completionHandler(dest)
    }

    func downloadDidFinish(_ download: WKDownload) {
        dlog("verdict=download_finished")
        NSSound(named: "Glass")?.play()
    }

    func download(_ download: WKDownload, didFailWithError error: Error, resumeData: Data?) {
        dlog("verdict=download_failed error=\(error.localizedDescription)")
        let a = NSAlert()
        a.messageText = "The download did not finish"
        a.informativeText = error.localizedDescription
        a.runModal()
    }

    // ── WKUIDelegate ──
    // window.open, target=_blank and "Open Link in New Window": a page on the
    // amux server opens as another amux window; anything else in the browser.
    func webView(_ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
                 for navigationAction: WKNavigationAction, windowFeatures: WKWindowFeatures) -> WKWebView? {
        if let url = navigationAction.request.url, let app = app {
            if app.isServerURL(url) || app.isBoxWindowURL(url) {
                if app.frozen("page_new_window") { return nil }
                dlog("verdict=page_opened_window url=\(url.absoluteString) from=\(webView.url?.absoluteString ?? "-")")
                let c = app.openWindow(url: nil, frame: nil, configuration: configuration)
                return c.webView
            }
            // A blob: or data: URL opened in a new window (target=_blank) is a
            // file this page made: save it, rather than asking macOS for an app.
            // A sign-in proxy's login opened as a new window: run it in this
            // one, so its cookie lands in WebKit and the page returns here.
            if app.isSigninURL(url) || inSignin {
                dlog("verdict=signin_kept_in_app host=\(url.host ?? "-") via=new_window")
                webView.load(navigationAction.request)
                return nil
            }
            if url.scheme == "blob" || url.scheme == "data" {
                dlog("verdict=download_started url_scheme=\(url.scheme ?? "-") via=new_window")
                webView.startDownload(using: navigationAction.request) { $0.delegate = self }
                return nil
            }
            // A blank window (window.open('') before its address is known) is not something macOS
            // can open: handed to NSWorkspace it showed "The application can't be opened. -50"
            // (Apps Open, 2026-12-15). Say so in the log and open nothing.
            if url.scheme == "about" || url.absoluteString.isEmpty {
                dlog("verdict=blank_window_refused url=\(url.absoluteString) from=\(webView.url?.absoluteString ?? "-")")
                return nil
            }
            NSWorkspace.shared.open(url)
        }
        return nil
    }

    func webView(_ webView: WKWebView, runJavaScriptAlertPanelWithMessage message: String,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping () -> Void) {
        let a = NSAlert()
        a.messageText = message
        a.addButton(withTitle: "OK")
        a.beginSheetModal(for: sheetWindow) { _ in completionHandler() }
    }

    func webView(_ webView: WKWebView, runJavaScriptConfirmPanelWithMessage message: String,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping (Bool) -> Void) {
        let a = NSAlert()
        a.messageText = message
        a.addButton(withTitle: "OK")
        a.addButton(withTitle: "Cancel")
        a.beginSheetModal(for: sheetWindow) { r in completionHandler(r == .alertFirstButtonReturn) }
    }

    func webView(_ webView: WKWebView, runJavaScriptTextInputPanelWithPrompt prompt: String,
                 defaultText: String?, initiatedByFrame frame: WKFrameInfo,
                 completionHandler: @escaping (String?) -> Void) {
        let a = NSAlert()
        a.messageText = prompt
        let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 280, height: 24))
        field.stringValue = defaultText ?? ""
        a.accessoryView = field
        a.addButton(withTitle: "OK")
        a.addButton(withTitle: "Cancel")
        a.beginSheetModal(for: sheetWindow) { r in completionHandler(r == .alertFirstButtonReturn ? field.stringValue : nil) }
    }

    // <input type="file">: uploads and attachments.
    func webView(_ webView: WKWebView, runOpenPanelWith parameters: WKOpenPanelParameters,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping ([URL]?) -> Void) {
        let panel = NSOpenPanel()
        panel.allowsMultipleSelection = parameters.allowsMultipleSelection
        panel.canChooseDirectories = parameters.allowsDirectories
        panel.canChooseFiles = true
        panel.beginSheetModal(for: sheetWindow) { r in completionHandler(r == .OK ? panel.urls : nil) }
    }

    // Voice and recording features ask for the microphone; allow it for the
    // amux server only (macOS still asks you once for the app itself).
    @available(macOS 12.0, *)
    func webView(_ webView: WKWebView, requestMediaCapturePermissionFor origin: WKSecurityOrigin,
                 initiatedByFrame frame: WKFrameInfo, type: WKMediaCaptureType,
                 decisionHandler: @escaping (WKPermissionDecision) -> Void) {
        let from = URL(string: "\(origin.protocol)://\(origin.host)" + (origin.port > 0 ? ":\(origin.port)" : ""))
        guard from.map({ app?.isSavedServer($0) ?? false }) ?? false else { decisionHandler(.prompt); return }
        guard type == .microphone || type == .cameraAndMicrophone else { decisionHandler(.grant); return }
        // Dictation sat on "Starting mic…" (owner, 2026-10-29): WebKit was told
        // yes while macOS had not decided, and its own prompt never came to the
        // front. The app asks macOS itself, in front, and answers the page with
        // what macOS said, so the page hears yes or no instead of waiting.
        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .authorized:
            decisionHandler(.grant)
        case .notDetermined:
            dlog("verdict=mic_permission_asked view=\(viewHash)")
            activateApp()
            AVCaptureDevice.requestAccess(for: .audio) { ok in
                DispatchQueue.main.async {
                    dlog("verdict=mic_permission_\(ok ? "granted" : "refused") view=\(self.viewHash)")
                    decisionHandler(ok ? .grant : .deny)
                }
            }
        default:
            dlog("verdict=mic_permission_denied_in_settings view=\(viewHash)")
            decisionHandler(.deny)
        }
    }
}

// ── Global hotkey (Carbon: no Accessibility permission needed) ──
var hotKeyHandler: (() -> Void)?
func registerHotKey() {
    var ref: EventHotKeyRef?
    let id = EventHotKeyID(signature: OSType(0x616D7578), id: 1)   // 'amux'
    // Control-Option-Space toggles amux from any app.
    RegisterEventHotKey(UInt32(kVK_Space), UInt32(controlKey | optionKey), id, GetApplicationEventTarget(), 0, &ref)
    // Control-Option-R starts or stops a recording from any app (amux-recorder.swift).
    var recRef: EventHotKeyRef?
    RegisterEventHotKey(UInt32(kVK_ANSI_R), UInt32(controlKey | optionKey), EventHotKeyID(signature: OSType(0x616D7578), id: 2),
                        GetApplicationEventTarget(), 0, &recRef)
    // Command-Shift-Escape stops computer use from any app (amux-computer.swift).
    var stopRef: EventHotKeyRef?
    RegisterEventHotKey(UInt32(kVK_Escape), UInt32(cmdKey | shiftKey), EventHotKeyID(signature: OSType(0x616D7578), id: 3),
                        GetApplicationEventTarget(), 0, &stopRef)
    var spec = EventTypeSpec(eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyPressed))
    InstallEventHandler(GetApplicationEventTarget(), { _, event, _ in
        var hk = EventHotKeyID()
        GetEventParameter(event, EventParamName(kEventParamDirectObject), EventParamType(typeEventHotKeyID), nil,
                          MemoryLayout<EventHotKeyID>.size, nil, &hk)
        DispatchQueue.main.async { if hk.id == 2 { recordHotKeyHandler?() } else if hk.id == 3 { stopComputerUseHotKey() } else if hk.id == 4 { QuickAsk.shared.toggle() } else if hk.id == 5 { GlobalDictation.shared.cancel() } else if hk.id == 6 { GlobalDictation.shared.pasteLast() } else { hotKeyHandler?() } }
        return noErr
    }, 1, &spec, nil, nil)
}

// ── App delegate ──
class AppDelegate: NSObject, NSApplicationDelegate, NSMenuDelegate, UNUserNotificationCenterDelegate {
    var config = loadConfig()
    var controllers: [DashboardWindowController] = []
    var overlays: [OverlayController] = []
    var menuBar: AppStatusMenu?
    var workerMenu: WorkerMenu?
    var pins: [[String: Any]] = []
    var pinsMenu = NSMenu(title: "Pins")
    var needsKeys: Set<String>? = nil
    var needsTimer: Timer?
    var pinsTimer: Timer?
    var terminating = false
    var lastNeedsCount = 0
    var lastNeedsItems: [[String: Any]] = []
    var settings: SettingsWindowController?
    let layoutsMenu = NSMenu(title: "Workspaces")
    var layoutsMenuSignature = ""
    // Window > Connection and the Dock's copy (amux-settings.swift, amux-switchmenu.swift).
    let connectionsMenu = NSMenu(title: "Connection")
    weak var dockConnectionsMenu: NSMenu?
    var connectionUnreachable: [String: String] = [:]
    var connectionsProbedAt = Date.distantPast
    var connectionsProbing = false
    // amux-workspace.swift
    var restoring = false
    var screenGrace = Date.distantPast
    var placementTimer: Timer?
    var lastSignature = ""
    var sigtermSource: DispatchSourceSignal?
    var sigtermQuitting = false
    var dragTimer: Timer?
    var tabDragTimer: Timer?
    var tabDragMonitor: Any?
    var globeMonitor: Any?
    var globeDown = false, globeUsed = false
    /// 🌐 held alone past globeHoldDelay: dictation runs until it is let go.
    var globeHeld = false
    var globeHoldTimer: DispatchWorkItem?
    var lastGlobeTap: TimeInterval = 0
    var tearWatchTimer: Timer?
    var tabGroupSeen: [ObjectIdentifier: (tabs: Int, frame: NSRect)] = [:]
    var lastTabPlaced = Date.distantPast
    var actionGrid: PaneGrid? = nil
    lazy var snapPreview = SnapPreview()
    // What covered the pointer the last time a drop found no amux window (amux-panes.swift).
    var paneBlocker: String?

    func applyBadge() {
        let show = config.dockBadge ?? true
        NSApp.dockTile.badgeLabel = show && lastNeedsCount > 0 ? String(lastNeedsCount) : nil
    }


    var serverURL: URL? {
        config.connections.isEmpty ? nil : URL(string: normalized(config.lastUrl))
    }

    /// The saved connection `url` names (same scheme, host and port), if any.
    func knownConnection(_ url: URL) -> URL? {
        func key(_ u: URL) -> String? {
            guard let scheme = u.scheme?.lowercased(), scheme == "https" || scheme == "http", let host = u.host?.lowercased() else { return nil }
            return "\(scheme)://\(host):\(u.port ?? (scheme == "https" ? 443 : 80))"
        }
        guard let want = key(url) else { return nil }
        return config.connections.compactMap { URL(string: normalized($0.url)) }.first { key($0) == want }
    }

    func isServerURL(_ url: URL) -> Bool {
        guard let s = serverURL else { return false }
        // Hosts compare without case: a saved "Amux.example.com" is the
        // "amux.example.com" WebKit reports (owner's config, 2026-12-16).
        return url.host?.lowercased() == s.host?.lowercased() && (url.port ?? (url.scheme == "https" ? 443 : 80)) == (s.port ?? (s.scheme == "https" ? 443 : 80))
    }

    /// Any server saved in this app, not only the one it opens first. A tab on
    /// another saved server (sandbox.amux.io) dictates like the first (2026-12-24).
    func isSavedServer(_ url: URL) -> Bool { isServerURL(url) || knownConnection(url) != nil }

    /// A box's own amux, opened from the Boxes tab's "Open in window": this server's host on a
    /// port of its own, with a one-time handoff (api/box_ui.rs). It opens as another amux
    /// window rather than in the browser.
    func isBoxWindowURL(_ url: URL) -> Bool {
        guard let s = serverURL, url.scheme == "https", url.host == s.host else { return false }
        return URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems?.contains { $0.name == "amux_t" } ?? false
    }

    func applicationWillFinishLaunching(_ notification: Notification) {
        NSAppleEventManager.shared().setEventHandler(
            self, andSelector: #selector(handleURLEvent(_:withReply:)),
            forEventClass: AEEventClass(kInternetEventClass), andEventID: AEEventID(kAEGetURL))
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        // An update check (from either Settings surface, or on its own) redraws both.
        Updater.shared.changed = { [weak self] in self?.settingsChanged() }
        routeStderrToLogFile()
        QuietTestCopy.start()
        registerTextCheckingDefaults()
        WebCookies.shared.start()   // native calls carry a sign-in proxy's cookie
        NSWindow.allowsAutomaticWindowTabbing = true
        buildMenuBar(self)
        NotificationCenter.default.addObserver(forName: .amuxOverlayClosed, object: nil, queue: .main) { [weak self] n in
            self?.overlays.removeAll { $0 === (n.object as AnyObject) }
        }
        // A layout link at launch replaces the windows anyway; skip opening them first.
        let launchLinks = CommandLine.arguments.dropFirst().compactMap { URL(string: $0) }.filter { $0.scheme == "amux" }
        if config.cleanExit == false {
            NSLog("amux-desktop: verdict=restore_after_unclean_exit windows=%d", config.windows?.count ?? 0)
        }
        if !launchLinks.contains(where: { $0.host == "layout" || $0.host == "workspace" }) { launchWindows() }
        config = loadConfig()
        config.cleanExit = false
        saveConfig(config)
        startWorkspaceTracking()
        startTabDragTracking()
        startGlobeKey()
        GlobalDictation.shared.start()
        applyOpenAtLogin()
        hotKeyHandler = { [weak self] in self?.toggleVisible() }
        registerHotKey()
        setUpRecorder()
        MicWatch.shared.start()
        BluetoothBridge.shared.setUp(host: self)
        startMenuBarItem()
        startComputerUse()
        startScreens()
        AgentWatch.shared.start(self)
        // A quiet test copy must not take ⌥Space from the owner's apps.
        if !desktopTestQuiet { setQuickAskHotKey(config.quickAsk ?? true) }
        MacPermissions.start()
        setUpNotifications()
        refreshPins()
        pinsTimer = Timer.scheduledTimer(withTimeInterval: 30, repeats: true) { [weak self] _ in self?.refreshPins() }
        pollNeedsInput()
        needsTimer = Timer.scheduledTimer(withTimeInterval: 30, repeats: true) { [weak self] _ in self?.pollNeedsInput() }
        DispatchQueue.main.asyncAfter(deadline: .now() + 90) { [weak self] in self?.reportResources() }
        resourcesTimer = Timer.scheduledTimer(withTimeInterval: 600, repeats: true) { [weak self] _ in self?.reportResources() }
        memoryGuardTimer = Timer.scheduledTimer(withTimeInterval: envSeconds("AMUX_DESKTOP_MEM_TICK_S", 60), repeats: true) { [weak self] _ in
            self?.guardTabMemory()
            self?.discardHiddenTabs()
        }
        startWebStorageWatch()
        // A discarded page loads again the moment it is on screen: a tab picked
        // in the tab bar, a window brought forward, a pane's tab selected.
        for n in [NSWindow.didBecomeKeyNotification, NSWindow.didBecomeMainNotification, NSWindow.didChangeOcclusionStateNotification] {
            NotificationCenter.default.addObserver(forName: n, object: nil, queue: .main) { [weak self] _ in self?.wakeShownDiscarded() }
        }
        // A tab chosen with no window becoming key (AppKit posts nothing for
        // that) is caught within a second; only while a page is discarded.
        Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] _ in
            guard let self = self, self.controllers.contains(where: { $0.discarded }) else { return }
            self.wakeShownDiscarded()
        }
        activateApp()
        // `amux amux://worker/x` on the command line, once the pins are known.
        let links = CommandLine.arguments.dropFirst().compactMap { URL(string: $0) }.filter { $0.scheme == "amux" }
        if !links.isEmpty {
            DispatchQueue.main.asyncAfter(deadline: .now() + 2) { [weak self] in links.forEach { self?.handleAmuxURL($0) } }
        }
    }

    // ── Windows ──
    @discardableResult
    func openWindow(url: URL?, frame: NSRect?, configuration: WKWebViewConfiguration? = nil, activate: Bool = true, load: Bool = true) -> DashboardWindowController {
        let c = DashboardWindowController(app: self, frame: frame ?? cascadeFrame(), configuration: configuration)
        controllers.append(c)
        // Every new window or tab says so, so a tab nobody asked for is traceable.
        dlog("verdict=window_opened url=\(url?.absoluteString ?? (configuration != nil ? "page-window.open" : load ? "server" : "deferred")) windows=\(controllers.count)")
        if !load {
        } else if let url = url { c.load(url) } else if configuration == nil {
            if let s = serverURL { c.load(s) } else { c.showConnectPage() }
        }
        if activate {
            c.showWindow(nil)
            c.window?.makeKeyAndOrderFront(nil)
        } else {
            c.window?.orderFront(nil)
        }
        return c
    }

    func cascadeFrame() -> NSRect {
        guard let key = (NSApp.keyWindow ?? controllers.last?.window), key.isVisible else {
            return DashboardWindowController.defaultFrame()
        }
        return key.frame.offsetBy(dx: 28, dy: -28)
    }

    /// A new tab opens on the worker list (owner, 2026-10-22). The bare server
    /// address restores the page's last view, which is usually the worker the
    /// tab beside it already shows.
    /// A new tab opens on the server of the tab it was opened from (owner,
    /// 2026-10-26: "if i open a new tab from an active one that has a certain
    /// connection (like sandbox) it should open the tab in that"); only a tab on
    /// no server falls back to the default connection.
    func newTab(nextTo c: DashboardWindowController, hash: String = "#view=sessions") {
        if frozen("new_tab") { return }
        let n = DashboardWindowController(app: self, frame: c.window?.frame, configuration: nil)
        controllers.append(n)
        let u = url(withHash: hash, on: c.serverOrigin)
        dlog("verdict=new_tab_server server=\(u.flatMap { $0.host } ?? "-") from_tab=\(c.serverOrigin != nil)")
        if let u = u { n.load(u) } else { n.showConnectPage() }
        if let w = c.window, let nw = n.window {
            w.addTabbedWindow(nw, ordered: .above)
            nw.makeKeyAndOrderFront(nil)
        }
    }

    /// Show another saved server for a switch asked for in `c`'s page. True when a tab took it, so the page must not load.
    /// A tab that has that server is shown; without one, a new tab opens beside this one, and the next switch finds it.
    /// A switch that signs in first is a form, whose contents a web view does not hand over: with no tab for that server it
    /// loads in place, as before. So does one in a pane of a grid, whose place is the point of it.
    func switchServer(to url: URL, method: String, from c: DashboardWindowController) -> Bool {
        let get = method.uppercased() == "GET"
        let asked = get ? (url.query ?? "").contains("_sync=") : url.path == "/_door/login"
        guard asked, isSavedServer(url), let to = switchServerKey(url.absoluteString), let here = c.serverOrigin,
              switchServerKey(here.absoluteString) != to, c.paneHost == nil, c.grid == nil else { return false }
        let t0 = Date()
        if let t = controllers.first(where: { $0 !== c && $0.paneHost == nil && $0.grid == nil && !$0.inSignin
            && $0.serverOrigin.flatMap { switchServerKey($0.absoluteString) } == to }) {
            t.window?.makeKeyAndOrderFront(nil)
            t.loadDeferred("server_switch")
            dlog("verdict=server_switch_tab_shown host=\(url.host ?? "-") ms=\(Int(-t0.timeIntervalSinceNow * 1000)) tabs=\(controllers.count)")
            return true
        }
        guard get, !frozen("server_switch"), let w = c.window else { return false }
        let n = DashboardWindowController(app: self, frame: w.frame, configuration: nil)
        controllers.append(n)
        n.load(url)
        if let nw = n.window {
            w.addTabbedWindow(nw, ordered: .above)
            nw.makeKeyAndOrderFront(nil)
        }
        saveWindowsSoon()
        dlog("verdict=server_switch_tab_opened host=\(url.host ?? "-") tabs=\(controllers.count)")
        return true
    }

    func windowClosed(_ c: DashboardWindowController) {
        if terminating { return }
        controllers.removeAll { $0 === c }
        saveWindowsSoon()
    }

    var keyController: DashboardWindowController? {
        controllers.first { $0.window == NSApp.keyWindow } ?? controllers.last
    }

    /// The page you are in: the key window's, or in a grid (amux-panes.swift)
    /// the pane you last clicked. Reload, zoom and the like act on it.
    var keyPage: DashboardWindowController? {
        guard let c = keyController else { return nil }
        if c.grid != nil, let fr = c.window?.firstResponder as? NSView,
           let m = pages(under: c).first(where: { fr === $0.webView || fr.isDescendant(of: $0.webView) }) { return m }
        return c
    }

    /// `hash` on server `base`, or on the default connection when `base` is nil.
    func url(withHash hash: String, on base: URL? = nil) -> URL? {
        guard let s = base ?? serverURL else { return nil }
        return URL(string: normalized(s.absoluteString) + "/" + hash)
    }

    /// Each window's view as a deep link and its place (amux-workspace.swift),
    /// so a relaunch reopens the same workers and tabs where they were.
    func snapshotWindows(_ done: @escaping ([SavedWindow]) -> Void) { done(snapshotNow()) }

    var saveWork: DispatchWorkItem?
    func saveWindowsSoon() {
        saveWork?.cancel()
        let w = DispatchWorkItem { [weak self] in
            self?.snapshotWindows { windows in
                guard let self = self, !self.terminating, !self.restoring else { return }
                var c = loadConfig().merging(windows: windows)
                c.cleanExit = false
                // A saved workspace changes only on Save or Update. Copying the
                // live windows into the open one made Open return to whatever
                // was on screen, never to what was saved (owner, 2026-10-28).
                self.config = c
                saveConfig(c)
                self.sendWindowsSoon(windows)
            }
        }
        saveWork = w
        DispatchQueue.main.asyncAfter(deadline: .now() + 1, execute: w)
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        if !recorderAllowsQuit(fromSignal: sigtermQuitting) { return .terminateCancel }
        snapshotWindows { [weak self] windows in
            guard let self = self else { return }
            self.terminating = true
            var c = loadConfig().merging(windows: windows)
            c.cleanExit = true
            self.config = c
            saveConfig(c)
            NSLog("amux-desktop: verdict=windows_saved_on_quit n=%d", windows.count)
            MacComputer.shared.stop(reason: "quit")
            MacScreens.shared.disconnectAll("the app quit")
            NSApp.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }

    // amux stays in the Dock and menu bar with no window open, like Mail.
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if !controllers.contains(where: { $0.window?.isVisible == true }) { openWindow(url: nil, frame: nil) }
        return true
    }

    func toggleVisible() {
        if NSApp.isActive, NSApp.keyWindow != nil {
            NSApp.hide(nil)
        } else {
            activateApp()
            if !controllers.contains(where: { $0.window?.isVisible == true }) { openWindow(url: nil, frame: nil) }
        }
    }

    // ── Connecting ──
    func connect(to urlString: String, in c: DashboardWindowController) {
        var url = normalized(urlString.trimmingCharacters(in: .whitespacesAndNewlines))
        if !url.lowercased().hasPrefix("http") { url = "https://" + url }
        // A host is case-blind; save it lowercased, as WebKit reports it (the
        // field capitalized "Amux.javanpoirier.com", owner 2026-12-16).
        url = lowercasedHost(url)
        config = loadConfig()
        config.lastUrl = url
        if !config.connections.contains(where: { normalized($0.url) == url }) {
            config.connections.append(Connection(name: URL(string: url)?.host ?? url, url: url))
        }
        saveConfig(config)
        if let u = URL(string: url) { c.load(u) }
        startMenuBarItem()
        refreshPins()
        needsKeys = nil
        pollNeedsInput()
    }

    // The server restarts on every deploy; retry a failed load for a minute
    // before showing the connect page.
    var retries: [ObjectIdentifier: Int] = [:]
    func loadFailed(in c: DashboardWindowController, error: Error) {
        let key = ObjectIdentifier(c)
        let n = retries[key, default: 0]
        guard let target = serverURL, n < 30 else {
            retries[key] = 0
            NSLog("amux-desktop: verdict=server_unreachable error=%@", error.localizedDescription)
            c.showConnectPage()
            return
        }
        // A page that is already up stays while its server restarts. An empty window does not
        // wait out the retries: the second refusal, two seconds in, shows the connect page.
        if n >= 1, !c.shownPage {
            retries[key] = 0
            NSLog("amux-desktop: verdict=server_unreachable first_load=1 error=%@", error.localizedDescription)
            c.waitForServer(target)
            return
        }
        retries[key] = n + 1
        DispatchQueue.main.asyncAfter(deadline: .now() + 2) { [weak c] in
            guard let c = c else { return }
            c.load(c.webView.url ?? target)
        }
    }

    // ── amux:// links ──
    // amux://worker/<name>  amux://view/<tab>  amux://open#<hash>
    // amux://new-window     amux://pin/<id>     amux://settings
    // amux://workspace/<name>  amux://save-workspace/<name> (also layout/, save-layout/)
    // amux://arrange/<left|right|top|bottom|fill|center|tile|stack|next-display>  amux://quit
    @objc func handleURLEvent(_ event: NSAppleEventDescriptor, withReply reply: NSAppleEventDescriptor) {
        guard let s = event.paramDescriptor(forKeyword: keyDirectObject)?.stringValue, let url = URL(string: s) else { return }
        handleAmuxURL(url)
    }

    func handleAmuxURL(_ url: URL) {
        NSLog("amux-desktop: amux_url=%@ server=%@", url.absoluteString, serverURL?.absoluteString ?? "-")
        if handleTestURL(url) { return }
        activateApp()
        let arg = url.path.trimmingCharacters(in: CharacterSet(charactersIn: "/")).removingPercentEncoding ?? ""
        let enc = arg.addingPercentEncoding(withAllowedCharacters: .alphanumerics.union(CharacterSet(charactersIn: "-_."))) ?? arg
        switch url.host ?? "" {
        case "worker":
            // Already open somewhere (any Desktop): go to it instead of opening a duplicate.
            if let c = controllers.first(where: { $0.viewHash.hasPrefix("#peek=" + enc) && ($0.viewHash.count == 6 + enc.count || $0.viewHash.dropFirst(6 + enc.count).hasPrefix("&")) }),
               let w = c.rootHost.window {
                // A pane is shown in its grid's window; its own window is hidden.
                if w.isMiniaturized { w.deminiaturize(nil) }
                w.tabGroup?.selectedWindow = w
                w.makeKeyAndOrderFront(nil)
                // In a pane, maybe behind another of its tabs: that tab in front.
                if c.inGrid != nil { reveal(c); w.makeFirstResponder(c.webView) }
            } else {
                openWindow(url: self.url(withHash: "#peek=" + enc), frame: nil)
            }
        case "view": openWindow(url: self.url(withHash: "#view=" + enc), frame: nil)
        case "open":
            // amux://open?server=<origin>#path=<file> comes from a copied file link
            // opened in a browser (deep_links.rs, app.js _offerOpenInMacApp). Any web
            // page can fire an amux:// link, so only a server already among your
            // connections is honoured; anything else opens on the default server.
            let asked = URLComponents(url: url, resolvingAgainstBaseURL: false)?
                .queryItems?.first(where: { $0.name == "server" })?.value.flatMap(URL.init(string:))
            let server = asked.flatMap { knownConnection($0) }
            if asked != nil { dlog("verdict=\(server != nil ? "open_link_known_server" : "open_link_unknown_server_refused") server=\(asked?.host ?? "-")") }
            openWindow(url: self.url(withHash: url.fragment.map { "#" + $0 } ?? "", on: server), frame: nil)
        case "pin": if let id = Int(arg) { openPin(id: id) }
        case "layout", "workspace": openLayout(named: arg)
        case "save-layout", "save-workspace": saveLayout(named: arg)
        case "arrange":
            let actions: [String: Selector] = [
                "left": #selector(arrangeLeftHalf(_:)), "right": #selector(arrangeRightHalf(_:)),
                "top": #selector(arrangeTopHalf(_:)), "bottom": #selector(arrangeBottomHalf(_:)),
                "fill": #selector(arrangeFill(_:)), "center": #selector(arrangeCenter(_:)),
                "tile": #selector(arrangeTile(_:)), "stack": #selector(arrangeStack(_:)),
                "next-display": #selector(arrangeNextDisplay(_:)),
            ]
            if let sel = actions[arg] { perform(sel, with: nil) }
        case "open-native":
            let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems ?? []
            if let path = items.first(where: { $0.name == "path" })?.value, !path.isEmpty {
                let fileURL = URL(fileURLWithPath: path)
                if let bid = items.first(where: { $0.name == "app" })?.value, !bid.isEmpty,
                   let appURL = NSWorkspace.shared.urlForApplication(withBundleIdentifier: bid) {
                    NSWorkspace.shared.open([fileURL], withApplicationAt: appURL, configuration: NSWorkspace.OpenConfiguration())
                } else {
                    NSWorkspace.shared.open(fileURL)
                }
            }
        case "quit": NSApp.terminate(nil)
        case "settings": showSettings(nil)
        default: openWindow(url: nil, frame: nil)
        }
    }

    // ── Resource report (owner, 2026-10-23: "macos app is still so much slower
    // than browser") ──
    // Every native tab is its own WebKit process running the whole dashboard,
    // and the page cannot see its own memory in WebKit. So the app measures
    // what each tab's process holds, with the machine's swap and memory
    // pressure, and sends it every 10 minutes as kind=desktop-resources
    // through a dashboard page (the page's beacon path needs no token). A
    // verdict of memory_pressure says the tabs are pushing this Mac into swap.
    var resourcesTimer: Timer?
    var memoryGuardTimer: Timer?
    // Saved page data (amux-storage.swift).
    var storageTimer: Timer?
    var storageCompacting = false
    var storageLastResult = ""
    var tabMenuMonitor: Any?
    var lastDuplicateWarned = Set<String>()
    weak var tabMenuTarget: DashboardWindowController?
    var deferredTimer: Timer?

    func envSeconds(_ key: String, _ fallback: Double) -> Double {
        ProcessInfo.processInfo.environment[key].flatMap(Double.init) ?? fallback
    }

    /// A limit the person can set in Settings > This Mac: the environment
    /// (tests, a one-off) wins, then the saved setting, then the default.
    func appLimit(_ key: String, _ fallback: Double) -> Double {
        if let v = ProcessInfo.processInfo.environment[key].flatMap(Double.init) { return v }
        return config.limits?[key] ?? fallback
    }

    /// On screen: the selected tab of a visible window, or a pane of one.
    func isShown(_ c: DashboardWindowController) -> Bool {
        let host = c.rootHost.window
        return (host?.isVisible ?? false) && (host?.tabGroup?.selectedWindow ?? host) === host
            && (c.paneHost == nil || c.webView.window != nil)
    }

    // ── Memory guard (owner, 2026-10-25: "reduce footprint ... with zero
    // degradation of capability") ──
    // A page normally settles at 150-500 MB, but the desktop-resources reports
    // show single tabs at 1.8, 3.2 and 6.3 GB. A page that has been out of
    // sight for a while and is over the limit is reloaded on the same URL: its
    // view, worker and tab come back from the URL, drafts from local storage,
    // and the shown page is never touched. Each reload is logged and reported,
    // and so is the footprint a minute later (verdict=tab_reload_freed, or
    // tab_reload_did_not_free when the page is still over the limit).
    func guardTabMemory() {
        let limit = Int(appLimit("AMUX_DESKTOP_TAB_MB_LIMIT", 1536))
        // A page on screen had no bound at all: the memory RCA of 2026-11-15
        // found two worker terminals shown side by side in a pane grid at 13.4
        // and 6.9 GB (one growing 0.9 GB in 10 minutes), never touched because
        // only hidden pages were reloaded. Over this much a shown page gets the
        // same fresh process, unless the person is typing in it. 0 turns it off.
        let shownLimit = Int(appLimit("AMUX_DESKTOP_SHOWN_TAB_MB_LIMIT", 6144))
        let cooldown = envSeconds("AMUX_DESKTOP_TAB_RELOAD_COOLDOWN_S", 600)
        let grace = appLimit("AMUX_DESKTOP_TAB_HIDDEN_S", 120)
        let now = Date()
        for c in controllers {
            // Until 2026-11-12 every reload here was a jump within the open page
            // (see below), logged as a reload while the page kept 3 GB: one tab
            // was "reloaded" 24 times at 3.1-3.5 GB. Measuring the result is what
            // would have said so.
            if c.memoryReloadFromMB > 0, now.timeIntervalSince(c.lastMemoryReload) >= envSeconds("AMUX_DESKTOP_MEM_TICK_S", 60),
               let pid = webPID(c), let after = footprintMB(pid) {
                let was = c.memoryReloadLimitMB > 0 ? c.memoryReloadLimitMB : limit
                let verdict = after > was ? "tab_reload_did_not_free" : "tab_reload_freed"
                dlog("verdict=\(verdict) before_mb=\(c.memoryReloadFromMB) after_mb=\(after) limit=\(was) view=\(c.viewHash)")
                beaconFrom(c, ["kind": "desktop-tab-reload-result", "verdict": verdict, "measured": true, "n_considered": 1,
                               "before_mb": c.memoryReloadFromMB, "after_mb": after, "limit_mb": was, "view": c.viewHash])
                c.memoryReloadFromMB = 0
            }
            let shown = isShown(c)
            if shown { c.lastShown = now }
            let hidden = now.timeIntervalSince(c.lastShown)
            let over = shown ? shownLimit : limit
            // At most one reload per page per cooldown: a page that grows straight
            // back is a leak to find (its view is in the log), not one to churn.
            guard (shown ? shownLimit > 0 : hidden >= grace), now.timeIntervalSince(c.lastMemoryReload) >= cooldown,
                  let pid = webPID(c), let mb = footprintMB(pid), mb > over,
                  let url = c.webView.url, isServerURL(url) else { continue }
            // Typing defers the reload to the next tick the person is not typing,
            // without starting a cooldown; the log line has its own once-per-cooldown clock.
            if shown, isTyping(c) {
                if now.timeIntervalSince(c.memoryInUseLogged) >= cooldown {
                    c.memoryInUseLogged = now
                    dlog("verdict=shown_tab_over_limit_in_use mb=\(mb) limit=\(over) view=\(c.viewHash)")
                }
                continue
            }
            c.lastMemoryReload = now
            c.memoryReloadFromMB = mb
            c.memoryReloadLimitMB = over
            let verdict = shown ? "shown_tab_reloaded_for_memory" : "tab_reloaded_for_memory"
            dlog("verdict=\(verdict) mb=\(mb) limit=\(over) hidden_s=\(Int(hidden)) view=\(c.viewHash)")
            beaconFrom(c, ["kind": "desktop-tab-reloaded", "verdict": verdict, "measured": true, "shown": shown,
                           "n_considered": 1, "mb": mb, "limit_mb": over, "hidden_s": Int(hidden), "view": c.viewHash])
            // The saved URL carries what the page had open (a file, a drawing, a
            // worker's tab); the web view's own URL may have dropped that hash.
            let target = c.savedURL().flatMap { URL(string: $0) } ?? url
            // A reload frees nothing: until 2026-11-12 this loaded the saved URL,
            // which differs from the page only in its #fragment, so WebKit jumped
            // within the open page; and a real reload keeps the same web process,
            // which keeps its memory (measured: a 1.7 GB page still 1.6 GB two
            // minutes after reloading). Ending the process frees it, and the
            // load starts the page's saved view in a new one. Only when the
            // process is this page's alone.
            let kill = NSSelectorFromString("_killWebContentProcessAndResetState")
            if c.webView.responds(to: kill), !controllers.contains(where: { $0 !== c && webPID($0) == pid }) {
                c.memoryKillPending = true
                c.webView.perform(kill)
                dlog("verdict=web_process_replaced_for_memory old_pid=\(pid) view=\(c.viewHash)")
            } else {
                dlog("verdict=tab_reload_same_process why=\(c.webView.responds(to: kill) ? "shared_process" : "no_kill_api") view=\(c.viewHash)")
            }
            c.webView.load(URLRequest(url: target))
        }
    }

    // ── Discard (owner, 2026-11-25: "make it faster to open, load, refresh") ──
    // Every tab, and every tab inside a pane, is a whole dashboard in its own
    // web process: 57 of them held 27 GB with 13 GB of swap in use, and the
    // swapping slowed every window, the shown ones too. A page nobody has
    // looked at for half an hour is unloaded while the tabs together are over
    // a budget, oldest first. Its tab, title and place stay; it loads again,
    // on the view it had, the moment it is shown (as a browser discards tabs).
    // AMUX_DESKTOP_DISCARD_HIDDEN_S=0 turns it off.
    func discardHiddenTabs() {
        let minHidden = appLimit("AMUX_DESKTOP_DISCARD_HIDDEN_S", 1800)
        guard minHidden > 0 else { return }
        let ramMB = Int(ProcessInfo.processInfo.physicalMemory / 1_048_576)
        let budget = Int(appLimit("AMUX_DESKTOP_WEB_BUDGET_MB", Double(max(4096, ramMB / 8))))
        let pidKey = NSSelectorFromString("_webProcessIdentifier")
        var pidOf: [ObjectIdentifier: pid_t] = [:], users: [pid_t: Int] = [:], mbOf: [pid_t: Int] = [:]
        for c in controllers where c.webView.responds(to: pidKey) {
            guard let pid = (c.webView.value(forKey: "_webProcessIdentifier") as? NSNumber)?.int32Value, pid > 0 else { continue }
            pidOf[ObjectIdentifier(c)] = pid
            users[pid, default: 0] += 1
            if mbOf[pid] == nil { mbOf[pid] = footprintMB(pid) ?? 0 }
        }
        var total = mbOf.values.reduce(0, +)
        guard total > budget else { return }
        let now = Date()
        let live = { (c: DashboardWindowController) -> Bool in
            !c.discarded && c.deferredURL == nil && (c.webView.url?.scheme == "https" || c.webView.url?.scheme == "http")
        }
        let candidates = controllers.filter { c in
            live(c) && !isShown(c) && now.timeIntervalSince(c.lastShown) >= minHidden && !c.memoryKillPending
        }.sorted { $0.lastShown < $1.lastShown }
        let maxPerTick = Int(envSeconds("AMUX_DESKTOP_DISCARD_PER_TICK", 6))
        var n = 0
        for c in candidates where total > budget && n < maxPerTick {
            guard let pid = pidOf[ObjectIdentifier(c)], users[pid] == 1, let url = c.webView.url else { continue }
            // Keep one live page per server: beacons, the Dock count and the
            // workspaces sync go through a page.
            let origin = c.serverOrigin
            guard controllers.contains(where: { $0 !== c && live($0) && $0.serverOrigin == origin }) else { continue }
            let mb = mbOf[pid] ?? 0
            let target = c.savedURL().flatMap { URL(string: $0) } ?? url
            if c.pageLabel.isEmpty { c.pageLabel = c.pageTitle }
            c.lastServerURL = target
            c.deferredURL = target
            c.discarded = true
            c.discardedAt = now
            let kill = NSSelectorFromString("_killWebContentProcessAndResetState")
            if c.webView.responds(to: kill) { c.memoryKillPending = true; c.webView.perform(kill) }
            c.webView.load(URLRequest(url: URL(string: "about:blank")!))
            total -= mb
            n += 1
            dlog("verdict=tab_discarded mb=\(mb) hidden_s=\(Int(now.timeIntervalSince(c.lastShown))) web_mb_total=\(total + mb) budget_mb=\(budget) view=\(c.viewHash)")
        }
        if n > 0 {
            dlog("verdict=tabs_discarded n=\(n) candidates=\(candidates.count) web_mb_after=\(total) budget_mb=\(budget)")
            beaconFrom(controllers.first { live($0) } ?? controllers[0],
                       ["kind": "desktop-tabs-discarded", "verdict": "tabs_discarded", "measured": true, "n_considered": candidates.count,
                        "discarded": n, "web_mb_after": total, "budget_mb": budget])
        }
    }

    /// Load every discarded page that is on screen now.
    func wakeShownDiscarded() {
        for c in controllers where c.discarded && isShown(c) { c.loadDeferred("shown") }
    }

    /// Whether the person is working in this page now: its window is the key
    /// window and the keyboard focus is inside its web view.
    func isTyping(_ c: DashboardWindowController) -> Bool {
        guard let w = c.webView.window, w.isKeyWindow, let r = w.firstResponder as? NSView else { return false }
        return r === c.webView || r.isDescendant(of: c.webView)
    }

    /// Post a client-debug beacon through any amux page but `c` (a page about to
    /// reload would drop it).
    func beaconFrom(_ c: DashboardWindowController, _ payload: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: payload), let json = String(data: data, encoding: .utf8),
              let r = controllers.first(where: { $0 !== c && ($0.webView.url.map(isServerURL) ?? false) }) ?? (c.webView.url.map(isServerURL) == true ? c : nil)
        else { return }
        r.webView.evaluateJavaScript("fetch('/api/client-debug',{method:'POST',headers:{'Content-Type':'application/json'},keepalive:true,body:JSON.stringify(\(json))}).catch(()=>{}); 0", completionHandler: nil)
    }

    func footprintMB(_ pid: pid_t) -> Int? {
        var info = rusage_info_v2()
        let r = withUnsafeMutablePointer(to: &info) {
            $0.withMemoryRebound(to: rusage_info_t?.self, capacity: 1) { proc_pid_rusage(pid, RUSAGE_INFO_V2, $0) }
        }
        return r == 0 ? Int(info.ri_phys_footprint / 1_048_576) : nil
    }

    /// CPU seconds a process has used. proc_pid_rusage counts in mach time units,
    /// which are not nanoseconds on Apple silicon.
    func cpuSeconds(_ pid: pid_t) -> Double? {
        var info = rusage_info_v2()
        let r = withUnsafeMutablePointer(to: &info) {
            $0.withMemoryRebound(to: rusage_info_t?.self, capacity: 1) { proc_pid_rusage(pid, RUSAGE_INFO_V2, $0) }
        }
        guard r == 0 else { return nil }
        var tb = mach_timebase_info_data_t()
        mach_timebase_info(&tb)
        let ticks = Double(info.ri_user_time + info.ri_system_time)
        return ticks * Double(tb.numer) / Double(tb.denom) / 1e9
    }

    /// One page's web process, when WebKit exposes it.
    func webPID(_ c: DashboardWindowController) -> pid_t? {
        let key = NSSelectorFromString("_webProcessIdentifier")
        guard c.webView.responds(to: key), let pid = (c.webView.value(forKey: "_webProcessIdentifier") as? NSNumber)?.int32Value, pid > 0 else { return nil }
        return pid
    }

    func reportResources() {
        let pidKey = NSSelectorFromString("_webProcessIdentifier")
        var seen = Set<pid_t>(), tabs: [[String: Any]] = [], total = 0, shown = 0
        for c in controllers {
            let w = c.window
            let visible = (w?.isVisible ?? false) && (w?.occlusionState.contains(.visible) ?? false)
            if visible { shown += 1 }
            var row: [String: Any] = ["shown": visible ? 1 : 0, "view": c.viewHash]
            if c.webView.responds(to: pidKey), let pid = (c.webView.value(forKey: "_webProcessIdentifier") as? NSNumber)?.int32Value, pid > 0 {
                if let mb = footprintMB(pid) {
                    row["mb"] = mb
                    if seen.insert(pid).inserted { total += mb }
                }
            }
            tabs.append(row)
        }
        var swap = xsw_usage(), size = MemoryLayout<xsw_usage>.size
        let swapMB = sysctlbyname("vm.swapusage", &swap, &size, nil, 0) == 0 ? Int(swap.xsu_used / 1_048_576) : -1
        var level: Int32 = 0, lsize = MemoryLayout<Int32>.size
        let pressure = sysctlbyname("kern.memorystatus_vm_pressure_level", &level, &lsize, nil, 0) == 0 ? Int(level) : -1
        let ramMB = Int(ProcessInfo.processInfo.physicalMemory / 1_048_576)
        let measured = !seen.isEmpty
        let payload: [String: Any] = [
            "kind": "desktop-resources", "measured": measured, "n_considered": tabs.count,
            "why_unmeasured": measured ? "" : "no tab exposed its web process",
            "tabs": tabs.count, "shown": shown, "web_processes": seen.count, "web_mb_total": total,
            "tab_mb": tabs.compactMap { $0["mb"] as? Int }, "ram_mb": ramMB, "swap_used_mb": swapMB,
            // Which page each figure is, so a 6 GB tab names its view (2026-10-25).
            "tab_views": tabs.filter { $0["mb"] != nil }.map { ($0["view"] as? String) ?? "" },
            "pressure_level": pressure, "app_mb": footprintMB(getpid()) ?? -1,
            "verdict": pressure >= 2 ? "memory_pressure" : (measured ? "ok" : "unmeasured"),
        ]
        NSLog("amux-desktop: desktop-resources tabs=%d web_mb_total=%d swap_used_mb=%d pressure=%d", tabs.count, total, swapMB, pressure)
        guard let data = try? JSONSerialization.data(withJSONObject: payload), let json = String(data: data, encoding: .utf8),
              let c = controllers.first(where: { $0.webView.url.map(isServerURL) ?? false }) else { return }
        c.webView.evaluateJavaScript("fetch('/api/client-debug',{method:'POST',headers:{'Content-Type':'application/json'},keepalive:true,body:JSON.stringify(\(json))}).catch(()=>{}); 0", completionHandler: nil)
    }

    // ── Native API calls (pins, the dock badge, the menu bar) ──
    // The API wants the owner token, which the dashboard shell hands each page
    // as window._AMUX_AUTH_TOKEN. URLSession shares none of WebKit's state, so
    // these calls borrow it from an open dashboard. Without it a remote server
    // answered every one of them 401 missing_credential (2026-10-22: about seven
    // a minute from one laptop, so pins and the badge never loaded).
    var apiToken: String?
    var unauthorized = UnauthorizedBackoff()
    /// Login hosts a sign-in proxy redirected a native call to (SigninSite).
    var signinHosts = Set<String>()

    // ── Sign-in through the browser (amux-handoff.swift) ──
    let browserSignin = BrowserSignin()
    /// When the browser sign-in last started, and whether the person turned it
    /// down. A second login page within a minute of one means the hand-off did
    /// not take (say, Access refused the cookie): the window shows the login
    /// instead of looping through the browser.
    var browserSigninAt: Date?
    var browserSigninDeclined = false

    func browserSigninWanted() -> Bool {
        if browserSigninDeclined || browserSignin.busy { return false }
        if let t = browserSigninAt, Date().timeIntervalSince(t) < 60 {
            dlog("verdict=browser_signin_loop seconds=\(Int(Date().timeIntervalSince(t)))")
            return false
        }
        return true
    }

    func signinWithBrowser(from c: DashboardWindowController) {
        guard let server = serverURL else { return }
        browserSigninAt = Date()
        dlog("verdict=browser_signin_started server=\(server.host ?? "-")")
        // A quiet test copy never puts a sheet in front of the owner
        // (desktop/CLAUDE.md); it stops at the line above, which the test reads.
        if desktopTestMode {
            dlog("verdict=browser_signin_skipped why=test_copy")
            return
        }
        browserSignin.start(server: server, window: c.window, shown: { [weak c] code in
            // The window says what the browser's page must show, so a hand-off
            // another program started (another code) is told apart.
            c?.webView.loadHTMLString("""
                <!doctype html><meta charset=utf-8><body style="font:15px -apple-system;color:#888;display:flex;
                align-items:center;justify-content:center;height:90vh;text-align:center;background:transparent">
                <div><div style="font-size:17px;color:#444">Signing in through your browser…</div>
                <p>Continue only if the browser's page shows the code</p>
                <div style="font:600 28px ui-monospace,monospace;color:#222;letter-spacing:2px">\(code)</div></div>
                """, baseURL: nil)
        }) { [weak self, weak c] ok, why in
            guard let self = self else { return }
            dlog("verdict=\(ok ? "browser_signin_returned" : "browser_signin_failed") why=\(why)")
            if ok {
                self.apiToken = nil
                self.unauthorized.reset()
            } else {
                self.browserSigninDeclined = true
            }
            // Signed in, the server answers; declined, the login shows in the window.
            c?.webView.load(URLRequest(url: server))
        }
    }
    func isSigninURL(_ url: URL) -> Bool { SigninSite.matches(url, learned: signinHosts) }
    enum WorkspacesSync { case never, running, reached }
    var workspacesSync = WorkspacesSync.never
    // One sync at a time: a second waits, so two never read the same server
    // list and overwrite each other's change.
    var workspacesSyncBusy = false
    // The open windows' copy on the server: what was last sent, the pending
    // send, and whether this launch began with no windows of its own.
    var windowsSent: Data?
    var windowsSendWork: DispatchWorkItem?
    var launchedWithoutWindows = false
    var workspacesSyncWaiting: [(Bool) -> Void] = []

    func withAPIToken(_ go: @escaping (String?) -> Void) {
        if let t = apiToken { go(t); return }
        guard let c = controllers.first(where: { $0.webView.url.map(isServerURL) ?? false }) else { go(nil); return }
        c.webView.evaluateJavaScript("window._AMUX_AUTH_TOKEN || ''") { [weak self] v, _ in
            let t = (v as? String).flatMap { $0.isEmpty ? nil : $0 }
            self?.apiToken = t
            go(t)
        }
    }

    func api(_ path: String, method: String = "GET", body: Any? = nil, timeout: TimeInterval = 8, _ done: @escaping (Any?) -> Void) {
        guard let s = serverURL, let url = URL(string: normalized(s.absoluteString) + path) else { done(nil); return }
        withAPIToken { [weak self] token in
            // A poll that would repeat a refused call waits out the backoff;
            // a new token (the owner signed in) goes through at once.
            if method == "GET", self?.unauthorized.holds(token) ?? false { done(nil); return }
            var req = URLRequest(url: url)
            req.httpMethod = method
            req.timeoutInterval = timeout
            if let token = token { req.setValue("Bearer " + token, forHTTPHeaderField: "Authorization") }
            req.addWebCookies()   // a sign-in proxy's cookie (amux-webcookies.swift)
            if let b = body, let data = try? JSONSerialization.data(withJSONObject: b) {
                req.httpBody = data
                req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            }
            let session = URLSession(configuration: .ephemeral, delegate: InsecureDelegate(), delegateQueue: nil)
            let hadCookie = req.value(forHTTPHeaderField: "Cookie") != nil
            session.dataTask(with: req) { data, resp, _ in
                // A sign-in proxy (Cloudflare Access) answers a call without its
                // cookie with a redirect to its login site. The redirect is not
                // followed (SameHostRedirects: the credentials stay on this
                // host); it is read as a refusal, so it backs off and says so.
                let loginURL = (resp as? HTTPURLResponse)?.redirectTarget.flatMap { SameHostRedirects.allowed(from: url, to: $0) ? nil : $0 }
                let proxyLogin = loginURL != nil
                let status = proxyLogin ? 401 : (resp as? HTTPURLResponse)?.statusCode ?? 0
                let obj = status == 401 ? nil : data.flatMap { try? JSONSerialization.jsonObject(with: $0) }
                DispatchQueue.main.async {
                    if proxyLogin {
                        if let h = loginURL?.host?.lowercased(), loginURL?.scheme?.lowercased() == "https" { self?.signinHosts.insert(h) }
                        NSLog("amux-desktop: native_api_proxy_login verdict=native_api_signin_needed path=%@ login_host=%@ had_cookie=%d",
                              path, loginURL?.host ?? "-", hadCookie ? 1 : 0)
                    }
                    // A refused token is stale (the owner rotated it): drop it so
                    // the next call reads the dashboard's current one.
                    if status == 401 {
                        let wait = self?.unauthorized.refused(token) ?? 0
                        NSLog("amux-desktop: native_api_unauthorized verdict=native_api_backoff path=%@ had_token=%d wait_s=%d", path, token == nil ? 0 : 1, wait)
                        self?.apiToken = nil
                    } else if (200..<300).contains(status) {
                        self?.unauthorized.reset()
                    }
                    done(obj)
                }
                session.finishTasksAndInvalidate()
            }.resumeSameHost()
        }
    }

    func refreshPins(then: (() -> Void)? = nil) {
        api("/api/pinned") { [weak self] obj in
            guard let self = self else { return }
            if let rows = obj as? [[String: Any]] { self.pins = rows }
            self.rebuildPinsMenu()
            then?()
        }
    }

    func rebuildPinsMenu() {
        pinsMenu.removeAllItems()
        var seenGroups = Set<String>()
        for p in pins {
            guard let id = p["id"] as? Int else { continue }
            if let g = p["group_id"] as? String, !g.isEmpty {
                if seenGroups.contains(g) { continue }
                seenGroups.insert(g)
            }
            let path = (p["file_path"] as? String) ?? ""
            var title = (p["title"] as? String) ?? ""
            if title.isEmpty { title = (path as NSString).lastPathComponent }
            if let g = p["group_id"] as? String, !g.isEmpty {
                let n = pins.filter { ($0["group_id"] as? String) == g }.count
                if n > 1 { title += " (\(n) tabs)" }
            }
            let item = NSMenuItem(title: title, action: #selector(pinMenuItem(_:)), keyEquivalent: "")
            item.target = self
            item.tag = id
            item.toolTip = path
            pinsMenu.addItem(item)
        }
        if pinsMenu.items.isEmpty {
            let none = NSMenuItem(title: "No pinned notes", action: nil, keyEquivalent: "")
            none.isEnabled = false
            pinsMenu.addItem(none)
        }
        pinsMenu.addItem(.separator())
        let all = NSMenuItem(title: "Show All Pins", action: #selector(showAllPins), keyEquivalent: "")
        all.target = self
        pinsMenu.addItem(all)
        let hide = NSMenuItem(title: "Close All Pins", action: #selector(closeAllPins), keyEquivalent: "")
        hide.target = self
        pinsMenu.addItem(hide)
        let manage = NSMenuItem(title: "Manage Pins…", action: #selector(managePins), keyEquivalent: "")
        manage.target = self
        pinsMenu.addItem(manage)
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        if menu === pinsMenu { refreshPins() }
        if menu === layoutsMenu, layoutsMenuSignature != workspacesMenuSignature(loadConfig()) { rebuildLayoutsMenu() }
        if menu === connectionsMenu { fillConnectionsMenu(menu, source: "window_menu") }
    }

    /// Opening a Connection menu probes the saved servers, and the open menu
    /// redraws when the answers arrive.
    func menuWillOpen(_ menu: NSMenu) {
        guard menu === connectionsMenu || menu === dockConnectionsMenu else { return }
        let source = menu === connectionsMenu ? "window_menu" : "dock"
        probeConnections { [weak self, weak menu] in
            guard let self = self, let menu = menu else { return }
            self.fillConnectionsMenu(menu, source: source)
        }
    }

    @objc func pinMenuItem(_ sender: NSMenuItem) { openPin(id: sender.tag) }

    func openPin(id: Int, refreshed: Bool = false) {
        guard let row = pins.first(where: { ($0["id"] as? Int) == id }) else {
            if refreshed {
                NSLog("amux-desktop: verdict=pin_not_found id=%d n_considered=%d", id, pins.count)
            } else {
                refreshPins { [weak self] in self?.openPin(id: id, refreshed: true) }
            }
            return
        }
        var paths: [String] = []
        if let g = row["group_id"] as? String, !g.isEmpty {
            paths = pins.filter { ($0["group_id"] as? String) == g }
                .sorted { (($0["created_at"] as? String) ?? "") < (($1["created_at"] as? String) ?? "") }
                .compactMap { $0["file_path"] as? String }
        }
        if paths.isEmpty, let p = row["file_path"] as? String { paths = [p] }
        // Already open: bring it forward rather than stacking a duplicate.
        if let open = overlays.first(where: { $0.files.map { $0.path } == paths }) {
            open.contentWindow.orderFrontRegardless()
            open.toolbarWindow.orderFrontRegardless()
            return
        }
        func num(_ k: String, _ d: Double) -> Double {
            (row[k] as? Double) ?? (row[k] as? Int).map(Double.init) ?? d
        }
        let o = OverlayController(filePaths: paths,
                                  x: Int(num("pos_x", 800)), y: Int(num("pos_y", 200)),
                                  w: Int(num("width", 400)), h: Int(num("height", 500)),
                                  opacity: num("opacity", 0.85))
        overlays.append(o)
    }

    @objc func showAllPins() {
        var seenGroups = Set<String>()
        for p in pins {
            guard let id = p["id"] as? Int else { continue }
            if let g = p["group_id"] as? String, !g.isEmpty {
                if seenGroups.contains(g) { continue }
                seenGroups.insert(g)
            }
            openPin(id: id)
        }
    }

    @objc func closeAllPins() {
        for o in overlays { o.closeOverlay() }
    }

    @objc func managePins() {
        openWindow(url: url(withHash: "#view=files"), frame: nil)
    }

    // ── The amux icon in the menu bar (amux-statusmenu.swift) ──
    /// Shown with or without a server: with none, it offers Connect to Server.
    func startMenuBarItem() {
        menuBar?.stop()
        menuBar = nil
        guard config.menuBar ?? true else { dlog("verdict=status_menu_off"); return }
        menuBar = AppStatusMenu(app: self)
        menuBar?.setNeeds(count: lastNeedsCount, items: lastNeedsItems)
        workerMenu = WorkerMenu(app: self)
        pollComputers()
    }

    /// The next calendar events for the menu bar (amux-statusmenu.swift).
    /// Every 5 minutes: the server reads Google live for each account. The
    /// label beside the icon is recomputed on every needs poll in between.
    var lastCalendarPoll = Date.distantPast
    /// amux://test/status-menu set fake needs or events: the polls leave the
    /// menu alone until then.
    var testMenuPinnedUntil = Date.distantPast
    var testMenuPinned: Bool { Date() < testMenuPinnedUntil }
    func pollCalendar(force: Bool = false) {
        guard let mb = menuBar else { return }
        mb.applyTitle()
        guard !testMenuPinned else { return }
        guard force || Date().timeIntervalSince(lastCalendarPoll) >= 300 else { return }
        lastCalendarPoll = Date()
        api("/api/cal-events/upcoming?hours=36&limit=12") { [weak self] obj in
            let d = obj as? [String: Any]
            self?.menuBar?.setCalendar(d)
            dlog("verdict=status_menu_calendar_polled events=\(((d?["events"] as? [Any]) ?? []).count) ok=\(d == nil ? 0 : 1)")
        }
    }

    func pollComputers() {
        guard menuBar != nil else { return }
        api("/api/computer/status") { [weak self] obj in self?.menuBar?.setComputers(obj as? [String: Any]) }
    }


    // ── Needs you: Dock badge and notifications ──
    /// Notifications need a real .app bundle: UNUserNotificationCenter throws
    /// (and takes the app down) when the binary runs outside one.
    var canNotify: Bool { Bundle.main.bundleURL.pathExtension == "app" && Bundle.main.bundleIdentifier != nil && !desktopTestQuiet }
    var notifyUnavailableReason: String { desktopTestQuiet ? "quiet_test_copy" : "not_in_app_bundle" }

    func setUpNotifications() {
        guard canNotify else {
            NSLog("amux-desktop: verdict=notifications_unavailable reason=%@ path=%@", notifyUnavailableReason, Bundle.main.bundlePath)
            return
        }
        let c = UNUserNotificationCenter.current()
        c.delegate = self
        c.requestAuthorization(options: [.alert, .sound, .badge]) { granted, err in
            NSLog("amux-desktop: notifications granted=%d error=%@", granted ? 1 : 0, err?.localizedDescription ?? "-")
        }
    }

    func pollNeedsInput() {
        api("/api/needs-input") { [weak self] obj in
            guard let self = self else { return }
            self.pollComputers()
            self.pollCalendar()
            guard let d = obj as? [String: Any] else {
                NSApp.dockTile.badgeLabel = nil
                // Forget them too: a menu bar item made later must not show workers from before the outage.
                self.lastNeedsCount = 0
                self.lastNeedsItems = []
                self.menuBar?.setNeeds(count: 0, items: [])
                return
            }
            self.lastNeedsCount = (d["count"] as? Int) ?? 0
            self.applyBadge()
            let items = (d["items"] as? [[String: Any]]) ?? []
            self.lastNeedsItems = items
            if !self.testMenuPinned { self.menuBar?.setNeeds(count: self.lastNeedsCount, items: items) }
            let keys = Set(items.compactMap { $0["key"] as? String })
            // The first poll only learns what is already waiting.
            if let before = self.needsKeys, self.config.notifications ?? true {
                for it in items {
                    guard let k = it["key"] as? String, !before.contains(k) else { continue }
                    self.notify(it)
                }
            }
            self.needsKeys = keys
        }
    }

    /// A Messages post addressed to the owner (the page decided; it only asks
    /// for one when the owner is not already looking at that conversation).
    func notifyMessage(_ d: [String: Any]) {
        guard config.notifications ?? true else {
            NSLog("amux-desktop: verdict=notification_suppressed what=message reason=notifications_off")
            return
        }
        guard canNotify else { return }
        let content = UNMutableNotificationContent()
        content.title = (d["title"] as? String) ?? "amux"
        content.body = (d["body"] as? String) ?? ""
        content.sound = .default
        let hash = (d["url"] as? String) ?? "#view=messages"
        content.userInfo = ["hash": hash.hasPrefix("#") ? hash : "#view=messages"]
        content.threadIdentifier = (d["tag"] as? String) ?? "messages"
        let req = UNNotificationRequest(identifier: UUID().uuidString, content: content, trigger: nil)
        UNUserNotificationCenter.current().add(req)
        NSLog("amux-desktop: verdict=message_notified tag=%@", content.threadIdentifier)
    }

    func notify(_ item: [String: Any]) {
        guard canNotify else { return }
        let content = UNMutableNotificationContent()
        let card = (item["card"] as? String) ?? ""
        content.title = "amux needs you" + (card.isEmpty ? "" : " · " + card)
        content.body = (item["question"] as? String) ?? (item["context"] as? String) ?? ""
        content.sound = .default
        // The worker too: a click opens it, in a tab of the window you have.
        content.userInfo = ["card": card, "worker": (item["worker"] as? String) ?? ""]
        let req = UNNotificationRequest(identifier: (item["key"] as? String) ?? UUID().uuidString, content: content, trigger: nil)
        UNUserNotificationCenter.current().add(req)
    }

    func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification,
                                withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void) {
        completionHandler([.banner, .sound])
    }

    func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse,
                                withCompletionHandler completionHandler: @escaping () -> Void) {
        activateApp()
        if let hash = response.notification.request.content.userInfo["hash"] as? String, hash.hasPrefix("#messages=") || hash == "#view=messages" {
            openNotificationTab(hash, why: "message")
            completionHandler()
            return
        }
        if response.notification.request.content.userInfo["recorder_meeting"] != nil {
            meetingNotificationClicked()   // amux-recorder.swift
            completionHandler()
            return
        }
        let info = response.notification.request.content.userInfo
        let worker = (info["worker"] as? String) ?? ""
        let card = (info["card"] as? String) ?? ""
        if !worker.isEmpty, worker.allSatisfy({ $0.isLetter || $0.isNumber || "-_.".contains($0) }) {
            openNotificationTab("#peek=" + worker, why: "worker")
        } else {
            openCard(card)
        }
        completionHandler()
    }

    /// A notification click opens what it is about in a NEW TAB of the window
    /// you already have, on that window's server. It used to reuse only a
    /// visible key window and otherwise open a whole new window, which is what
    /// a click from another app (amux hidden, minimized, on another Space)
    /// always got (owner, 2026-10-28). A new window only when none exists.
    func openNotificationTab(_ hash: String, why: String) {
        let safe = hash.allSatisfy { $0.isLetter || $0.isNumber || "#=&:-_.%|@".contains($0) }
        guard safe else { return }
        NSApp.unhide(nil)
        activateApp()
        let withWindow = controllers.filter { $0.window != nil }
        let host = withWindow.first { $0.window == NSApp.keyWindow }
            ?? withWindow.last { $0.window?.isVisible == true }
            ?? withWindow.last
        guard let c = host, let w = c.window else {
            dlog("verdict=notification_opened where=new_window why=\(why) reason=no_window")
            openWindow(url: url(withHash: hash), frame: nil)
            return
        }
        if w.isMiniaturized { w.deminiaturize(nil) }
        newTab(nextTo: c, hash: hash)
        dlog("verdict=notification_opened where=new_tab why=\(why) hash=\(hash)")
    }

    /// The place a page address names: "peek=<worker>" or "view=<tab>",
    /// without the rest (which tab of a worker, scroll and so on).
    static func placeKey(_ fragment: String) -> String {
        let f = fragment.hasPrefix("#") ? String(fragment.dropFirst()) : fragment
        return String(f.split(separator: "&").first ?? "")
    }
    /// The place a tab shows, by address: its page, or the page it will load
    /// when shown. A tab unloaded to free memory (discardHiddenTabs) or
    /// restored and not yet loaded sits on about:blank with its page in
    /// deferredURL; reading only webView.url left it out, so ⌘K opened a
    /// second copy of a worker whose tab was open (owner, 2026-12-08 18:13:
    /// mixpeek-legal's tab, unloaded 35528s, read as palette_focus_none).
    static func placeOf(_ c: DashboardWindowController) -> String {
        placeKey((c.deferredURL ?? c.webView.url)?.fragment ?? "")
    }
    /// The places ("peek=<worker>", "view=<tab>") every tab and pane other
    /// than `asker` shows, once each.
    func openPlaces(except asker: DashboardWindowController) -> [String] {
        var seen = Set<String>()
        return controllers.compactMap { c -> String? in
            guard c !== asker else { return nil }
            let k = AppDelegate.placeOf(c)
            guard k.hasPrefix("peek=") || k.hasPrefix("view="), seen.insert(k).inserted else { return nil }
            return k
        }
    }
    /// Brings forward the tab or pane, other than `asker`, already showing the
    /// place `hash` names, selecting it in its pane and its window in its tab
    /// group. False when no page shows it.
    func focusOpenPage(hash: String, asker: DashboardWindowController) -> Bool {
        let want = AppDelegate.placeKey(hash)
        guard want.hasPrefix("peek=") || want.hasPrefix("view=") else { return false }
        guard let c = controllers.first(where: { $0 !== asker && AppDelegate.placeOf($0) == want }) else {
            dlog("verdict=palette_focus_none place=\(want)")
            return false
        }
        let root = c.rootHost
        if let g = c.paneHost?.grid, let id = g.id(of: c) {
            g.select(c, in: id)
            g.focus(id)
        }
        if let w = root.window {
            if w.isMiniaturized { w.deminiaturize(nil) }
            w.tabGroup?.selectedWindow = w
            w.makeKeyAndOrderFront(nil)
            DispatchQueue.main.async { w.makeKeyAndOrderFront(nil) }
        }
        dlog("verdict=palette_focus_existing place=\(want) pane=\(c.paneHost != nil ? 1 : 0) unloaded=\(c.deferredURL != nil ? 1 : 0)")
        return true
    }

    /// Open a dashboard hash in the key window, or a new one.
    func openHash(_ hash: String) {
        let safe = hash.allSatisfy { $0.isLetter || $0.isNumber || "#=&:-_.%|@".contains($0) }
        guard safe else { return }
        if let c = keyController, let w = c.window, w.isVisible || w.isMiniaturized {
            if w.isMiniaturized { w.deminiaturize(nil) }
            w.makeKeyAndOrderFront(nil)
            c.webView.evaluateJavaScript("location.hash = '\(hash)'") { [weak self] _, err in
                if err != nil { self?.openWindow(url: self?.url(withHash: hash), frame: nil) }
            }
        } else {
            openWindow(url: url(withHash: hash), frame: nil)
        }
    }

    /// New Worker ▸ Home Work (one task)… | Permanent Worker…, the same two kinds
    /// the dashboard plans (badges "Home Work" and "Worker"). In File, the Dock
    /// menu and the menu bar item; each opens the dashboard's own flow
    /// (app.js `#new=work|worker`) in the window in front.
    static let newWorkerKinds = [("Home Work (one task)…", "work"), ("Permanent Worker…", "worker")]
    func newWorkerItem(source: String) -> NSMenuItem {
        let item = NSMenuItem(title: "New Worker", action: nil, keyEquivalent: "")
        let sub = NSMenu(title: "New Worker")
        for (title, kind) in AppDelegate.newWorkerKinds {
            let it = sub.addItem(withTitle: title, action: #selector(newWorkerChosen(_:)), keyEquivalent: "")
            it.target = self
            // tag and identifier carry the pick: the menu bar item reads representedObject as a label.
            it.tag = kind == "worker" ? 1 : 0
            it.identifier = NSUserInterfaceItemIdentifier("new_worker." + source)
            it.toolTip = kind == "work" ? "One task with an end, under Home > Work" : "A named worker that stays, with its own board, schedules and groups"
        }
        item.submenu = sub
        return item
    }

    @objc func newWorkerChosen(_ sender: NSMenuItem) {
        let source = sender.identifier?.rawValue.replacingOccurrences(of: "new_worker.", with: "") ?? "menu"
        openNewWorker(sender.tag == 1 ? "worker" : "work", source: source)
    }

    func openNewWorker(_ kind: String, source: String) {
        let hash = "#new=" + kind
        NSApp.unhide(nil)
        activateApp()
        guard let c = keyPage, let w = c.rootHost.window, w.isVisible || w.isMiniaturized else {
            dlog("verdict=new_worker_opened kind=\(kind) source=\(source) where=new_window")
            openWindow(url: url(withHash: hash), frame: nil)
            return
        }
        if w.isMiniaturized { w.deminiaturize(nil) }
        w.makeKeyAndOrderFront(nil)
        // Called, not set as the hash: a second pick of the same kind is no hashchange.
        let js = "typeof _handleDeeplink === 'function' ? (_handleDeeplink('\(hash)'), 'deeplink') : (location.hash = '\(hash)', 'hash')"
        c.webView.evaluateJavaScript(js) { [weak self] r, err in
            dlog("verdict=new_worker_opened kind=\(kind) source=\(source) where=window via=\(r ?? "-") error=\(err.map { "\($0)" } ?? "-")")
            if err != nil { self?.openWindow(url: self?.url(withHash: hash), frame: nil) }
        }
    }

    /// A "needs you" notification opens its card on the board. An open window
    /// jumps to it (the dashboard's #issue= deep link handles hashchange);
    /// with none, a new window opens there. Without a card id it shows the board.
    func openCard(_ card: String) {
        let ok = !card.isEmpty && card.allSatisfy { $0.isLetter || $0.isNumber || $0 == "-" || $0 == "_" }
        let hash = ok ? "#issue=" + card : "#view=board"
        NSLog("amux-desktop: verdict=notification_opened card=%@ hash=%@", card.isEmpty ? "-" : card, hash)
        if let c = keyController, let w = c.window, w.isVisible || w.isMiniaturized {
            if w.isMiniaturized { w.deminiaturize(nil) }
            w.makeKeyAndOrderFront(nil)
            c.webView.evaluateJavaScript("location.hash = '\(hash)'") { [weak self] _, err in
                if err != nil { self?.openWindow(url: self?.url(withHash: hash), frame: nil) }
            }
        } else {
            openWindow(url: url(withHash: hash), frame: nil)
        }
    }


    /// The one switch for this Mac's notifications (needs-you and Messages).
    /// The menu, the app's Settings and any dashboard page set it; every page
    /// is told, so each one's Settings and bell panel show the same value.
    func setNotifications(_ on: Bool, source: String) {
        config = loadConfig()
        config.notifications = on
        saveConfig(config)
        dlog("verdict=notifications_set on=\(on ? 1 : 0) source=\(source) pages=\(controllers.count)")
        for c in controllers { tellNotifications(c.webView) }
        if let w = settings?.webView { tellNotifications(w) }
    }

    func tellNotifications(_ w: WKWebView) {
        let on = (config.notifications ?? true) ? "true" : "false"
        w.evaluateJavaScript("typeof _notifDesktopState === 'function' && _notifDesktopState(\(on))", completionHandler: nil)
    }

    // ── Menu actions ──
    @objc func newWindow(_ sender: Any?) { if !frozen("new_window") { openWindow(url: nil, frame: nil) } }

    @objc func newTabAction(_ sender: Any?) {
        // A window split into panes: a tab in the focused pane (amux-panes.swift).
        if keyGrid != nil { paneNewTab(sender); return }
        if let c = keyController, c.window?.isVisible == true { newTab(nextTo: c) } else { openWindow(url: nil, frame: nil) }
    }

    /// The current worker or tab in its own window.
    @objc func openCurrentInNewWindow(_ sender: Any?) {
        if frozen("new_window") { return }
        guard let c = keyPage else { openWindow(url: nil, frame: nil); return }
        c.webView.evaluateJavaScript(currentViewJS) { [weak self] result, _ in
            guard let self = self else { return }
            let hash = (result as? String) ?? ""
            self.openWindow(url: hash.isEmpty ? c.webView.url : self.url(withHash: hash, on: c.serverOrigin), frame: nil)
        }
    }

    @objc func showConnect(_ sender: Any?) {
        (keyPage ?? openWindow(url: nil, frame: nil)).showConnectPage()
    }

    @objc func reload(_ sender: Any?) { keyPage?.webView.reload() }
    /// ⌘⇧R: the active pane only, past every cache (owner, 2026-10-29: "make it
    /// so cmd shift r works to clear cache of a particular pane thats active").
    /// The dashboard's service worker serves its assets from Cache Storage, so
    /// a plain reload, even from origin, can show the old page: its caches go
    /// first, then WebKit's memory and disk cache, then the pane reloads from
    /// the server. The caches belong to the server's address, so the other
    /// panes on it fetch fresh on their next load; only this pane reloads now.
    @objc func reloadIgnoringCache(_ sender: Any?) {
        guard let page = keyPage else { return }
        let wv = page.webView
        let js = "(async () => { let n = 0; if (window.caches) { for (const k of await caches.keys()) { if (await caches.delete(k)) n++; } } return n; })()"
        wv.callAsyncJavaScript("return await \(js)", arguments: [:], in: nil, in: .page) { result in
            let cleared = (try? result.get()) as? NSNumber
            let store = wv.configuration.websiteDataStore
            let types: Set<String> = [WKWebsiteDataTypeMemoryCache, WKWebsiteDataTypeDiskCache]
            store.removeData(ofTypes: types, modifiedSince: .distantPast) {
                dlog("verdict=pane_reload_ignoring_cache sw_caches_cleared=\(cleared?.intValue ?? -1) url=\(wv.url?.absoluteString.prefix(120) ?? "")")
                wv.reloadFromOrigin()
            }
        }
    }
    // Zoom goes through the dashboard's own zoom (root font size on WebKit).
    // WKWebView.pageZoom shrank the page's CSS viewport without the dashboard
    // re-measuring it, so the file viewer kept its old height and its bottom
    // ran off the window at 130% (owner, 2026-10-19: "cant scroll to the
    // bottom without zooming out"). pageZoom is only the fallback for a page
    // without the dashboard's zoom, such as the connect page.
    //
    // With View > Zoom All Windows on, every other window, tab and pane takes
    // the new level too (owner, 2026-10-28). The page's own zoom controls
    // report theirs through amuxZoom (app.js _zoomShare).
    //
    // Actual Size resets every window and tab whatever that switch says; with it
    // off, Zoom In and Zoom Out change only the tab you are in (owner, 2026-11-28:
    // "zoom -> reset should do so for all windows/tabs. But I can optionally zoom
    // in/out a particular tab/window").
    func zoom(_ fn: String, fallback: @escaping (WKWebView) -> Void) {
        guard let page = keyPage else { return }
        let wv = page.webView
        let all = fn == "resetZoom"
        wv.evaluateJavaScript("typeof \(fn) === 'function' ? (\(fn)(), _zoomLevel) : 'none'") { [weak self] r, _ in
            if let n = r as? NSNumber { self?.zoomOthers(from: page, level: n.intValue, all: all); return }
            fallback(wv)
            self?.zoomOthers(from: page, level: Int((wv.pageZoom * 100).rounded()), all: all)
        }
    }

    var zoomAllWindows: Bool { config.zoomAllWindows ?? true }

    @objc func toggleZoomAllWindows(_ sender: Any?) {
        config = loadConfig()
        config.zoomAllWindows = !zoomAllWindows
        saveConfig(config)
        dlog("verdict=zoom_all_toggled on=\(zoomAllWindows ? 1 : 0)")
        // Turning it on brings every window to the level of the one you are in.
        guard zoomAllWindows, let page = keyPage else { return }
        page.webView.evaluateJavaScript("typeof _zoomLevel === 'number' ? _zoomLevel : 0") { [weak self] r, _ in
            let n = (r as? NSNumber)?.intValue ?? 0
            self?.zoomOthers(from: page, level: n > 0 ? n : Int((page.webView.pageZoom * 100).rounded()))
        }
    }

    /// Every page the app shows: each window and every tab of each of its panes.
    var allPages: [DashboardWindowController] {
        var seen = Set<ObjectIdentifier>()
        var out: [DashboardWindowController] = []
        for c in controllers {
            for p in pages(under: c) where seen.insert(ObjectIdentifier(p)).inserted {
                out.append(p)
            }
        }
        return out
    }

    /// `c` and every page in its grid, and in the splits inside those.
    func pages(under c: DashboardWindowController) -> [DashboardWindowController] {
        var out = [c]
        for p in c.grid?.all ?? [] where p !== c { out += pages(under: p) }
        return out
    }

    /// Puts every page but `src` at `level` percent: the dashboard's own zoom
    /// where the page has it, pageZoom elsewhere (the connect page). `all` (a reset)
    /// reaches them with Zoom All Windows off too.
    func zoomOthers(from src: DashboardWindowController, level: Int, all: Bool = false) {
        guard zoomAllWindows || all else { return }
        let lv = min(300, max(25, level))
        let others = allPages.filter { $0 !== src }
        if others.isEmpty { dlog("verdict=zoom_all level=\(lv) pages=0 reset=\(all ? 1 : 0)"); return }
        setZoom(others, level: lv) { dashboard, fallback, waiting in
            dlog("verdict=zoom_all level=\(lv) pages=\(others.count) dashboard=\(dashboard) page_zoom=\(fallback) waiting=\(waiting) reset=\(all ? 1 : 0)")
        }
    }

    /// Puts each of `pages` at `lv` percent and reports how many took the
    /// dashboard's zoom, how many pageZoom, and how many have no page yet. A
    /// tab still waiting to load (or unloaded to free memory) is left alone: its
    /// page reads the level from the shared web storage when it loads, and a
    /// pageZoom set on its blank stand-in would zoom the dashboard twice.
    func setZoom(_ pages: [DashboardWindowController], level lv: Int, done: @escaping (Int, Int, Int) -> Void) {
        var dashboard = 0, fallback = 0, waiting = 0, pending = pages.count
        func one() { pending -= 1; if pending == 0 { done(dashboard, fallback, waiting) } }
        if pages.isEmpty { done(0, 0, 0); return }
        for p in pages {
            if p.deferredURL != nil || p.discarded { waiting += 1; one(); continue }
            p.webView.evaluateJavaScript("typeof _applyZoom === 'function' ? (_zoomLevel = \(lv), _applyZoom(), 'dashboard') : 'none'") { r, _ in
                if (r as? String) == "dashboard" { dashboard += 1 } else { p.webView.pageZoom = CGFloat(lv) / 100; fallback += 1 }
                one()
            }
        }
    }

    /// Every page in `w`'s window: each of its tabs and the panes inside them.
    func windowPages(of w: NSWindow) -> [DashboardWindowController] {
        var seen = Set<ObjectIdentifier>()
        var out: [DashboardWindowController] = []
        for tw in w.tabbedWindows ?? [w] {
            for c in controllers where c.window === tw {
                for p in pages(under: c) where seen.insert(ObjectIdentifier(p)).inserted { out.append(p) }
            }
        }
        return out
    }

    /// A zoom from the Settings window (its + and −, or Reset; app.js _zoomShare).
    /// Settings belongs to the amux window you were in, the one Arrange acts on:
    /// every tab and pane of that window takes the level whatever View > Zoom All
    /// Windows says (owner, 2026-12-09: "when I change zoom/reset it should change
    /// it for all tabs for that window"). Other windows follow as a zoom from a
    /// tab does: Reset always, + and − with Zoom All Windows on.
    func zoomFromSettings(level: Int, reset: Bool) {
        let lv = min(300, max(25, level))
        guard let w = arrangeTarget else {
            dlog("verdict=settings_zoom_window level=\(lv) reset=\(reset ? 1 : 0) measured=0 n_considered=0 why_unmeasured=no_amux_window")
            return
        }
        let mine = windowPages(of: w)
        let tabs = (w.tabbedWindows ?? [w]).count
        let wide = zoomAllWindows || reset
        setZoom(mine, level: lv) { dashboard, fallback, waiting in
            dlog("verdict=settings_zoom_window level=\(lv) reset=\(reset ? 1 : 0) measured=1 n_considered=\(mine.count) tabs=\(tabs) reached=\(dashboard + fallback) dashboard=\(dashboard) page_zoom=\(fallback) waiting=\(waiting) other_windows=\(wide ? 1 : 0)")
        }
        guard wide else { return }
        let ids = Set(mine.map { ObjectIdentifier($0) })
        let others = allPages.filter { !ids.contains(ObjectIdentifier($0)) }
        setZoom(others, level: lv) { dashboard, fallback, waiting in
            dlog("verdict=zoom_all level=\(lv) pages=\(others.count) dashboard=\(dashboard) page_zoom=\(fallback) waiting=\(waiting) reset=\(reset ? 1 : 0) source=settings")
        }
    }

    /// The level of the tab shown in the window Settings belongs to, so the
    /// Settings window's + and − start from what that window shows.
    func settingsZoomSync(_ settingsPage: WKWebView) {
        guard let w = arrangeTarget, let c = controllers.first(where: { $0.window === w }) else {
            dlog("verdict=settings_zoom_synced measured=0 why_unmeasured=no_amux_window")
            return
        }
        c.webView.evaluateJavaScript("typeof _zoomLevel === 'number' ? _zoomLevel : 0") { r, _ in
            let n = (r as? NSNumber)?.intValue ?? 0
            guard n > 0 else { dlog("verdict=settings_zoom_synced measured=0 why_unmeasured=window_page_has_no_zoom"); return }
            settingsPage.evaluateJavaScript("typeof _applyZoom !== 'function' ? -1 : _zoomLevel === \(n) ? 0 : (_zoomLevel = \(n), _applyZoom(), 1)") { r, _ in
                // -1 or nothing: the page is still loading; didFinish syncs it again.
                let ch = (r as? NSNumber)?.intValue ?? -1
                if ch < 0 { dlog("verdict=settings_zoom_synced measured=0 why_unmeasured=settings_page_not_ready level=\(n)"); return }
                dlog("verdict=settings_zoom_synced measured=1 level=\(n) changed=\(ch) view=\(c.viewHash)")
            }
        }
    }

    @objc func zoomIn(_ sender: Any?) { zoom("zoomIn") { $0.pageZoom = min(3, $0.pageZoom + 0.1) } }
    @objc func zoomOut(_ sender: Any?) { zoom("zoomOut") { $0.pageZoom = max(0.5, $0.pageZoom - 0.1) } }
    @objc func zoomReset(_ sender: Any?) { zoom("resetZoom") { $0.pageZoom = 1 } }

    func validateMenuItem(_ item: NSMenuItem) -> Bool {
        if item.action == #selector(toggleSnap(_:)) { item.state = snapEnabled ? .on : .off }
        // Window > Panes acts on a window split into panes; elsewhere its keys
        // (⌘1-9 among them) go on to the page.
        let paneActions: [Selector] = [#selector(paneCloseTab(_:)), #selector(paneZoom(_:)), #selector(paneNextTab(_:)),
            #selector(panePreviousTab(_:)), #selector(paneSelectTab(_:)), #selector(paneNewTab(_:)), #selector(paneFocusLeft(_:)),
            #selector(paneFocusRight(_:)), #selector(paneFocusUp(_:)), #selector(paneFocusDown(_:))]
        if let a = item.action, paneActions.contains(a) {
            if a == #selector(paneZoom(_:)) { item.state = keyGrid?.zoomed != nil ? .on : .off }
            return keyGrid != nil
        }
        return true
    }

    // ── Dock menu ──
    func applicationDockMenu(_ sender: NSApplication) -> NSMenu? {
        // macOS lists the open windows above these, by title.
        let m = NSMenu()
        m.addItem(withTitle: "New Window", action: #selector(newWindow(_:)), keyEquivalent: "").target = self
        m.addItem(withTitle: "New Tab", action: #selector(newTabAction(_:)), keyEquivalent: "").target = self
        if let wm = workerMenu {
            let t = NSMenuItem(title: "New Worker", action: nil, keyEquivalent: "")
            t.isEnabled = true
            t.submenu = wm.buildSubmenu(source: "dock")
            m.addItem(t)
        }
        let p = NSMenuItem(title: "Pins", action: nil, keyEquivalent: "")
        let copy = NSMenu(title: "Pins")
        for it in pinsMenu.items { copy.addItem(it.copy() as! NSMenuItem) }
        p.submenu = copy
        m.addItem(p)
        let l = NSMenuItem(title: "Workspaces", action: nil, keyEquivalent: "")
        let lcopy = NSMenu(title: "Workspaces")
        fillLayoutsMenu(lcopy, source: "dock")
        l.submenu = lcopy
        m.addItem(l)
        let cn = NSMenuItem(title: "Connection", action: nil, keyEquivalent: "")
        let ccopy = NSMenu(title: "Connection")
        fillConnectionsMenu(ccopy, source: "dock")
        ccopy.delegate = self
        dockConnectionsMenu = ccopy
        cn.submenu = ccopy
        m.addItem(cn)
        m.addItem(.separator())
        m.addItem(withTitle: "Settings…", action: #selector(showSettings(_:)), keyEquivalent: "").target = self
        return m
    }
}

extension Config {
    func merging(windows: [SavedWindow]) -> Config {
        var c = self
        c.windows = windows
        return c
    }
}

// ── Standard menu bar ──
/// Spelling in every text box (owner, 2026-11-07: "add spellcheck/autocorrect/
/// suggestions into the inputs"). The page asks for it (spellcheck="true",
/// autocorrect="on"), but in a WKWebView the app decides: WebKit reads these
/// keys from the app's defaults, and none were set, so nothing was checked or
/// corrected. Registered defaults lose to a choice made in Edit > Spelling and
/// Grammar or Edit > Substitutions, which WebKit saves under the same keys.
/// Smart quotes and dashes stay off: a curly quote breaks a command sent to a
/// worker.
func registerTextCheckingDefaults() {
    UserDefaults.standard.register(defaults: [
        "WebContinuousSpellCheckingEnabled": true,
        "WebAutomaticSpellingCorrectionEnabled": true,
        "WebAutomaticTextReplacementEnabled": true,
        "WebGrammarCheckingEnabled": false,
        "WebAutomaticQuoteSubstitutionEnabled": false,
        "WebAutomaticDashSubstitutionEnabled": false,
    ])
    let d = UserDefaults.standard
    NSLog("amux-desktop: verdict=text_checking_defaults spelling=%d autocorrect=%d replacement=%d",
          d.bool(forKey: "WebContinuousSpellCheckingEnabled") ? 1 : 0,
          d.bool(forKey: "WebAutomaticSpellingCorrectionEnabled") ? 1 : 0,
          d.bool(forKey: "WebAutomaticTextReplacementEnabled") ? 1 : 0)
}

func buildMenuBar(_ d: AppDelegate) {
    let mainMenu = NSMenu()
    func add(_ menu: NSMenu, _ title: String, _ action: Selector?, _ key: String,
             _ mods: NSEvent.ModifierFlags = [.command], target: AnyObject? = nil) {
        let item = menu.addItem(withTitle: title, action: action, keyEquivalent: key)
        item.keyEquivalentModifierMask = mods
        if let t = target { item.target = t }
    }

    let appMenuItem = NSMenuItem()
    let appMenu = NSMenu()
    add(appMenu, "About amux", #selector(NSApplication.orderFrontStandardAboutPanel(_:)), "")
    appMenu.addItem(.separator())
    add(appMenu, "Check for Updates…", #selector(AppDelegate.checkForUpdates(_:)), "", target: d)
    // Every setting is in Settings (its This Mac tab for this app's own), so
    // the menus carry no second copy of a switch (owner, 2026-11-25).
    add(appMenu, "Settings…", #selector(AppDelegate.showSettings(_:)), ",", target: d)
    appMenu.addItem(.separator())
    add(appMenu, "Hide amux", #selector(NSApplication.hide(_:)), "h")
    add(appMenu, "Hide Others", #selector(NSApplication.hideOtherApplications(_:)), "h", [.command, .option])
    add(appMenu, "Show All", #selector(NSApplication.unhideAllApplications(_:)), "")
    appMenu.addItem(.separator())
    add(appMenu, "Quit amux", #selector(NSApplication.terminate(_:)), "q")
    appMenuItem.submenu = appMenu
    mainMenu.addItem(appMenuItem)

    let fileItem = NSMenuItem()
    let file = NSMenu(title: "File")
    add(file, "New Window", #selector(AppDelegate.newWindow(_:)), "n", target: d)
    add(file, "New Tab", #selector(AppDelegate.newTabAction(_:)), "t", target: d)
    add(file, "Open Current View in New Window", #selector(AppDelegate.openCurrentInNewWindow(_:)), "n", [.command, .shift], target: d)
    if let wm = d.workerMenu {
        let ti = NSMenuItem(title: "New Worker", action: nil, keyEquivalent: "")
        ti.isEnabled = true
        ti.submenu = wm.buildSubmenu(source: "file_menu")
        file.addItem(ti)
    }
    file.addItem(.separator())
    add(file, "Connect to Server…", #selector(AppDelegate.showConnect(_:)), "k", [.command, .shift], target: d)
    file.addItem(.separator())
    add(file, "Close", #selector(NSWindow.performClose(_:)), "w")
    fileItem.submenu = file
    mainMenu.addItem(fileItem)

    let editItem = NSMenuItem()
    let edit = NSMenu(title: "Edit")
    add(edit, "Undo", Selector(("undo:")), "z")
    add(edit, "Redo", Selector(("redo:")), "z", [.command, .shift])
    edit.addItem(.separator())
    add(edit, "Cut", #selector(NSText.cut(_:)), "x")
    add(edit, "Copy", #selector(AppDelegate.copyFromPage(_:)), "c", target: d)
    add(edit, "Paste", #selector(NSText.paste(_:)), "v")
    add(edit, "Select All", #selector(NSText.selectAll(_:)), "a")
    edit.addItem(.separator())
    // Find in the page you are in (amux-find.swift).
    let find = NSMenu(title: "Find")
    add(find, "Find…", #selector(AppDelegate.findInPage(_:)), "f", target: d)
    add(find, "Find Next", #selector(AppDelegate.findNextInPage(_:)), "g", target: d)
    add(find, "Find Previous", #selector(AppDelegate.findPreviousInPage(_:)), "g", [.command, .shift], target: d)
    add(find, "Use Selection for Find", #selector(AppDelegate.useSelectionForFind(_:)), "e", target: d)
    edit.addItem(withTitle: "Find", action: nil, keyEquivalent: "").submenu = find
    // The standard spelling menus. The focused WKWebView answers each action
    // and shows its checkmark.
    let spelling = NSMenu(title: "Spelling and Grammar")
    add(spelling, "Show Spelling and Grammar", #selector(NSText.showGuessPanel(_:)), ":")
    add(spelling, "Check Document Now", #selector(NSText.checkSpelling(_:)), ";")
    spelling.addItem(.separator())
    add(spelling, "Check Spelling While Typing", #selector(NSTextView.toggleContinuousSpellChecking(_:)), "", [])
    add(spelling, "Check Grammar With Spelling", #selector(NSTextView.toggleGrammarChecking(_:)), "", [])
    add(spelling, "Correct Spelling Automatically", #selector(NSTextView.toggleAutomaticSpellingCorrection(_:)), "", [])
    edit.addItem(withTitle: "Spelling and Grammar", action: nil, keyEquivalent: "").submenu = spelling
    let subs = NSMenu(title: "Substitutions")
    add(subs, "Smart Quotes", #selector(NSTextView.toggleAutomaticQuoteSubstitution(_:)), "", [])
    add(subs, "Smart Dashes", #selector(NSTextView.toggleAutomaticDashSubstitution(_:)), "", [])
    add(subs, "Text Replacement", #selector(NSTextView.toggleAutomaticTextReplacement(_:)), "", [])
    edit.addItem(withTitle: "Substitutions", action: nil, keyEquivalent: "").submenu = subs
    editItem.submenu = edit
    mainMenu.addItem(editItem)

    let viewItem = NSMenuItem()
    let view = NSMenu(title: "View")
    add(view, "Reload", #selector(AppDelegate.reload(_:)), "r", target: d)
    add(view, "Reload Pane Ignoring Cache", #selector(AppDelegate.reloadIgnoringCache(_:)), "r", [.command, .shift], target: d)
    view.addItem(.separator())
    add(view, "Zoom In", #selector(AppDelegate.zoomIn(_:)), "+", target: d)
    add(view, "Zoom Out", #selector(AppDelegate.zoomOut(_:)), "-", target: d)
    add(view, "Actual Size", #selector(AppDelegate.zoomReset(_:)), "0", target: d)
    view.addItem(.separator())
    add(view, "Show Tab Bar", #selector(NSWindow.toggleTabBar(_:)), "t", [.command, .shift])
    add(view, "Show All Tabs", #selector(NSWindow.toggleTabOverview(_:)), "\\", [.command, .shift])
    add(view, "Toggle Full Screen", #selector(NSWindow.toggleFullScreen(_:)), "f", [.command, .control])
    viewItem.submenu = view
    mainMenu.addItem(viewItem)

    let pinsItem = NSMenuItem()
    d.pinsMenu.delegate = d
    d.rebuildPinsMenu()
    pinsItem.submenu = d.pinsMenu
    mainMenu.addItem(pinsItem)

    let windowItem = NSMenuItem()
    let window = NSMenu(title: "Window")
    add(window, "Minimize", #selector(NSWindow.miniaturize(_:)), "m")
    add(window, "Zoom", #selector(NSWindow.zoom(_:)), "")
    window.addItem(.separator())
    add(window, "Show Previous Tab", #selector(NSWindow.selectPreviousTab(_:)), "\t", [.control, .shift])
    add(window, "Show Next Tab", #selector(NSWindow.selectNextTab(_:)), "\t", [.control])
    add(window, "Merge All Windows", #selector(NSWindow.mergeAllWindows(_:)), "")
    add(window, "Move Tab to New Window", #selector(NSWindow.moveTabToNewWindow(_:)), "")
    window.addItem(.separator())
    let arrangeItem = NSMenuItem(title: "Arrange", action: nil, keyEquivalent: "")
    arrangeItem.submenu = buildArrangeMenu(d)
    window.addItem(arrangeItem)
    // Panes (amux-panes.swift): each acts on the focused pane of the window in front.
    let panesItem = NSMenuItem(title: "Panes", action: nil, keyEquivalent: "")
    let panes = NSMenu(title: "Panes")
    add(panes, "New Tab in Pane", #selector(AppDelegate.paneNewTab(_:)), "t", [.command, .option], target: d)
    add(panes, "Close Tab in Pane", #selector(AppDelegate.paneCloseTab(_:)), "w", [.command, .option], target: d)
    add(panes, "Zoom Pane", #selector(AppDelegate.paneZoom(_:)), "\r", [.command, .shift], target: d)
    panes.addItem(.separator())
    add(panes, "Next Tab in Pane", #selector(AppDelegate.paneNextTab(_:)), "]", [.command, .option], target: d)
    add(panes, "Previous Tab in Pane", #selector(AppDelegate.panePreviousTab(_:)), "[", [.command, .option], target: d)
    for n in 1...9 {
        add(panes, n == 9 ? "Last Tab in Pane" : "Tab \(n) in Pane", #selector(AppDelegate.paneSelectTab(_:)), "\(n)", target: d)
        panes.items.last?.tag = n
    }
    panes.addItem(.separator())
    let arrow = { (k: Int) in String(Character(UnicodeScalar(k)!)) }
    add(panes, "Focus Pane on the Left", #selector(AppDelegate.paneFocusLeft(_:)), arrow(NSLeftArrowFunctionKey), [.command, .option], target: d)
    add(panes, "Focus Pane on the Right", #selector(AppDelegate.paneFocusRight(_:)), arrow(NSRightArrowFunctionKey), [.command, .option], target: d)
    add(panes, "Focus Pane Above", #selector(AppDelegate.paneFocusUp(_:)), arrow(NSUpArrowFunctionKey), [.command, .option], target: d)
    add(panes, "Focus Pane Below", #selector(AppDelegate.paneFocusDown(_:)), arrow(NSDownArrowFunctionKey), [.command, .option], target: d)
    panesItem.submenu = panes
    window.addItem(panesItem)
    let layoutsItem = NSMenuItem(title: "Workspaces", action: nil, keyEquivalent: "")
    d.rebuildLayoutsMenu()
    d.layoutsMenu.delegate = d
    layoutsItem.submenu = d.layoutsMenu
    window.addItem(layoutsItem)
    let connectionItem = NSMenuItem(title: "Connection", action: nil, keyEquivalent: "")
    d.fillConnectionsMenu(d.connectionsMenu, source: "window_menu")
    d.connectionsMenu.delegate = d
    connectionItem.submenu = d.connectionsMenu
    window.addItem(connectionItem)
    windowItem.submenu = window
    mainMenu.addItem(windowItem)

    NSApplication.shared.mainMenu = mainMenu
    NSApplication.shared.windowsMenu = window
}

// ── Launch ──
@main
struct AmuxDesktop {
    static let delegate = AppDelegate()
    static func main() {
        MacPermissions.answerProbe()   // a permission probe prints and exits here
        let app = NSApplication.shared
        app.delegate = delegate
        app.setActivationPolicy(desktopTestQuiet ? .accessory : .regular)
        app.run()
    }
}


// Printing a file from the viewer (owner, 2026-11-08: "make it so i can print
// files"). A PDF prints its own pages and an image prints as one page through
// PDFKit; any other file arrives as the HTML the viewer shows and prints from
// an offscreen WebKit view. The print panel is a sheet on the asking window.
// Each job logs one line to Console under "amux print".
final class FilePrint: NSObject, WKNavigationDelegate {
    private static var jobs: Set<FilePrint> = []
    private let window: NSWindow
    private let name: String
    private var web: WKWebView?

    private init(window: NSWindow, name: String) { self.window = window; self.name = name }

    static func run(_ d: [String: Any], in window: NSWindow) {
        let name = (d["name"] as? String) ?? "file"
        let kind = (d["kind"] as? String) ?? "document"
        if let b64 = d["data"] as? String, let data = Data(base64Encoded: b64) {
            var doc = kind == "pdf" ? PDFDocument(data: data) : nil
            if doc == nil, let img = NSImage(data: data), let page = PDFPage(image: img) {
                doc = PDFDocument(); doc?.insert(page, at: 0)
            }
            guard let pdf = doc, let op = pdf.printOperation(for: NSPrintInfo.shared, scalingMode: .pageScaleToFit, autoRotate: true) else {
                NSLog("amux print: could not read %@ as %@ verdict=print_unreadable", name, kind)
                return
            }
            op.jobTitle = name
            op.runModal(for: window, delegate: nil, didRun: nil, contextInfo: nil)
            NSLog("amux print: %@ (%@) verdict=print_panel_shown", name, kind)
            return
        }
        guard let html = d["html"] as? String else {
            NSLog("amux print: %@ arrived with nothing to print verdict=print_empty", name)
            return
        }
        let job = FilePrint(window: window, name: name)
        let web = WKWebView(frame: NSRect(x: 0, y: 0, width: 816, height: 1056))
        web.navigationDelegate = job
        job.web = web
        jobs.insert(job)
        web.loadHTMLString(html, baseURL: nil)
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        let op = webView.printOperation(with: NSPrintInfo.shared)
        op.jobTitle = name
        op.view?.frame = webView.bounds
        op.runModal(for: window, delegate: self, didRun: #selector(printed(_:success:contextInfo:)), contextInfo: nil)
        NSLog("amux print: %@ (document) verdict=print_panel_shown", name)
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        NSLog("amux print: %@ did not load: %@ verdict=print_load_failed", name, error.localizedDescription)
        FilePrint.jobs.remove(self)
    }

    @objc private func printed(_ op: NSPrintOperation, success: Bool, contextInfo: UnsafeMutableRawPointer?) {
        FilePrint.jobs.remove(self)
    }
}
