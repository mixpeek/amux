import Cocoa
import WebKit

// Right-click on a link (owner, 2026-12-24: "Right click links should let me
// open in a new tab/window in amux or Split View").
//
// A link to this amux server gets three items at the top of WebKit's menu:
// Open Link in New Tab, Open Link in New Window and Open Link in Split View,
// each opening the link inside amux. WebKit's own "Open Link in New Window"
// goes from that menu, since the first two do what it did and more.
//
// A link anywhere else keeps WebKit's menu as it is: the app opens outside
// links in the default browser (decidePolicyFor, createWebViewWith), and
// WebKit's "Open Link in New Window" reaches the browser through
// createWebViewWith, so nothing here would add to it.
//
// WebKit does not say which link a menu is for. The page does: a capture
// listener posts the href (or "" when the click was on no link) on every
// contextmenu event, before WebKit asks the app for the menu.

let linkMenuJS = """
(function () {
  if (window.__amuxLinkMenu) return; window.__amuxLinkMenu = true;
  window.addEventListener('contextmenu', function (e) {
    var href = '';
    var path = e.composedPath ? e.composedPath() : [];
    for (var i = 0; i < path.length; i++) {
      var n = path[i];
      if (n && n.tagName && (n.tagName === 'A' || n.tagName === 'AREA') && n.href) { href = String(n.href); break; }
    }
    try { window.webkit.messageHandlers.amuxLinkMenu.postMessage({ href: href }); } catch (_) {}
  }, true);
})();
"""

/// The page's posts land on the web view that sent them, so a configuration
/// shared by window.open (AF-1783) cannot send one page's link to another.
final class LinkMenuHandler: NSObject, WKScriptMessageHandler {
    static let shared = LinkMenuHandler()
    func userContentController(_ c: WKUserContentController, didReceive message: WKScriptMessage) {
        guard let wv = message.webView as? LinkMenuWebView else { return }
        let href = (message.body as? [String: Any])?["href"] as? String ?? ""
        wv.lastLinkHref = href
        wv.lastLinkAt = Date()
    }

    static func install(_ cfg: WKWebViewConfiguration) {
        let ucc = cfg.userContentController
        if !ucc.userScripts.contains(where: { $0.source == linkMenuJS }) {
            ucc.addUserScript(WKUserScript(source: linkMenuJS, injectionTime: .atDocumentStart, forMainFrameOnly: false))
        }
        ucc.removeScriptMessageHandler(forName: "amuxLinkMenu")
        ucc.add(shared, name: "amuxLinkMenu")
    }
}

/// WebKit's menu item identifiers are exported strings without a public
/// header; read the exported value, and fall back to its name (they match).
func webKitMenuIdentifier(_ name: String) -> String {
    if let sym = dlsym(UnsafeMutableRawPointer(bitPattern: -2), name) {
        if let s = sym.assumingMemoryBound(to: Unmanaged<NSString>?.self).pointee { return s.takeUnretainedValue() as String }
    }
    return name
}
let wkOpenLinkInNewWindowID = webKitMenuIdentifier("WKMenuItemIdentifierOpenLinkInNewWindow")

enum LinkOpenMode: String { case tab, window, split }

final class LinkMenuChoice: NSObject {
    let url: URL
    let mode: LinkOpenMode
    weak var from: DashboardWindowController?
    init(url: URL, mode: LinkOpenMode, from: DashboardWindowController?) { self.url = url; self.mode = mode; self.from = from }
}

class LinkMenuWebView: WKWebView {
    weak var owner: DashboardWindowController?
    var lastLinkHref = ""
    var lastLinkAt = Date.distantPast

    override func willOpenMenu(_ menu: NSMenu, with event: NSEvent) {
        super.willOpenMenu(menu, with: event)
        owner?.app?.addLinkItems(to: menu, from: owner)
    }
}

extension AppDelegate {
    /// A link this app opens inside amux: the server's own pages (and a box's
    /// window link), as createWebViewWith decides, or a link to the server the
    /// tab is on (a tab on another saved server).
    func opensInAmux(_ url: URL, from c: DashboardWindowController?) -> Bool {
        guard url.scheme == "https" || url.scheme == "http" else { return false }
        if isServerURL(url) || isBoxWindowURL(url) { return true }
        guard let o = c?.serverOrigin else { return false }
        return url.host?.lowercased() == o.host?.lowercased() && url.scheme == o.scheme
            && (url.port ?? (url.scheme == "https" ? 443 : 80)) == (o.port ?? (o.scheme == "https" ? 443 : 80))
    }

    func addLinkItems(to menu: NSMenu, from c: DashboardWindowController?) {
        guard let native = menu.items.firstIndex(where: { $0.identifier?.rawValue == wkOpenLinkInNewWindowID }) else { return }
        guard let wv = c?.webView as? LinkMenuWebView else { return }
        let fresh = Date().timeIntervalSince(wv.lastLinkAt) < 5
        guard fresh, !wv.lastLinkHref.isEmpty, let url = URL(string: wv.lastLinkHref) else {
            dlog("verdict=link_menu_no_href fresh=\(fresh ? 1 : 0)")
            return
        }
        guard opensInAmux(url, from: c) else {
            dlog("verdict=link_menu_external host=\(url.host ?? "-")")
            return
        }
        menu.removeItem(at: native)
        let items: [(String, LinkOpenMode)] = [("Open Link in New Tab", .tab), ("Open Link in New Window", .window), ("Open Link in Split View", .split)]
        for (i, (title, mode)) in items.enumerated() {
            let it = NSMenuItem(title: title, action: #selector(openLinkFromMenu(_:)), keyEquivalent: "")
            it.target = self
            it.representedObject = LinkMenuChoice(url: url, mode: mode, from: c)
            it.identifier = NSUserInterfaceItemIdentifier("amux.link.\(mode.rawValue)")
            menu.insertItem(it, at: i)
        }
        menu.insertItem(.separator(), at: items.count)
        dlog("verdict=link_menu_shown url=\(url.absoluteString)")
    }

    @objc func openLinkFromMenu(_ sender: NSMenuItem) {
        guard let ch = sender.representedObject as? LinkMenuChoice else { return }
        openLink(ch.url, mode: ch.mode, from: ch.from)
    }

    /// The link in a new tab beside the page (in its pane, when the page is in
    /// a split), in a new window, or in a pane split beside it (the Split button).
    func openLink(_ url: URL, mode: LinkOpenMode, from c: DashboardWindowController?) {
        dlog("verdict=link_menu_opened mode=\(mode.rawValue) url=\(url.absoluteString)")
        switch mode {
        case .window:
            if frozen("new_window") { return }
            openWindow(url: url, frame: nil)
        case .split:
            guard let c = c else { openWindow(url: url, frame: nil); return }
            splitPane(c, url: url)
        case .tab:
            if frozen("new_tab") { return }
            guard let c = c else { openWindow(url: url, frame: nil); return }
            if let g = c.inGrid, let id = g.id(of: c), let host = g.host {
                let n = DashboardWindowController(app: self, frame: host.rootHost.window?.frame, configuration: nil)
                controllers.append(n)
                n.load(url)
                if !dockPane(n, into: host, at: id, edge: .center, zone: "link_tab") { n.window?.makeKeyAndOrderFront(nil) }
                return
            }
            let n = DashboardWindowController(app: self, frame: c.window?.frame, configuration: nil)
            controllers.append(n)
            n.load(url)
            if let w = c.window, let nw = n.window {
                w.addTabbedWindow(nw, ordered: .above)
                nw.makeKeyAndOrderFront(nil)
            }
        }
    }

    /// amux://test/link-menu?i=<pane>&choose=<title>: the menu WebKit builds for
    /// a link (Open Link, Open Link in New Window, Download Linked File, Copy
    /// Link), passed through the web view's willOpenMenu as a right-click does,
    /// its items logged, and one chosen. The page's own contextmenu event is
    /// dispatched by the test first, so the href comes the real way.
    func linkMenuTestHook(_ q: [URLQueryItem]) {
        let i = Int(q.first { $0.name == "i" }?.value ?? "") ?? 0
        let host = controllers.first { $0.grid != nil && isShown($0) } ?? controllers.first { isShown($0) }
        let target = host?.grid.flatMap { g in i >= 0 && i < g.tree.leaves.count ? g.members[g.tree.leaves[i]] : nil } ?? host
        guard let wv = target?.webView, let w = wv.window ?? host?.window else { dlog("verdict=test_link_menu items=no_page"); return }
        let menu = NSMenu()
        for (title, id) in [("Open Link", "WKMenuItemIdentifierOpenLink"), ("Open Link in New Window", "WKMenuItemIdentifierOpenLinkInNewWindow"),
                            ("Download Linked File", "WKMenuItemIdentifierDownloadLinkedFile"), ("Copy Link", "WKMenuItemIdentifierCopyLink")] {
            let it = NSMenuItem(title: title, action: nil, keyEquivalent: "")
            it.identifier = NSUserInterfaceItemIdentifier(webKitMenuIdentifier(id))
            menu.addItem(it)
        }
        guard let e = NSEvent.mouseEvent(with: .rightMouseDown, location: NSPoint(x: 10, y: 10), modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
                                         windowNumber: w.windowNumber, context: nil, eventNumber: 0, clickCount: 1, pressure: 1) else { return }
        wv.willOpenMenu(menu, with: e)
        dlog("verdict=test_link_menu items=\(menu.items.map { $0.isSeparatorItem ? "-" : $0.title }.joined(separator: "|"))")
        if let t = q.first(where: { $0.name == "choose" })?.value, let k = menu.items.firstIndex(where: { $0.title == t }) {
            menu.performActionForItem(at: k)
        }
    }
}
